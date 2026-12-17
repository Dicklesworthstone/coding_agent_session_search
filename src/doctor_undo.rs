//! `cass doctor --undo <run-id>` — restore byte-identically from a per-run
//! backup directory.
//!
//! Check the entire journal before starting an undo. Repeat the checks in
//! reverse mutation order during application. Each file is restored atomically.
//! A concurrent change or late I/O failure can still interrupt a multi-file run.
//!
//! 1. Verify the current on-disk file's Blake3 matches the recorded
//!    `after_blake3` (proves no third-party touched the file since the
//!    mutation). If mismatch, refuse with `UndoError::AfterHashMismatch`.
//! 2. If `before_blake3` is `None`, the original mutation was a CREATE — the
//!    inverse is to remove the file. Pass-1 undo refuses removal (per
//!    AGENTS.md RULE NUMBER 1) and instead quarantines the file into the
//!    undo run's quarantine dir.
//! 3. Otherwise, copy the verbatim backup back over the live path (atomic
//!    write-tmp-then-rename) and verify the post-undo Blake3 matches
//!    `before_blake3`.
//!
//! An undo run records its start and outcome. These lifecycle records do
//! not authorize reapplying a mutation by undoing the undo.
//!
//! Pass-2 wires `undo_run()` into `cass doctor --undo <run-id>` in
//! `src/lib.rs::run_doctor_undo`. The error variants in [`UndoError`] are
//! mapped to specific `CliError` codes there.

#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::doctor_runs::{ActionRecord, RunId, RunJournal, read_actions, run_dir_for};

#[derive(Debug, thiserror::Error)]
pub(crate) enum UndoError {
    #[error("run id {0:?} not found in {1:?}")]
    RunNotFound(String, PathBuf),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "after-hash mismatch on {path}: actions.jsonl recorded {expected}, current file is {actual}"
    )]
    AfterHashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("undo target file missing for path {0:?} (was deleted out-of-band)")]
    TargetMissing(PathBuf),
    #[error("backup file missing: {0:?}")]
    BackupMissing(PathBuf),
    #[error("backup hash mismatch on {path:?}: expected {expected}, found {actual}")]
    BackupHashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("actions.jsonl unparseable at {0}")]
    ActionsParseError(String),
    #[error("cleanup pruning has no restorable preimage")]
    IrreversibleCleanup,
    #[error("the journal contains no recorded mutations to undo")]
    NoMutations,
    #[error("unsafe undo path or file type: {0:?}")]
    UnsafePath(PathBuf),
    #[error("the journal does not establish a unique reversible file mutation for {0:?}")]
    AmbiguousMutation(PathBuf),
    /// Pass-12 fix: Op::Rename records the stable_kind "rename" but drops the
    /// destination `to` field on serialization. Without `to`, undo cannot
    /// rename the file back to its original location — restoring from backup
    /// would create a duplicate rather than reverse the rename. Until the
    /// MutationRecord schema is extended to carry op-specific detail (pass-13+),
    /// undo refuses Op::Rename mutations explicitly.
    #[error(
        "op::rename is not reversible in pass-1+ schema: {path:?} (the rename destination is not recorded in actions.jsonl)"
    )]
    OpRenameNotReversible { path: PathBuf },
    #[error("undo quarantine destination {0:?} already exists; refusing to overwrite it")]
    QuarantineDestinationExists(PathBuf),
}

/// Per-action outcome of an undo step. Returned in undo order (i.e., reverse
/// of original mutation order).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UndoStepReceipt {
    pub original_mutation_path: String,
    pub original_mutation_op: String,
    pub action_taken: String,
    pub before_hash_after_undo: Option<String>,
    pub elapsed_ms: i64,
}

/// Aggregate result of `cass doctor undo <run-id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UndoReceipt {
    pub schema_version: u32,
    pub original_run_id: String,
    pub undo_run_id: String,
    pub steps_total: usize,
    pub steps_succeeded: usize,
    pub steps_skipped: usize,
    pub steps_failed: usize,
    pub steps: Vec<UndoStepReceipt>,
}

