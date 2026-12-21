//! Durable admission for readers that retain text across forget or redaction.
//!
//! The epoch is published before canonical deletion and stays pending until
//! every required derived surface has been rebuilt. It lives beside the
//! versioned lexical directory, so replacing that directory cannot remove the
//! fence. Readers only read this small file; they never open or repair SQLite.
//!
//! A result is admitted at its final `validate` call. An operation admitted
//! before a concurrent forget publishes its fence may finish delivering that
//! result; an operation that observes the fence must discard its entire result.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::semantic_manifest::{persist_named_temp, sync_parent_directory};

const STATE_FILE: &str = "forget-state.json";
const STATE_VERSION: u32 = 1;
const MAX_STATE_BYTES: u64 = 1024;

/// Privacy failures are never ordinary lexical/semantic fallback signals.
#[derive(Debug, thiserror::Error)]
pub enum PrivacyError {
    #[error(
        "forget-repair-pending: forgotten history is being removed from derived assets; retry the same forget command with --apply to finish repair before reading history; fence: {}",
        path.display()
    )]
    RepairPending { path: PathBuf },
    #[error(
        "redaction-repair-pending: archive redaction is being published; retry cass index after an interruption before reading {}",
        path.display()
    )]
    RedactionPending { path: PathBuf },
    #[error(
        "privacy-snapshot-invalidated: the archive was moved, replaced or had history forgotten after this reader opened; reopen or reload the reader; fence: {}",
        path.display()
    )]
    SnapshotInvalidated { path: PathBuf },
    #[error("privacy-state-unavailable: cannot verify the forget fence at {}: {detail}", path.display())]
    StateUnavailable { path: PathBuf, detail: String },
}

impl PrivacyError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RepairPending { .. } => "forget-repair-pending",
            Self::RedactionPending { .. } => "redaction-repair-pending",
            Self::SnapshotInvalidated { .. } => "privacy-snapshot-invalidated",
            Self::StateUnavailable { .. } => "privacy-state-unavailable",
        }
    }
}

/// String-only UI events preserve the typed error's leading discriminator.
pub fn is_privacy_error_message(message: &str) -> bool {
    [
        "forget-repair-pending:",
        "redaction-repair-pending:",
        "privacy-snapshot-invalidated:",
        "privacy-state-unavailable:",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    epoch: u64,
    pending: bool,
    // Only a redaction started by this index run can finish at lexical
    // publication. A forget also requires all its derived rollups to finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    redaction_only: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            epoch: 0,
            pending: false,
            redaction_only: false,
        }
    }
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub fn state_path_for_database(database: &Path) -> PathBuf {
    parent_directory(database).join("index").join(STATE_FILE)
}

pub fn state_path_for_index(index: &Path) -> PathBuf {
    parent_directory(index).join(STATE_FILE)
}

fn unavailable(path: &Path, detail: impl ToString) -> anyhow::Error {
    PrivacyError::StateUnavailable {
        path: path.to_path_buf(),
        detail: detail.to_string(),
    }
    .into()
}

fn resolve_if_present(path: &Path, fence: &Path) -> Result<Option<PathBuf>> {
    match fs::canonicalize(path) {
        Ok(resolved) => Ok(Some(resolved)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                // A dangling alias is not an ordinary absent optional asset.
                Ok(_) => Err(unavailable(fence, error)),
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(other) => Err(unavailable(fence, other)),
            }
        }
        Err(error) => Err(unavailable(fence, error)),
    }
}

fn read_state(path: &Path) -> Result<State> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not follow a substituted link, or block on a substituted FIFO.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the reparse point itself, then reject it as a non-regular file.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(State::default());
        }
        Err(error) => return Err(unavailable(path, error)),
    };
    let metadata = file.metadata().map_err(|error| unavailable(path, error))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(unavailable(path, "the fence must be a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| unavailable(path, error))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(unavailable(path, "the fence exceeds 1024 bytes"));
    }
    let state: State = serde_json::from_slice(&bytes).map_err(|error| unavailable(path, error))?;
    if state.redaction_only && !state.pending {
        return Err(unavailable(path, "redaction fence must be pending"));
    }
    if state.version != STATE_VERSION || state.epoch == 0 {
        return Err(unavailable(path, "unsupported fence version or zero epoch"));
    }
    Ok(state)
}

