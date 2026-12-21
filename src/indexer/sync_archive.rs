//! Read-only archive witnesses for completed remote-source indexing.
//!
//! A pathname can name a restored or newly created archive. Bind source reuse
//! to both its durable canonical identity and its native file incarnation,
//! keeping the mutation sequence separate so ordinary appends remain reusable.

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::franken_sync::FileIdentity;
use crate::sources::sync::SyncIndexArchiveWitness;
use crate::storage::sqlite::FrankenStorage;

fn open_regular_file(path: &Path) -> Option<File> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && !metadata.file_type().is_symlink()).then_some(file)
}

fn persistent_file_identity(file: &File) -> Option<Value> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().ok()?;
        let created = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|time| time.as_nanos().to_string());
        Some(serde_json::json!({
            "platform": "unix", "device": metadata.dev(), "inode": metadata.ino(),
            "created_ns": created,
        }))
    }
    #[cfg(windows)]
    {
        let observation =
            crate::connectors::source_dependencies::observation::file_observation_from_handle(
                file,
            )?;
        let native = observation.get("windows")?;
        Some(serde_json::json!({
            "platform": "windows",
            "volume_serial": native.get("volume_serial")?.as_u64()?,
            "file_id": native.get("file_id")?.as_str()?,
            "creation_time_100ns": native.get("creation_time_100ns")?.as_str()?,
        }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

/// Unknown, missing or unreadable authority never certifies a completed scan.
/// This probe does not create an archive, migrate it or repair its WAL index.
pub(super) fn capture(db_path: &Path, scan_contract: &str) -> Option<SyncIndexArchiveWitness> {
    let path = crate::normalize_path_identity(db_path);
    let file = open_regular_file(&path)?;
    // The engine's opaque FileIdentity is only an in-process owner check. Its
    // representation is deliberately never serialized into durable receipts.
    let owner = FileIdentity::from_file(&file).ok()??;
    let native = persistent_file_identity(&file)?;
    let storage =
        FrankenStorage::open_strict_readonly_with_timeout(&path, Duration::from_millis(500))
            .ok()?;
    let witness = (|| {
        if storage.raw().file_identity().ok()?? != owner {
            return None;
        }
        let state = storage.semantic_archive_state().ok()??;
        let current_file = open_regular_file(&path)?;
        if FileIdentity::from_file(&current_file).ok()?? != owner
            || persistent_file_identity(&current_file)? != native
            || crate::normalize_path_identity(db_path) != path
        {
            return None;
        }
        let context = serde_json::to_vec(&(
            "remote-sync-archive-v2",
            &path,
            scan_contract,
            native,
            state.archive_id,
        ))
        .ok()?;
        Some(SyncIndexArchiveWitness {
            context: blake3::hash(&context).to_hex().to_string(),
            mutation_seq: state.mutation_seq,
        })
    })();
    storage.close_without_checkpoint().ok()?;
    witness
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::franken_sync::compat::ConnectionExt;
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use crate::sources::config::SourceDefinition;
    use crate::sources::sync::SyncIndexJournal;
    use anyhow::{Context, Result};

    const POLICY: &str = "sync-archive-test-policy";

    fn write_messages(path: &Path, count: i64) -> Result<()> {
        let storage = FrankenStorage::open(path)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let conversation = Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some("remote-sync-archive".into()),
            title: Some("Remote archive receipt".into()),
            source_path: path.with_extension("jsonl"),
            started_at: Some(1000),
            ended_at: None,
            approx_tokens: None,
            metadata_json: Value::Null,
            messages: (0..count)
                .map(|idx| Message {
                    id: None,
                    idx,
                    role: MessageRole::User,
                    author: None,
                    created_at: Some(1000 + idx),
                    content: format!("remote source message {idx}"),
                    extra_json: Value::Null,
                    snippets: Vec::new(),
                })
                .collect(),
            source_id: "workstation".into(),
            origin_host: Some("workstation".into()),
        };
        storage.insert_conversation_tree(agent, None, &conversation)?;
        // Exercise a checkpoint as well as append: neither changes incarnation.
        storage.close()
    }

    fn witness(path: &Path) -> Result<SyncIndexArchiveWitness> {
        capture(path, POLICY).context("capturing existing archive witness")
    }

    #[test]
    fn completed_sync_remains_reusable_after_canonical_append_and_checkpoint() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        write_messages(&path, 1)?;
        let before = witness(&path)?;
        let source = SourceDefinition::ssh("workstation", "user@workstation");
        let mut journal = SyncIndexJournal::acquire(temp.path())?;
        journal.clear_sources_for_archive([&source], Some(&before))?;
        write_messages(&path, 2)?;
        let after = witness(&path)?;
        assert_eq!(before.context, after.context);
        assert!(after.mutation_seq > before.mutation_seq);
        assert!(after.can_reuse(&before));
        assert!(!journal.mark_pending_for_archive(&source, Some(&after))?);
        journal.clear_sources_for_archive([&source], Some(&after))?;
        drop(journal);

        let mut journal = SyncIndexJournal::acquire(temp.path())?;
        assert!(
            journal.mark_pending_for_archive(&source, Some(&before))?,
            "the higher completion boundary must survive process restart"
        );
        assert_eq!(journal.pending_sources(["workstation"]), ["workstation"]);
        Ok(())
    }

    #[test]
    fn same_path_recreated_archive_does_not_inherit_source_completion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        write_messages(&path, 1)?;
        let before = witness(&path)?;
        let retained = temp.path().join("retained-archive.db");
        crate::storage::sqlite::move_database_bundle(&path, &retained)?;
        crate::storage::sqlite::reserve_path_for_new_archive(&path)?;
        FrankenStorage::open(&path)?.close()?;
        let after = witness(&path)?;
        assert_ne!(before.context, after.context);
        assert!(!after.can_reuse(&before));
        let source = SourceDefinition::ssh("workstation", "user@workstation");
        let mut journal = SyncIndexJournal::acquire(temp.path())?;
        journal.clear_sources_for_archive([&source], Some(&before))?;
        assert!(journal.mark_pending_for_archive(&source, Some(&after))?);
        Ok(())
    }

    #[test]
    fn atomic_restore_of_same_archive_identity_invalidates_completion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        write_messages(&path, 1)?;
        let before = witness(&path)?;
        let restored = temp.path().join("restored.db");
        fs::copy(&path, &restored)?;
        fs::rename(&path, temp.path().join("retained-original.db"))?;
        fs::rename(&restored, &path)?;
        let after = witness(&path)?;
        assert_eq!(before.mutation_seq, after.mutation_seq);
        assert_ne!(
            before.context, after.context,
            "a restored copy keeps its canonical UUID but changes file incarnation"
        );
        assert!(
            !after.can_reuse(&before),
            "zero-transfer completion must reject replacement during transport"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn in_place_snapshot_rollback_cannot_reuse_a_newer_completion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        write_messages(&path, 1)?;
        let old = witness(&path)?;
        // The engine can keep a WAL and its certificate sidecars after the last
        // close, so a snapshot is the whole bundle: a main file restored beside
        // newer sidecars is not the earlier database.
        let bundle = || -> Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
            let mut files = Vec::new();
            for suffix in ["", "-wal", "-wal-cert", "-wal-cert-head", "-shm"] {
                let file = crate::storage::sqlite::database_sidecar_path(&path, suffix);
                if file.exists() {
                    let bytes = fs::read(&file)?;
                    files.push((file, bytes));
                }
            }
            Ok(files)
        };
        let names = |files: &[(std::path::PathBuf, Vec<u8>)]| {
            files
                .iter()
                .map(|(file, _)| file.clone())
                .collect::<Vec<_>>()
        };
        let snapshot = bundle()?;
        write_messages(&path, 2)?;
        let completed = witness(&path)?;
        assert!(completed.mutation_seq > old.mutation_seq);
        let source = SourceDefinition::ssh("workstation", "user@workstation");
        let mut journal = SyncIndexJournal::acquire(temp.path())?;
        journal.clear_sources_for_archive([&source], Some(&completed))?;

        // Overwrite the existing inodes after closing/checkpointing every owner.
        // The native identity and archive UUID survive; the sequence regresses.
        assert_eq!(
            names(&bundle()?),
            names(&snapshot),
            "every close leaves the same bundle files"
        );
        for (file, bytes) in &snapshot {
            fs::write(file, bytes)?;
        }
        let restored = witness(&path)?;
        assert_eq!(restored.context, completed.context);
        assert_eq!(restored.mutation_seq, old.mutation_seq);
        assert!(!restored.can_reuse(&completed));
        assert!(journal.mark_pending_for_archive(&source, Some(&restored))?);
        Ok(())
    }

    #[test]
    fn unavailable_archive_authority_never_creates_or_repairs_a_database() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        assert!(capture(&path, POLICY).is_none());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        assert!(capture(temp.path(), POLICY).is_none());
        fs::write(&path, b"")?;
        assert!(capture(&path, POLICY).is_none());
        assert_eq!(fs::read(&path)?, b"");
        let malformed = temp.path().join("malformed.db");
        let storage = FrankenStorage::open(&malformed)?;
        storage.raw().execute_compat(
            "UPDATE meta SET value = 'invalid-authority' WHERE key = 'semantic_archive_state_v1'",
            &[],
        )?;
        storage.close()?;
        let before = fs::read(&malformed)?;
        assert!(capture(&malformed, POLICY).is_none());
        assert_eq!(fs::read(&malformed)?, before);
        Ok(())
    }
}