/// Run undo for `original_run_id`. The new undo run's id is generated and
/// returned. A pre-existing hash mismatch must not affect any sibling.
///
/// `target_sha` should be the cass build sha (used only to seed the new
/// undo-run's id); if unknown, "unknown" is acceptable.
pub(crate) fn undo_run(
    data_dir: &Path,
    original_run_id: &RunId,
    target_sha: &str,
) -> Result<UndoReceipt, UndoError> {
    let original_run_dir = run_dir_for(data_dir, original_run_id);
    if !original_run_dir.exists() {
        return Err(UndoError::RunNotFound(
            original_run_id.as_str().to_string(),
            original_run_dir,
        ));
    }

    let actions = original_run_dir.join(crate::doctor_runs::ACTIONS_JSONL_NAME);
    check_file_path(data_dir, &actions)?;
    let (records, parse_errors) = read_actions(&original_run_dir)?;
    if records.is_empty() && parse_errors.is_empty() {
        return Err(UndoError::ActionsParseError(
            "missing or empty actions.jsonl".to_owned(),
        ));
    }
    if !parse_errors.is_empty() {
        // Conservative: refuse to undo a run whose actions.jsonl is partially
        // unparseable — operator must inspect first.
        return Err(UndoError::ActionsParseError(format!(
            "{} bad lines in actions.jsonl",
            parse_errors.len()
        )));
    }

    // Inspect the entire run before touching any reversible sibling. Old
    // cleanup journals only have Mutation, interrupted ones may only have intent.
    if records.iter().any(|record| match record {
        ActionRecord::CleanupIntent { .. } => true,
        ActionRecord::Mutation { op, .. } => op == "prune-cleanup-target",
        _ => false,
    }) {
        return Err(UndoError::IrreversibleCleanup);
    }

    // Check the complete journal before restoring any sibling or creating
    // a run. A start record alone does not establish an effect to reverse.
    let mutations_rev: Vec<_> = records
        .iter()
        .rev()
        .filter(|r| matches!(r, ActionRecord::Mutation { .. }))
        .collect();
    if mutations_rev.is_empty() {
        return Err(UndoError::NoMutations);
    }
    let mut targets = std::collections::HashSet::new();
    for record in &mutations_rev {
        let ActionRecord::Mutation {
            op,
            path,
            before_blake3,
            after_blake3,
            ..
        } = record
        else {
            continue;
        };
        if op == "rename" {
            return Err(UndoError::OpRenameNotReversible {
                path: PathBuf::from(path),
            });
        }
        // The journal stores one backup per relative path. Repeated writes
        // cannot be reversed independently from that single preimage.
        let target = Path::new(path);
        if !reversible_file_op(op, before_blake3.as_deref(), after_blake3.as_deref())
            || !targets.insert(std::path::absolute(target)?)
        {
            return Err(UndoError::AmbiguousMutation(path.into()));
        }
        match undo_one(
            data_dir,
            &original_run_dir,
            target,
            before_blake3.as_deref(),
            after_blake3.as_deref(),
            UndoPhase::Check,
        ) {
            Ok(_) | Err(UndoError::TargetMissing(_)) => {}
            Err(error) => return Err(error),
        }
    }

    let mode = format!("undo:{original_run_id}");
    let journal = RunJournal::start(data_dir, target_sha, &mode)?;
    let undo_run_id = journal.id().to_owned();

    let mut steps = Vec::with_capacity(mutations_rev.len());
    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for rec in &mutations_rev {
        let ActionRecord::Mutation {
            path,
            op,
            before_blake3,
            after_blake3,
            ..
        } = rec
        else {
            continue;
        };
        let target = PathBuf::from(path);
        let step_start = current_unix_ms();
        let step_result = undo_one(
            data_dir,
            &original_run_dir,
            &target,
            before_blake3.as_deref(),
            after_blake3.as_deref(),
            UndoPhase::Apply(&undo_run_id),
        );
        let elapsed_ms = current_unix_ms() - step_start;
        let receipt = match step_result {
            Ok(action) => {
                succeeded += 1;
                UndoStepReceipt {
                    original_mutation_path: path.clone(),
                    original_mutation_op: op.clone(),
                    action_taken: action.to_string(),
                    before_hash_after_undo: before_blake3.clone(),
                    elapsed_ms,
                }
            }
            Err(e) => {
                // Distinguish "skipped because target already missing" from "failed because hash mismatch"
                let action: &'static str = match &e {
                    UndoError::TargetMissing(_) => {
                        skipped += 1;
                        "skipped-target-missing"
                    }
                    _ => {
                        failed += 1;
                        "failed"
                    }
                };
                let receipt = UndoStepReceipt {
                    original_mutation_path: path.clone(),
                    original_mutation_op: op.clone(),
                    action_taken: action.to_string(),
                    before_hash_after_undo: None,
                    elapsed_ms,
                };
                steps.push(receipt);
                // Conservative: stop on first hard failure. Operator inspects.
                // Pass-11 fix: dropped a dead-code `let receipt = ...; let _ =
                // receipt;` block that constructed an UndoReceipt and then
                // discarded it before returning Err. The receipt was never
                // surfaced; the journal's RunEnded record is the canonical
                // failure signal here.
                if !matches!(e, UndoError::TargetMissing(_)) {
                    journal.finish(3, "repair-failure")?;
                    return Err(e);
                }
                continue;
            }
        };
        steps.push(receipt);
    }

    journal.finish(0, "success")?;

    Ok(UndoReceipt {
        schema_version: 1,
        original_run_id: original_run_id.as_str().to_string(),
        undo_run_id,
        steps_total: mutations_rev.len(),
        steps_succeeded: succeeded,
        steps_skipped: skipped,
        steps_failed: failed,
        steps,
    })
}