fn write_state(path: &Path, state: State) -> Result<()> {
    let parent = parent_directory(path);
    fs::create_dir_all(parent).map_err(|error| unavailable(path, error))?;
    // Also persist a newly created index directory before admitting deletion.
    sync_parent_directory(parent).map_err(|error| unavailable(path, error))?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| unavailable(path, error))?;
    serde_json::to_writer(&mut temporary, &state).map_err(|error| unavailable(path, error))?;
    temporary
        .write_all(b"\n")
        .map_err(|error| unavailable(path, error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| unavailable(path, error))?;
    let published: File =
        persist_named_temp(temporary, path, true).map_err(|error| unavailable(path, error))?;
    published
        .sync_all()
        .map_err(|error| unavailable(path, error))?;
    sync_parent_directory(path).map_err(|error| unavailable(path, error))
}

/// Forget repairs the derived assets beside the configured database. A file
/// alias in another directory would repair only that directory's index while
/// deleting from the target archive. Publishing or clearing just one fence
/// cannot protect both sets of readers, so refuse before admitting deletion.
/// Directory aliases and filename aliases in the same physical directory use
/// one fence and remain supported. This is a routing check, not a witness for
/// the identity of a database connection the caller opened earlier.
fn mutation_fence(database: &Path) -> Result<PathBuf> {
    let logical_fence = state_path_for_database(database);
    let Some(resolved) = resolve_if_present(database, &logical_fence)? else {
        return Ok(logical_fence);
    };
    let configured_parent = fs::canonicalize(parent_directory(database))
        .map_err(|error| unavailable(&logical_fence, error))?;
    if configured_parent != parent_directory(&resolved) {
        return Err(unavailable(
            &logical_fence,
            format!(
                "cannot apply or complete forget through database alias {}: its index directory \
                 differs from the canonical archive's. Reopen using --db {} and that archive's \
                 data directory, then retry forget so deletion and derived repair share one fence",
                database.display(),
                resolved.display(),
            ),
        ));
    }
    Ok(state_path_for_database(&resolved))
}

/// A reader's admitted privacy epoch. Capture it before opening retained
/// assets, validate after opening, and validate again before returning data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacySnapshot {
    path: Option<PathBuf>,
    epoch: u64,
    /// An aliased asset must observe both its configured archive's fence and
    /// the target archive's fence. Older writers may have published beside
    /// either address, even when those directories are distinct.
    alias_fence: Option<(PathBuf, u64)>,
    /// Bind aliases before opening retained assets and detect a retargeted alias
    /// before releasing results from the retained reader.
    path_binding: Option<(PathBuf, Option<PathBuf>)>,
}

