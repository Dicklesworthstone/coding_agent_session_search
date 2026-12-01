//! Resolve native parser inputs inside opaque SSH transport buckets.
//! The original bucket stays authoritative for mirror fingerprints, recursive
//! watches and provenance. In particular, a Cursor WAL change still invalidates
//! the bucket fingerprint when the database file itself has not changed.

use std::path::{Component, Path, PathBuf};

use crate::connectors::ScanRoot;

pub(super) fn scan_path(provider: &str, root: &ScanRoot, fallback: &Path) -> Option<PathBuf> {
    let Some(source) = root.mirrored_source_path.as_deref() else {
        return Some(fallback.to_owned());
    };
    if !root.origin.kind.is_remote() {
        return Some(fallback.to_owned());
    }
    if let Some((owner, store)) = crate::sources::sync::native_transcript_store(source) {
        if provider != owner {
            return None;
        }
        let mut native = root.path.clone();
        if !plain_directory(&native) || native.components().any(|part| part == Component::ParentDir)
        {
            return None;
        }
        for component in store.split('/') {
            native.push(component);
            match native.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                // Keep the pinned parser's existing explicit-root handling for
                // legacy mirrors until a sync has created its native subtree.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Some(fallback.to_owned());
                }
                _ => return None,
            }
        }
        if fallback == root.path.as_path() {
            return Some(native);
        }
        // Events in an old additive copy must not reintroduce it as a
        // second source after the native subtree is available.
        return fallback.starts_with(&native).then(|| fallback.to_owned());
    }
    if !matches!(provider, "cline" | "cursor") {
        return Some(fallback.to_owned());
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .collect();
    let leaf = match (provider, parts.as_slice()) {
        (
            "cline",
            [
                ..,
                "globalStorage",
                leaf @ ("saoudrizwan.claude-dev" | "rooveterinaryinc.roo-cline"),
            ],
        ) => *leaf,
        (
            "cursor",
            [.., "Cursor", "User", "globalStorage", "state.vscdb"]
            | [.., "Cursor", "User", "workspaceStorage", _, "state.vscdb"],
        ) => "state.vscdb",
        _ => return Some(fallback.to_owned()),
    };
    let bucket = &root.path;
    if source.chars().any(char::is_control)
        || parts.iter().any(|part| matches!(*part, "." | ".."))
        || bucket.components().any(|part| part == Component::ParentDir)
        || !plain_directory(bucket)
    {
        return None;
    }

    let selected = bucket.join(leaf);
    if provider == "cursor" {
        return selected
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
            .then_some(selected);
    }
    // rsync can copy the contents of a store, while other transfers retain the
    // extension directory. Prefer the established flat tasks if both exist.
    match bucket.join("tasks").symlink_metadata() {
        Ok(meta) => return meta.is_dir().then(|| bucket.clone()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    match selected.symlink_metadata() {
        // FAD also supports direct <store>/<task-id> legacy layouts.
        // Preserve that parser input when the transfer copied the contents.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(bucket.clone()),
        Ok(meta) if meta.is_dir() => match selected.join("tasks").symlink_metadata() {
            Ok(tasks) => tasks.is_dir().then_some(selected),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(selected),
            Err(_) => None,
        },
        _ => None,
    }
}

fn plain_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::Origin;
    use std::fs;

    #[test]
    fn cline_retained_and_flat_stores_prefer_existing_flat_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("opaque");
        let retained = bucket.join("saoudrizwan.claude-dev");
        let root = ScanRoot::remote(bucket.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path(r"C:\Code\User\globalStorage\saoudrizwan.claude-dev\");
        fs::create_dir_all(retained.join("tasks")).unwrap();
        assert_eq!(scan_path("cline", &root, &bucket), Some(retained));
        fs::create_dir_all(bucket.join("tasks")).unwrap();
        assert_eq!(scan_path("cline", &root, &bucket), Some(bucket.clone()));
    }

    #[test]
    fn legacy_direct_cline_tasks_keep_the_original_parser_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("opaque");
        let task = bucket.join("12345");
        std::fs::create_dir_all(&task).unwrap();
        std::fs::write(task.join("ui_messages.json"), b"[]").unwrap();
        let root = ScanRoot::remote(bucket.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/Code/User/globalStorage/saoudrizwan.claude-dev");
        assert_eq!(scan_path("cline", &root, &bucket), Some(bucket.clone()));
    }

    #[test]
    fn cursor_selected_database_never_widens_to_sibling_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("opaque");
        let root = ScanRoot::remote(bucket.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/.config/Cursor/User/globalStorage/state.vscdb");
        fs::create_dir_all(bucket.join("workspaceStorage/decoy")).unwrap();
        fs::write(bucket.join("workspaceStorage/decoy/state.vscdb"), b"decoy").unwrap();
        assert_eq!(scan_path("cursor", &root, &bucket), None);

        let db = bucket.join("state.vscdb");
        fs::write(&db, b"selected").unwrap();
        assert_eq!(scan_path("cursor", &root, &bucket), Some(db));
        let local = ScanRoot::local(bucket.clone());
        assert_eq!(scan_path("cursor", &local, &bucket), Some(bucket.clone()));
    }

    #[test]
    fn native_transcript_inputs_preserve_offline_fallback_until_synced() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("opaque");
        fs::create_dir_all(bucket.join("sessions")).unwrap();
        let root = ScanRoot::remote(bucket.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/.kimi-code/sessions");
        assert_eq!(scan_path("kimi", &root, &bucket), Some(bucket.clone()));
        let native = bucket.join(".kimi-code/sessions");
        fs::create_dir_all(&native).unwrap();
        assert_eq!(scan_path("kimi", &root, &bucket), Some(native.clone()));
        let wire = native.join("project/id/wire.jsonl");
        assert_eq!(scan_path("kimi", &root, &wire), Some(wire.clone()));
        assert!(scan_path("kimi", &root, &bucket.join("sessions/old/wire.jsonl")).is_none());
        assert!(scan_path("clawdbot", &root, &bucket).is_none());
        assert!(bucket.join("sessions").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn inferred_editor_inputs_reject_symlink_substitution() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("opaque");
        let other = tmp.path().join("other");
        fs::create_dir_all(&bucket).unwrap();
        fs::create_dir_all(other.join("tasks")).unwrap();
        fs::write(other.join("state.vscdb"), b"outside").unwrap();
        symlink(&other, bucket.join("rooveterinaryinc.roo-cline")).unwrap();
        symlink(&other, bucket.join(".kiro")).unwrap();
        symlink(other.join("state.vscdb"), bucket.join("state.vscdb")).unwrap();
        for (provider, source) in [
            ("kiro", "~/.kiro/sessions/cli"),
            (
                "cline",
                "~/Code/User/globalStorage/rooveterinaryinc.roo-cline",
            ),
            (
                "cursor",
                "~/Cursor/User/workspaceStorage/project/state.vscdb",
            ),
        ] {
            let root = ScanRoot::remote(bucket.clone(), Origin::remote("laptop"), None)
                .with_mirrored_source_path(source);
            assert_eq!(scan_path(provider, &root, &bucket), None);
        }
    }
}