enum UndoPhase<'a> {
    Check,
    Apply(&'a str),
}

pub(crate) fn reversible_file_op(op: &str, before: Option<&str>, after: Option<&str>) -> bool {
    let valid = |s: &str| blake3::Hash::from_hex(s).is_ok();
    match op {
        "write" | "append-line" => after.is_some_and(valid) && before.is_none_or(valid),
        "quarantine" => before.is_some_and(valid) && after.is_none(),
        // In particular, create-dir records no evidence of prior existence.
        _ => false,
    }
}

fn check_file_path(root: &Path, path: &Path) -> Result<(), UndoError> {
    if crate::existing_path_has_symlink_below_root(path, root) {
        return Err(UndoError::UnsafePath(path.to_owned()));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(UndoError::UnsafePath(path.to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn target_relative_path(data_dir: &Path, target: &Path) -> Result<PathBuf, UndoError> {
    let root = std::path::absolute(data_dir)?;
    let absolute = std::path::absolute(target)?;
    let rel = absolute
        .strip_prefix(&root)
        .map_err(|_| UndoError::UnsafePath(target.to_owned()))?;
    if rel.as_os_str().is_empty()
        || rel.starts_with("doctor")
        || !crate::doctor_chokepoint::path_is_in_scope(data_dir, target)
    {
        return Err(UndoError::UnsafePath(target.to_owned()));
    }
    check_file_path(&root, &absolute)?;
    Ok(rel.to_owned())
}

fn undo_one(
    data_dir: &Path,
    original_run_dir: &Path,
    target: &Path,
    before_blake3: Option<&str>,
    after_blake3: Option<&str>,
    phase: UndoPhase<'_>,
) -> Result<&'static str, UndoError> {
    let rel = target_relative_path(data_dir, target)?;
    // A previous undo may have restored this file before an interruption.
    // Equal before/after bytes alone cannot establish a mode-only restore.
    let current = blake3_of_file_if_exists(target)?;
    if before_blake3.is_some()
        && current.as_deref() == before_blake3
        && before_blake3 != after_blake3
    {
        return Ok("noop-already-idempotent-restored");
    }
    if current.as_deref() != after_blake3 {
        let actual = current.ok_or_else(|| UndoError::TargetMissing(target.to_owned()))?;
        return Err(UndoError::AfterHashMismatch {
            path: target.to_owned(),
            expected: after_blake3.unwrap_or("<absent>").to_owned(),
            actual,
        });
    }

    // Step 2: if before_blake3 is None, the mutation was a CREATE; quarantine instead of unlink.
    // (Per AGENTS.md RULE NUMBER 1: never delete files; quarantine instead.)
    let Some(expected_before) = before_blake3 else {
        let quarantine = data_dir.join("doctor").join("undo-quarantine");
        if crate::existing_path_has_symlink_below_root(&quarantine, data_dir)
            || (quarantine.try_exists()? && !quarantine.is_dir())
        {
            return Err(UndoError::UnsafePath(quarantine));
        }
        let UndoPhase::Apply(run_id) = phase else {
            return Ok("checked-create");
        };
        let dest = quarantine.join(run_id).join(rel);
        check_file_path(data_dir, &dest)?;
        let parent = dest
            .parent()
            .ok_or_else(|| UndoError::UnsafePath(dest.clone()))?;
        create_private_undo_quarantine_dir(parent)?;
        match fs::symlink_metadata(&dest) {
            Ok(_) => return Err(UndoError::QuarantineDestinationExists(dest)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(UndoError::Io(err)),
        }
        fs::rename(target, &dest)?;
        crate::search::semantic_manifest::sync_parent_directory(&dest)?;
        crate::search::semantic_manifest::sync_parent_directory(target)?;
        return Ok("quarantined-because-original-was-create");
    };

    // Step 3: locate and verify backup, then atomically restore.
    let backup_path = original_run_dir.join("backups").join(&rel);
    check_file_path(data_dir, &backup_path)?;
    // Get both mode and bytes from the same open file. A path replacement
    // between the two reads must never determine the restored permissions.
    let mut backup = open_backup(&backup_path)?;
    if matches!(phase, UndoPhase::Check) {
        verify_backup(&mut backup, &mut io::sink(), &backup_path, expected_before)?;
        return Ok("checked-backup");
    }

    // Atomic restore: write-tmp-then-rename
    let parent = target.parent().ok_or_else(|| {
        UndoError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target has no parent",
        ))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.undo.tmp.{}.{}.{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("doctor"),
        std::process::id(),
        thread_id_hash_undo(),
        tmp_nonce_undo(),
    ));
    {
        let mut f = create_new_undo_temp_file(&tmp)?;
        verify_backup(&mut backup, &mut f, &backup_path, expected_before)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = backup.metadata()?.permissions().mode() & 0o777;
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.sync_all()?;
    }
    // Streaming a large backup may take long enough for the live target to
    // change. Refuse to replace it if the verified postimage has drifted.
    target_relative_path(data_dir, target)?;
    let observed = blake3_of_file_if_exists(target)?;
    if observed != current {
        return Err(UndoError::AfterHashMismatch {
            path: target.to_owned(),
            expected: current.unwrap_or_else(|| "<absent>".to_owned()),
            actual: observed.unwrap_or_else(|| "<absent>".to_owned()),
        });
    }
    fs::rename(&tmp, target)?;
    crate::search::semantic_manifest::sync_parent_directory(target)?;

    // Verify post-undo hash
    let post = blake3_of_file(target)?;
    if post != expected_before {
        return Err(UndoError::BackupHashMismatch {
            path: target.to_path_buf(),
            expected: expected_before.to_string(),
            actual: post,
        });
    }

    Ok("restored-from-backup")
}

fn open_backup(path: &Path) -> Result<fs::File, UndoError> {
    match fs::File::open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(UndoError::BackupMissing(path.into())),
        Err(e) => Err(e.into()),
    }
}

fn verify_backup(
    backup: &mut fs::File,
    out: &mut impl io::Write,
    path: &Path,
    expected: &str,
) -> Result<(), UndoError> {
    let mut hasher = blake3::Hasher::new();
    use std::io::BufRead as _;
    let mut reader = io::BufReader::with_capacity(32 * 1024, backup);
    loop {
        let chunk = match reader.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if chunk.is_empty() {
            break;
        }
        hasher.update(chunk);
        out.write_all(chunk)?;
        let count = chunk.len();
        reader.consume(count);
    }
    let actual = hasher.finalize().to_hex().to_string();
    if actual != expected {
        return Err(UndoError::BackupHashMismatch {
            path: path.to_owned(),
            expected: expected.to_owned(),
            actual,
        });
    }
    Ok(())
}

/// Report the live hash even when the preimage is unusable. The diff can
/// still describe drift without recommending an undo that would fail.
pub(crate) fn inspect_target(
    data_dir: &Path,
    run_dir: &Path,
    path: &Path,
    before: Option<&str>,
) -> Result<(Option<String>, bool), UndoError> {
    let rel = target_relative_path(data_dir, path)?;
    let current = blake3_of_file_if_exists(path)?;
    let usable = before.is_none_or(|expected| {
        let backup = run_dir.join("backups").join(rel);
        check_file_path(data_dir, &backup)
            .and_then(|()| open_backup(&backup))
            .and_then(|mut f| verify_backup(&mut f, &mut io::sink(), &backup, expected))
            .is_ok()
    });
    Ok((current, usable))
}

fn blake3_of_file_if_exists(path: &Path) -> std::io::Result<Option<String>> {
    match fs::metadata(path) {
        Ok(_) => Ok(Some(blake3_of_file(path)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn blake3_of_file(path: &Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(fs::File::open(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn create_new_undo_temp_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

fn create_private_undo_quarantine_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::fs::DirBuilder;
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        builder.mode(0o700);
        builder.create(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
    }

    let meta = fs::symlink_metadata(path)?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("undo quarantine directory {path:?} must not be a symlink"),
        ));
    }
    if !file_type.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("undo quarantine directory {path:?} is not a directory"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Hash the current thread id to a u64 — for tmp-filename uniqueness.
fn thread_id_hash_undo() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish()
}

/// Process-monotonic nonce for tmp filenames. Atomic counter ensures every
/// invocation in a single process gets a unique nonce.
fn tmp_nonce_undo() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor_chokepoint::{MutationRequest, Op, mutate};
    use crate::doctor_runs::create_run_dir;

    #[test]
    fn gh607_missing_or_empty_actions_cannot_confirm_undo() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let dir = create_run_dir(tmp.path(), &run_id)?;
        for empty in [false, true] {
            if empty {
                fs::File::create_new(dir.join("actions.jsonl"))?;
            }
            assert!(matches!(
                undo_run(tmp.path(), &run_id, "sha2"),
                Err(UndoError::ActionsParseError(_))
            ));
            let runs = crate::doctor_runs::runs_index_dir(tmp.path());
            assert_eq!(fs::read_dir(runs)?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn round_trip_write_then_undo_restores_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("config.toml");
        fs::write(&target, b"original=1\n").unwrap();
        let before_bytes = fs::read(&target).unwrap();

        // Apply a Write mutation
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"replaced=2\n".to_vec(),
            },
        })
        .expect("mutate ok");

        assert_eq!(fs::read(&target).unwrap(), b"replaced=2\n");

        // Now undo
        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        assert_eq!(receipt.steps_failed, 0);
        assert_eq!(fs::read(&target).unwrap(), before_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn undo_temp_file_starts_private() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let file = create_new_undo_temp_file(&home.path().join("restore"))?;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("undo temporary file is not private"));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn undo_temp_file_creation_refuses_preexisting_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let protected = tmp.path().join("protected.txt");
        let temp_path = tmp.path().join(".doctor.undo.tmp");
        fs::write(&protected, b"protected").unwrap();
        symlink(&protected, &temp_path).unwrap();

        let err = create_new_undo_temp_file(&temp_path).expect_err("symlink collision should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&protected).unwrap(), b"protected");
    }

    #[cfg(unix)]
    #[test]
    fn undo_quarantine_dir_refuses_preexisting_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let quarantine_dir = tmp.path().join("doctor/undo-quarantine/123");
        fs::create_dir_all(quarantine_dir.parent().unwrap()).unwrap();
        symlink(outside.path(), &quarantine_dir).unwrap();

        let err =
            create_private_undo_quarantine_dir(&quarantine_dir).expect_err("symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            fs::symlink_metadata(&quarantine_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn undo_create_quarantines_instead_of_deleting() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Create a file via mutate
        let target = data_dir.join("new.txt");
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"hello".to_vec(),
            },
        })
        .expect("create ok");
        assert!(target.exists());

        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        // Target was NOT deleted, was moved to undo-quarantine
        assert!(!target.exists(), "original target should be moved");
        let undo_quar_root = data_dir.join("doctor").join("undo-quarantine");
        assert!(undo_quar_root.exists());
    }

    #[test]
    fn undo_fails_closed_on_after_hash_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("file.txt");
        fs::write(&target, b"original").unwrap();
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"replaced".to_vec(),
            },
        })
        .expect("mutate ok");

        // Tamper with the post-mutation file
        fs::write(&target, b"third-party-edit").unwrap();

        let res = undo_run(&data_dir, &run_id, "sha2");
        assert!(matches!(res, Err(UndoError::AfterHashMismatch { .. })));
    }

    /// Pass-11 regression test for a P0 bug found via fresh-eyes review:
    /// `undo_one` previously matched `(None, None)` to "noop-already-restored"
    /// without checking `before_blake3`. For Op::Quarantine where the file
    /// was moved out of req.path, `after_blake3 = None` but `before_blake3 =
    /// Some(...)` and a backup exists at `backups/<rel>` — the file should
    /// be restored. Pre-fix: undo silently returned success without
    /// touching the file. Post-fix: undo restores from backup.
    #[test]
    fn pass11_undo_of_op_quarantine_restores_from_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-quar-undo", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Pre-existing file with content.
        let target = data_dir.join("config.toml");
        let pre = b"original=true\n";
        fs::write(&target, pre).unwrap();

        // Op::Quarantine via the chokepoint moves the file out + records a
        // backup at backups/<rel>.
        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-quarantine-undo".into(),
            path: target.clone(),
            op: crate::doctor_chokepoint::Op::Quarantine {
                reason: "regression test for pass-11 bug".into(),
            },
        })
        .expect("quarantine ok");
        assert!(!target.exists(), "post-fix: file moved out");

        // Undo MUST restore the file from backup byte-identically.
        let receipt = undo_run(&data_dir, &run_id, "sha-quar-undo").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        assert!(
            target.exists(),
            "post-undo: file restored at original location"
        );
        assert_eq!(fs::read(&target).unwrap(), pre.to_vec());
    }

    /// Pass-12 regression test: Op::Rename undo is refused with a precise
    /// error variant because the rename destination isn't recorded in
    /// actions.jsonl. Restoring from backup would create a duplicate file
    /// rather than reversing the rename. Operator can still inspect via
    /// `--explain` and restore manually.
    #[test]
    fn pass12_undo_of_op_rename_refuses_with_precise_error() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-rename", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Set up a pre-existing file we'll rename.
        let src = data_dir.join("source.toml");
        let dst = data_dir.join("renamed.toml");
        fs::write(&src, b"content\n").unwrap();

        // Op::Rename via the chokepoint.
        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-rename".into(),
            path: src.clone(),
            op: crate::doctor_chokepoint::Op::Rename { to: dst.clone() },
        })
        .expect("rename ok");
        assert!(!src.exists(), "source moved");
        assert!(dst.exists(), "destination written");

        // Undo MUST refuse with OpRenameNotReversible.
        let res = undo_run(&data_dir, &run_id, "sha-rename");
        assert!(matches!(res, Err(UndoError::OpRenameNotReversible { .. })));

        // The original source is NOT restored (refusal means no action) AND
        // the destination is NOT removed. State is preserved exactly as
        // the chokepoint left it.
        assert!(!src.exists());
        assert!(dst.exists());
    }

    /// Pass-11 regression test: idempotent re-undo. After a successful
    /// undo, the file is back at req.path with `before_blake3` content.
    /// A second undo invocation against the same original run should now
    /// be classified as already-idempotent rather than fail.
    #[test]
    fn pass11_undo_of_quarantine_is_idempotent_on_re_undo() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-idem", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("foo.bin");
        let pre = b"v1";
        fs::write(&target, pre).unwrap();

        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-idem".into(),
            path: target.clone(),
            op: crate::doctor_chokepoint::Op::Quarantine {
                reason: "test".into(),
            },
        })
        .expect("quar ok");

        // First undo: restores.
        let r1 = undo_run(&data_dir, &run_id, "sha-idem").expect("undo1 ok");
        assert_eq!(r1.steps_succeeded, 1);
        assert_eq!(fs::read(&target).unwrap(), pre.to_vec());

        // Second undo: should NOT fail with AfterHashMismatch — the file
        // at req.path matches before_blake3, so it's idempotent.
        let r2 = undo_run(&data_dir, &run_id, "sha-idem").expect("undo2 ok (idempotent)");
        // The second undo's first step succeeds via the
        // "noop-already-idempotent-restored" path — not classified as
        // failure.
        assert_eq!(r2.steps_failed, 0);
    }

    #[test]
    fn gh607_undo_preserves_distinct_created_files_with_the_same_name() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let run_id = RunId::from_parts("two-files", 1_700_000_000_000);
        create_run_dir(root, &run_id)?;
        let create = |folder: PathBuf, content: &[u8]| -> anyhow::Result<()> {
            fs::create_dir(&folder)?;
            mutate(MutationRequest {
                run_id: run_id.clone(),
                data_dir: root.to_owned(),
                fm_id: "fm-test".into(),
                path: folder.join("settings"),
                op: Op::Write {
                    content: content.to_vec(),
                },
            })?;
            Ok(())
        };
        create(root.join("first"), b"one")?;
        create(root.join("second"), b"two")?;
        let receipt = undo_run(root, &run_id, "sha")?;
        let quarantine = root
            .join("doctor/undo-quarantine")
            .join(&receipt.undo_run_id);
        anyhow::ensure!(receipt.steps_succeeded == 2);
        anyhow::ensure!(!root.join("first/settings").try_exists()?);
        anyhow::ensure!(!root.join("second/settings").try_exists()?);
        anyhow::ensure!(fs::read(quarantine.join("first/settings"))? == b"one");
        anyhow::ensure!(fs::read(quarantine.join("second/settings"))? == b"two");
        let again = undo_run(root, &run_id, "sha")?;
        anyhow::ensure!(again.undo_run_id != receipt.undo_run_id);
        anyhow::ensure!(again.steps_skipped == 2);
        Ok(())
    }

    #[test]
    fn undo_skips_target_missing_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("ephemeral.txt");
        fs::write(&target, b"x").unwrap();
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"y".to_vec(),
            },
        })
        .expect("ok");

        // Out-of-band delete
        fs::remove_file(&target).unwrap();

        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo continues");
        assert_eq!(receipt.steps_skipped, 1);
        assert_eq!(receipt.steps_failed, 0);
    }
}