impl PrivacySnapshot {
    pub fn for_database(database: &Path) -> Result<Self> {
        if database == Path::new(":memory:") {
            return Ok(Self {
                path: None,
                epoch: 0,
                alias_fence: None,
                path_binding: None,
            });
        }
        let logical_fence = state_path_for_database(database);
        let mut snapshot = Self::at(logical_fence.clone())?;
        let resolved = resolve_if_present(database, &logical_fence)?;
        if let Some(target) = &resolved {
            let target_fence = state_path_for_database(target);
            if target_fence != logical_fence {
                let target = Self::at(target_fence.clone())?;
                snapshot.alias_fence = Some((target_fence, target.epoch));
            }
        }
        snapshot.path_binding = Some((database.to_path_buf(), resolved));
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub fn for_index(index: &Path) -> Result<Self> {
        let fence = state_path_for_index(index);
        match resolve_if_present(index, &fence)? {
            Some(resolved) => {
                let target_fence = state_path_for_index(&resolved);
                let mut snapshot = Self::at(target_fence.clone())?;
                if fence != target_fence {
                    let configured = Self::at(fence.clone())?;
                    snapshot.alias_fence = Some((fence, configured.epoch));
                }
                snapshot.path_binding = Some((index.to_path_buf(), Some(resolved)));
                snapshot.validate()?;
                Ok(snapshot)
            }
            None => {
                // A missing index remains the caller's normal missing-index
                // case. Its existing parent can still hold a pending fence.
                let mut snapshot = Self::at(fence)?;
                snapshot.path_binding = Some((index.to_path_buf(), None));
                Ok(snapshot)
            }
        }
    }

    fn at(path: PathBuf) -> Result<Self> {
        let state = read_state(&path)?;
        if state.redaction_only {
            return Err(PrivacyError::RedactionPending { path }.into());
        }
        if state.pending {
            return Err(PrivacyError::RepairPending { path }.into());
        }
        Ok(Self {
            path: Some(path),
            epoch: state.epoch,
            alias_fence: None,
            path_binding: None,
        })
    }

    pub fn validate(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        Self::validate_fence(path, self.epoch)?;
        if let Some((alias, epoch)) = &self.alias_fence {
            Self::validate_fence(alias, *epoch)?;
        }
        if let Some((bound_path, admitted)) = &self.path_binding
            && resolve_if_present(bound_path, path)? != *admitted
        {
            return Err(PrivacyError::SnapshotInvalidated { path: path.clone() }.into());
        }
        Ok(())
    }

    fn validate_fence(path: &Path, epoch: u64) -> Result<()> {
        let current = read_state(path)?;
        if current.redaction_only {
            return Err(PrivacyError::RedactionPending {
                path: path.to_path_buf(),
            }
            .into());
        }
        if current.pending {
            return Err(PrivacyError::RepairPending {
                path: path.to_path_buf(),
            }
            .into());
        }
        if current.epoch != epoch {
            return Err(PrivacyError::SnapshotInvalidated {
                path: path.to_path_buf(),
            }
            .into());
        }
        Ok(())
    }
}

/// Publish before canonical deletion. Callers must hold the archive's
/// maintenance lease through deletion and the subsequent repair. A failed
/// deletion conservatively leaves repair pending; retry remains safe.
pub fn begin_forget(database: &Path) -> Result<()> {
    if database == Path::new(":memory:") {
        return Ok(());
    }
    begin_repair(&mutation_fence(database)?, false)
}

/// The writer must fence both database and index-only clients before any
/// transaction can replace a previously visible credential. An interrupted
/// run enters the existing full pending-repair path at the next index startup.
pub(crate) fn begin_redaction(database: &Path, index: &Path) -> Result<()> {
    let path = mutation_fence(database)?;
    let index = fs::canonicalize(index).map_err(|error| unavailable(&path, error))?;
    if state_path_for_index(&index) != path {
        return Err(unavailable(
            &path,
            "archive and index need a shared privacy fence",
        ));
    }
    begin_repair(&path, true)
}

fn begin_repair(path: &Path, redaction_only: bool) -> Result<()> {
    let mut current = read_state(path)?;
    if current.pending {
        // A full repair (including crash recovery) always takes precedence.
        current.redaction_only &= redaction_only;
        // A prior attempt may have failed its final directory fsync after
        // installing the pending file. Re-establish durability before another
        // caller is allowed to commit canonical deletion.
        return write_state(path, current);
    }
    let epoch = current
        .epoch
        .checked_add(1)
        .ok_or_else(|| unavailable(path, "the privacy epoch is exhausted"))?;
    write_state(
        path,
        State {
            version: STATE_VERSION,
            epoch,
            pending: true,
            redaction_only,
        },
    )
}

pub fn repair_pending(database: &Path) -> Result<bool> {
    Ok(current_epoch_and_pending(database)?.1)
}

/// Read the current durable privacy fence `(epoch, pending)` without failing
/// when a forget repair is pending. Used by canonical replay to detect
/// mid-rebuild withdrawals and fence transitions.
pub(crate) fn current_epoch_and_pending(database: &Path) -> Result<(u64, bool)> {
    if database == Path::new(":memory:") {
        return Ok((0, false));
    }
    let logical_fence = state_path_for_database(database);
    let logical = read_state(&logical_fence)?;
    let (target_epoch, target_pending) = match resolve_if_present(database, &logical_fence)? {
        Some(resolved) => {
            let target_fence = state_path_for_database(&resolved);
            if target_fence != logical_fence {
                let target = read_state(&target_fence)?;
                (target.epoch, target.pending)
            } else {
                (0, false)
            }
        }
        None => (0, false),
    };
    Ok((
        logical.epoch.max(target_epoch),
        logical.pending || target_pending,
    ))
}

/// Clear pending only after canonical-derived and lexical repairs complete.
/// Preserve the epoch permanently so an old pinned reader stays invalidated.
pub fn complete_forget(database: &Path) -> Result<()> {
    if database == Path::new(":memory:") {
        return Ok(());
    }
    complete_repair(database, false)
}

/// Called under the index writer lease after an authoritative publication.
/// Never release a forget fence, even when it shares this database and epoch.
pub(crate) fn complete_redaction(database: &Path) -> Result<()> {
    if !read_state(&state_path_for_database(database))?.redaction_only {
        return Ok(());
    }
    complete_repair(database, true)
}

fn complete_repair(database: &Path, redaction_only: bool) -> Result<()> {
    let path = mutation_fence(database)?;
    let mut current = read_state(&path)?;
    if !current.pending || (redaction_only && !current.redaction_only) {
        return Ok(());
    }
    current.pending = false;
    current.redaction_only = false;
    write_state(&path, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(error: &anyhow::Error) -> &'static str {
        error.downcast_ref::<PrivacyError>().unwrap().kind()
    }

    #[test]
    fn redaction_revokes_pinned_readers_without_clearing_a_forget() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("agent_search.db");
        let index = root.path().join("index/v9-quill");
        fs::create_dir_all(&index)?;
        fs::write(&db, [])?;
        let pinned = PrivacySnapshot::for_index(&index)?;
        let archive = PrivacySnapshot::for_database(&db)?;
        begin_redaction(&db, &index)?;
        assert!(repair_pending(&db)?);
        let fence = state_path_for_database(&db);
        let pending = fs::read(&fence)?;
        begin_redaction(&db, &index)?;
        assert_eq!(fs::read(&fence)?, pending);
        for error in [
            pinned.validate().unwrap_err(),
            archive.validate().unwrap_err(),
            PrivacySnapshot::for_index(&index).unwrap_err(),
            PrivacySnapshot::for_database(&db).unwrap_err(),
        ] {
            assert_eq!(kind(&error), "redaction-repair-pending");
            assert!(is_privacy_error_message(&error.to_string()));
        }
        complete_redaction(&db)?;
        assert!(!repair_pending(&db)?);
        for old in [pinned, archive] {
            assert_eq!(
                kind(&old.validate().unwrap_err()),
                "privacy-snapshot-invalidated"
            );
        }
        let published = PrivacySnapshot::for_index(&index)?;
        assert_eq!(published.epoch, 1);
        complete_redaction(&db)?;
        published.validate()?;
        // Startup recovery upgrades an interrupted redaction to full repair.
        begin_redaction(&db, &index)?;
        begin_forget(&db)?;
        begin_redaction(&db, &index)?;
        complete_redaction(&db)?;
        assert!(repair_pending(&db)?);
        assert_eq!(
            kind(&published.validate().unwrap_err()),
            "forget-repair-pending"
        );
        complete_forget(&db)?;
        assert_eq!(PrivacySnapshot::for_database(&db)?.epoch, 2);
        Ok(())
    }

    #[test]
    fn redaction_refuses_an_index_with_a_different_reader_fence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("agent_search.db");
        let index = root.path().join("elsewhere/index/v9-quill");
        fs::create_dir_all(&index)?;
        fs::write(&db, [])?;
        let error = begin_redaction(&db, &index).unwrap_err();
        assert_eq!(kind(&error), "privacy-state-unavailable");
        assert!(!repair_pending(&db)?);
        assert!(!state_path_for_index(&index).exists());
        Ok(())
    }

    #[test]
    fn forget_admission_is_read_only_and_uses_the_same_database_free_fence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("agent_search.db");
        let index = root.path().join("index/v9-quill");
        let database = PrivacySnapshot::for_database(&db)?;
        let lexical = PrivacySnapshot::for_index(&index)?;
        // The fence is shared, while each snapshot binds its own asset path.
        assert_eq!(database.path, lexical.path);
        assert_eq!(database.epoch, lexical.epoch);
        database.validate()?;
        lexical.validate()?;
        assert!(!repair_pending(&db)?);
        complete_forget(&db)?;
        assert_eq!(fs::read_dir(root.path())?.count(), 0);
        begin_forget(&db)?;
        let fence = fs::read(state_path_for_database(&db))?;
        for snapshot in [database, lexical] {
            assert_eq!(
                kind(&snapshot.validate().unwrap_err()),
                "forget-repair-pending"
            );
        }
        assert_eq!(fs::read(state_path_for_database(&db))?, fence);
        Ok(())
    }

    #[test]
    fn forget_epoch_refuses_inflight_and_pinned_readers_through_repair() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("archive.db");
        let before = PrivacySnapshot::for_database(&db)?;
        before.validate()?;
        begin_forget(&db)?;
        assert!(repair_pending(&db)?);
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(
            kind(&PrivacySnapshot::for_database(&db).unwrap_err()),
            "forget-repair-pending"
        );
        let pending_bytes = fs::read(state_path_for_database(&db))?;
        begin_forget(&db)?;
        assert_eq!(fs::read(state_path_for_database(&db))?, pending_bytes);
        complete_forget(&db)?;
        assert!(!repair_pending(&db)?);
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        let repaired = PrivacySnapshot::for_database(&db)?;
        repaired.validate()?;
        assert_ne!(before, repaired);
        begin_forget(&db)?;
        complete_forget(&db)?;
        assert_eq!(
            kind(&repaired.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        PrivacySnapshot::for_database(&db)?.validate()?;
        Ok(())
    }

    #[test]
    fn forget_fence_rejects_corrupt_unknown_and_oversized_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("archive.db");
        let old = PrivacySnapshot::for_database(&db)?;
        let path = state_path_for_database(&db);
        fs::create_dir_all(parent_directory(&path))?;
        for invalid in [
            Vec::new(),
            br#"{"version":1,"epoch":1"#.to_vec(),
            br#"{"version":2,"epoch":1,"pending":false}"#.to_vec(),
            br#"{"version":1,"epoch":0,"pending":false}"#.to_vec(),
            br#"{"version":1,"epoch":1,"pending":false,"extra":true}"#.to_vec(),
            vec![b' '; MAX_STATE_BYTES as usize + 1],
        ] {
            fs::write(&path, &invalid)?;
            for error in [
                old.validate().unwrap_err(),
                begin_forget(&db).unwrap_err(),
                complete_forget(&db).unwrap_err(),
            ] {
                assert_eq!(kind(&error), "privacy-state-unavailable");
                assert!(is_privacy_error_message(&error.to_string()));
            }
            assert_eq!(fs::read(&path)?, invalid);
        }
        Ok(())
    }

    #[test]
    fn forget_epoch_overflow_refuses_without_replacing_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("archive.db");
        let path = state_path_for_database(&db);
        write_state(
            &path,
            State {
                version: STATE_VERSION,
                epoch: u64::MAX,
                pending: false,
                redaction_only: false,
            },
        )?;
        let before = fs::read(&path)?;
        assert_eq!(
            kind(&begin_forget(&db).unwrap_err()),
            "privacy-state-unavailable"
        );
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn forget_memory_archive_never_uses_a_relative_disk_fence() -> Result<()> {
        let db = Path::new(":memory:");
        let snapshot = PrivacySnapshot::for_database(db)?;
        assert!(snapshot.path.is_none());
        begin_forget(db)?;
        snapshot.validate()?;
        assert!(!repair_pending(db)?);
        complete_forget(db)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_fence_refuses_symlinks_without_following_or_overwriting_them() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let db = root.path().join("archive.db");
        let path = state_path_for_database(&db);
        fs::create_dir_all(parent_directory(&path))?;
        let target = root.path().join("other-file");
        let contents = br#"{"version":1,"epoch":1,"pending":false}"#;
        fs::write(&target, contents)?;
        symlink(&target, &path)?;
        assert_eq!(
            kind(&PrivacySnapshot::for_database(&db).unwrap_err()),
            "privacy-state-unavailable"
        );
        assert_eq!(
            kind(&begin_forget(&db).unwrap_err()),
            "privacy-state-unavailable"
        );
        assert_eq!(fs::read(&target)?, contents);
        assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_index_alias_observes_the_target_fence_and_cannot_be_retargeted() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let db = root.path().join("archive/agent_search.db");
        let index = root.path().join("archive/index/v9-quill");
        fs::create_dir_all(&index)?;
        let alias = root.path().join("index-alias");
        symlink(&index, &alias)?;
        let before = PrivacySnapshot::for_index(&alias)?;
        before.validate()?;
        begin_forget(&db)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(
            kind(&PrivacySnapshot::for_index(&alias).unwrap_err()),
            "forget-repair-pending"
        );
        complete_forget(&db)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        let fresh = PrivacySnapshot::for_index(&alias)?;
        fresh.validate()?;

        let other_index = root.path().join("another/index/v9-quill");
        fs::create_dir_all(&other_index)?;
        let other_alias = root.path().join("other-alias");
        symlink(&other_index, &other_alias)?;
        fs::rename(&other_alias, &alias)?;
        assert_eq!(
            kind(&fresh.validate().unwrap_err()),
            "privacy-snapshot-invalidated",
            "an alias change during reader admission must not bless another archive"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_index_alias_observes_its_configured_archive_fence() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let database = root.path().join("configured/agent_search.db");
        let alias = root.path().join("configured/index/v9-quill");
        let target = root.path().join("detached/index/v9-quill");
        fs::create_dir_all(parent_directory(&alias))?;
        fs::create_dir_all(&target)?;
        symlink(&target, &alias)?;
        let before = PrivacySnapshot::for_index(&alias)?;
        before.validate()?;
        assert!(!state_path_for_index(&alias).exists());
        assert!(!state_path_for_index(&target).exists());

        begin_forget(&database)?;
        let pending = fs::read(state_path_for_index(&alias))?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(
            kind(&PrivacySnapshot::for_index(&alias).unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(fs::read(state_path_for_index(&alias))?, pending);
        complete_forget(&database)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        let repaired = fs::read(state_path_for_index(&alias))?;
        PrivacySnapshot::for_index(&alias)?.validate()?;
        assert_eq!(fs::read(state_path_for_index(&alias))?, repaired);
        assert!(!state_path_for_index(&target).exists());
        assert_eq!(fs::canonicalize(&alias)?, fs::canonicalize(&target)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_database_alias_observes_both_logical_and_target_fences() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let db = root.path().join("archive/agent_search.db");
        let alias = root.path().join("configured/archive.db");
        fs::create_dir_all(parent_directory(&db))?;
        fs::create_dir_all(parent_directory(&alias))?;
        // Admission checks filesystem identity, never SQLite contents.
        let contents = b"identity-only archive fixture";
        fs::write(&db, contents)?;
        symlink(&db, &alias)?;
        let before = PrivacySnapshot::for_database(&alias)?;
        before.validate()?;
        assert!(!state_path_for_database(&alias).exists());
        assert!(!state_path_for_database(&db).exists());

        begin_forget(&db)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(
            kind(&PrivacySnapshot::for_database(&alias).unwrap_err()),
            "forget-repair-pending"
        );
        complete_forget(&db)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        let target_repaired = PrivacySnapshot::for_database(&alias)?;
        let target_bytes = fs::read(state_path_for_database(&db))?;
        target_repaired.validate()?;
        assert_eq!(fs::read(state_path_for_database(&db))?, target_bytes);

        // Resolving the alias must not discard a configured-path fence left
        // by an older writer. New mutations through this alias are refused.
        let logical_fence = state_path_for_database(&alias);
        write_state(
            &logical_fence,
            State {
                version: STATE_VERSION,
                epoch: 1,
                pending: true,
                redaction_only: false,
            },
        )?;
        assert!(repair_pending(&alias)?);
        assert_eq!(
            kind(&target_repaired.validate().unwrap_err()),
            "forget-repair-pending"
        );
        assert_eq!(
            kind(&PrivacySnapshot::for_database(&alias).unwrap_err()),
            "forget-repair-pending"
        );
        write_state(
            &logical_fence,
            State {
                version: STATE_VERSION,
                epoch: 1,
                pending: false,
                redaction_only: false,
            },
        )?;
        assert_eq!(
            kind(&target_repaired.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        let repaired = PrivacySnapshot::for_database(&alias)?;
        let logical_bytes = fs::read(state_path_for_database(&alias))?;
        repaired.validate()?;
        assert_eq!(fs::read(state_path_for_database(&alias))?, logical_bytes);
        assert_eq!(fs::read(state_path_for_database(&db))?, target_bytes);
        assert_eq!(fs::read(&db)?, contents);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_cross_directory_alias_refuses_before_admitting_deletion_or_clearing_repair()
    -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let database = root.path().join("archive/agent_search.db");
        let alias = root.path().join("configured/archive.db");
        fs::create_dir_all(parent_directory(&database))?;
        fs::create_dir_all(parent_directory(&alias))?;
        let contents = b"canonical archive identity and retained history";
        fs::write(&database, contents)?;
        symlink("../archive/agent_search.db", &alias)?;
        let canonical = fs::canonicalize(&database)?;
        let target_reader = PrivacySnapshot::for_database(&database)?;
        let alias_reader = PrivacySnapshot::for_database(&alias)?;
        let index_reader =
            PrivacySnapshot::for_index(&parent_directory(&database).join("index/v9-quill"))?;

        for mutation in [begin_forget, complete_forget] {
            let error = mutation(&alias).expect_err("alias-only repair cannot protect the target");
            assert_eq!(kind(&error), "privacy-state-unavailable");
            let message = error.to_string();
            assert!(message.contains("Reopen using --db"), "{message}");
            assert!(
                message.contains(canonical.to_string_lossy().as_ref()),
                "{message}"
            );
            assert!(!state_path_for_database(&database).exists());
            assert!(!state_path_for_database(&alias).exists());
            assert!(!parent_directory(&database).join("index").exists());
            assert!(!parent_directory(&alias).join("index").exists());
            assert_eq!(fs::read(&database)?, contents);
            assert_eq!(
                fs::read_link(&alias)?,
                Path::new("../archive/agent_search.db")
            );
            target_reader.validate()?;
            alias_reader.validate()?;
            index_reader.validate()?;
        }
        assert!(!repair_pending(&alias)?);

        // The named remedy protects both canonical and aliased database
        // readers, plus the canonical database-free lexical reader.
        begin_forget(&canonical)?;
        assert!(repair_pending(&database)?);
        assert!(repair_pending(&alias)?);
        for reader in [&target_reader, &alias_reader, &index_reader] {
            assert_eq!(
                kind(&reader.validate().unwrap_err()),
                "forget-repair-pending"
            );
        }
        let pending = fs::read(state_path_for_database(&database))?;
        assert_eq!(
            kind(&complete_forget(&alias).unwrap_err()),
            "privacy-state-unavailable"
        );
        assert_eq!(fs::read(state_path_for_database(&database))?, pending);
        assert!(repair_pending(&alias)?);
        assert!(!state_path_for_database(&alias).exists());

        complete_forget(&canonical)?;
        assert!(!repair_pending(&alias)?);
        for reader in [target_reader, alias_reader, index_reader] {
            assert_eq!(
                kind(&reader.validate().unwrap_err()),
                "privacy-snapshot-invalidated"
            );
        }
        PrivacySnapshot::for_database(&database)?.validate()?;
        PrivacySnapshot::for_database(&alias)?.validate()?;
        PrivacySnapshot::for_index(&parent_directory(&database).join("index/v9-quill"))?
            .validate()?;
        assert_eq!(fs::read(&database)?, contents);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_filename_and_directory_aliases_share_one_canonical_fence() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let directory = root.path().join("archive");
        fs::create_dir(&directory)?;
        let database = directory.join("agent_search.db");
        let filename_alias = directory.join("same-parent.db");
        let directory_alias = root.path().join("current");
        let contents = b"one archive and one derived-assets directory";
        fs::write(&database, contents)?;
        symlink("agent_search.db", &filename_alias)?;
        symlink("archive", &directory_alias)?;

        for alias in [filename_alias, directory_alias.join("./agent_search.db")] {
            let before = PrivacySnapshot::for_database(&database)?;
            let alias_before = PrivacySnapshot::for_database(&alias)?;
            begin_forget(&alias)?;
            assert!(repair_pending(&database)?);
            assert!(repair_pending(&alias)?);
            assert_eq!(
                fs::read(state_path_for_database(&database))?,
                fs::read(state_path_for_database(&alias))?
            );
            for reader in [&before, &alias_before] {
                assert_eq!(
                    kind(&reader.validate().unwrap_err()),
                    "forget-repair-pending"
                );
            }
            complete_forget(&alias)?;
            assert!(!repair_pending(&database)?);
            assert!(!repair_pending(&alias)?);
            for reader in [before, alias_before] {
                assert_eq!(
                    kind(&reader.validate().unwrap_err()),
                    "privacy-snapshot-invalidated"
                );
            }
            PrivacySnapshot::for_database(&alias)?.validate()?;
            assert_eq!(fs::read(&database)?, contents);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_alias_pending_probe_refuses_unreadable_target_state() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let database = root.path().join("archive/agent_search.db");
        let alias = root.path().join("configured/archive.db");
        fs::create_dir_all(parent_directory(&database))?;
        fs::create_dir_all(parent_directory(&alias))?;
        fs::write(&database, b"archive identity")?;
        symlink(&database, &alias)?;
        let fence = state_path_for_database(&database);
        fs::create_dir_all(parent_directory(&fence))?;
        let malformed = b"{incomplete privacy state";
        fs::write(&fence, malformed)?;
        assert_eq!(
            kind(&repair_pending(&alias).unwrap_err()),
            "privacy-state-unavailable"
        );
        assert_eq!(fs::read(&fence)?, malformed);
        assert!(!state_path_for_database(&alias).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_database_alias_retargeting_invalidates_equal_epochs() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let first = root.path().join("first/archive.db");
        let second = root.path().join("second/archive.db");
        let alias = root.path().join("links/archive.db");
        for path in [&first, &second, &alias] {
            fs::create_dir_all(parent_directory(path))?;
        }
        fs::write(&first, b"first identity")?;
        fs::write(&second, b"second identity")?;
        symlink("../first/archive.db", &alias)?;
        let before = PrivacySnapshot::for_database(&alias)?;
        before.validate()?;
        let replacement = root.path().join("links/replacement");
        symlink("../second/archive.db", &replacement)?;
        fs::rename(&replacement, &alias)?;
        assert_eq!(
            kind(&before.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );

        let fresh = PrivacySnapshot::for_database(&alias)?;
        fresh.validate()?;
        begin_forget(&first)?;
        fresh.validate()?;
        assert_eq!(fs::read(&alias)?, b"second identity");
        assert!(!state_path_for_database(&alias).exists());
        assert!(!state_path_for_database(&second).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_dangling_alias_is_unavailable_but_an_absent_asset_is_allowed() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let absent = root.path().join("absent");
        let alias = root.path().join("alias");
        symlink(&absent, &alias)?;
        for capture in [PrivacySnapshot::for_database, PrivacySnapshot::for_index] {
            assert_eq!(
                kind(&capture(&alias).unwrap_err()),
                "privacy-state-unavailable"
            );
            capture(&absent)?.validate()?;
        }
        assert_eq!(fs::read_link(&alias)?, absent);
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forget_path_binding_refuses_alias_introduction_after_admission() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new().disable_cleanup(true).tempdir()?;
        let database = root.path().join("database.db");
        let target = root.path().join("target/archive.db");
        fs::create_dir_all(parent_directory(&target))?;
        fs::write(&database, b"original identity")?;
        fs::write(&target, b"other identity")?;
        let original = PrivacySnapshot::for_database(&database)?;
        fs::rename(&database, root.path().join("retained-original.db"))?;
        symlink(&target, &database)?;
        assert_eq!(
            kind(&original.validate().unwrap_err()),
            "privacy-snapshot-invalidated"
        );
        PrivacySnapshot::for_database(&database)?.validate()?;

        let missing = root.path().join("missing");
        let database = PrivacySnapshot::for_database(&missing)?;
        let index = PrivacySnapshot::for_index(&missing)?;
        symlink(&target, &missing)?;
        for snapshot in [database, index] {
            assert_eq!(
                kind(&snapshot.validate().unwrap_err()),
                "privacy-snapshot-invalidated"
            );
        }
        PrivacySnapshot::for_database(&missing)?.validate()?;
        PrivacySnapshot::for_index(&missing)?.validate()?;
        assert!(!state_path_for_database(&missing).exists());
        assert!(!state_path_for_index(&missing).exists());
        Ok(())
    }
}
