//! Connector for MiniMax Code v2 sessions (GH #591).
//!
//! Implementation lives in `franken_agent_detection::connectors::mcode`.

pub use franken_agent_detection::McodeConnector;

use std::path::{Component, Path, PathBuf};

/// Whether `path` lies in a MiniMax Code data folder. Its transcripts are
/// Pi-agent message records, which other recursive readers can mistake for
/// their own, so only the `mcode` reader may admit conversations from it.
/// Matches the native `.minimax` folder anywhere in the path, and the `v2`
/// tree of a relocated folder (`MINIMAX_DATA_DIR`, or `MAVIS_DATA_DIR`).
pub(crate) fn owns_path(path: &Path) -> bool {
    let native = |path: &Path| {
        path.components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(|part| part.eq_ignore_ascii_case(".minimax"))
        })
    };
    if native(path) || dunce::canonicalize(path).is_ok_and(|canonical| native(&canonical)) {
        return true;
    }
    // Only `v2` holds sessions. Claiming the whole relocated folder would let
    // a mistaken setting such as the home directory hide every other store.
    data_root_override().is_some_and(|root| path.starts_with(root.join("v2")))
}

/// The relocated data folder, chosen as the reader chooses it.
fn data_root_override() -> Option<PathBuf> {
    ["MINIMAX_DATA_DIR", "MAVIS_DATA_DIR"]
        .into_iter()
        .find_map(|key| {
            let raw = std::env::var(key).ok()?;
            let value = raw.trim();
            (!value.is_empty()).then(|| PathBuf::from(value))
        })
}

/// The data root the reader selects, including the native home fallback.
/// Mirrors `mcode_paths::data_root` in FAD main, which is crate-private, so
/// the watch census cannot ask the reader where its catalog lives.
fn data_root() -> Option<PathBuf> {
    data_root_override().or_else(|| dirs::home_dir().map(|home| home.join(".minimax")))
}

fn name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

/// Port of `mcode_paths::out_of_scope`: operational trees are never catalog
/// candidates. A configured data home or a standalone export may itself live
/// anywhere (e.g. /backups).
fn out_of_scope(path: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            return true;
        }
        prefix.push(component.as_os_str());
        if prefix.ends_with("v2/sqlite/backups")
            || prefix.ends_with("v2/observability")
            || prefix.ends_with("v2/mcode/drafts")
        {
            return true;
        }
        let Some(parent) = prefix.parent() else {
            continue;
        };
        match name(&prefix) {
            Some("auth" | "integrations")
                if parent.ends_with(".minimax")
                    || data_root().as_deref() == Some(parent)
                    || parent.join("v2/sessions").is_dir()
                    || parent.join("v2/sqlite").is_dir() =>
            {
                return true;
            }
            // Also recognize the children of a detached session export
            // without opening its manifest or following artifact paths.
            Some("snapshots" | "reports")
                if sessions_ancestor(parent)
                    .is_some_and(|sessions| partition_depth(parent, sessions) == Some(4))
                    || (parent.join("manifest.json").is_file()
                        && parent.join("messages.jsonl").is_file()) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_partition(depth: usize, s: &str) -> bool {
    match depth {
        0 => digits(s, 4),
        1 => digits(s, 2) && ("01"..="12").contains(&s),
        2 => digits(s, 2) && ("01"..="31").contains(&s),
        3 => {
            let Some((clock, id)) = s.split_once("-session_") else {
                return false;
            };
            let mut parts = clock.split('-');
            [2, 2, 2, 3]
                .iter()
                .all(|len| parts.next().is_some_and(|v| digits(v, *len)))
                && parts.next().is_none()
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_+=".contains(&b))
        }
        _ => false,
    }
}

fn sessions_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors()
        .take_while(|p| !matches!(name(p), Some(".minimax" | "v2")))
        .find(|p| name(p) == Some("sessions"))
}

fn partition_depth(dir: &Path, sessions: &Path) -> Option<usize> {
    let mut depth = 0;
    for component in dir.strip_prefix(sessions).ok()?.components() {
        if !is_partition(depth, component.as_os_str().to_str()?) {
            return None;
        }
        depth += 1;
    }
    Some(depth)
}

fn selected_dir(path: &Path) -> &Path {
    if matches!(name(path), Some("messages.jsonl" | "manifest.json")) {
        path.parent().unwrap_or(path)
    } else {
        path
    }
}

fn selected_db_v2(path: &Path) -> Option<&Path> {
    let sqlite = if path.ends_with("v2/sqlite") {
        path
    } else if matches!(
        name(path),
        Some("runtime-state.sqlite" | "runtime-state.sqlite-wal" | "runtime-state.sqlite-shm")
    ) {
        path.parent()?
    } else {
        return None;
    };
    sqlite
        .ends_with("v2/sqlite")
        .then(|| sqlite.parent())
        .flatten()
}

fn data_v2(path: &Path) -> PathBuf {
    if name(path) == Some("v2") {
        path.to_owned()
    } else if !path.ends_with(".minimax")
        && !path.join("v2").exists()
        && path.join(".minimax").is_dir()
    {
        path.join(".minimax/v2")
    } else {
        path.join("v2")
    }
}

/// The visibility catalog the reader consults for `root`, found lexically
/// without opening it. Port of `mcode_paths::database_for` in FAD main
/// (crate-private there); the old pin exposed it as
/// `McodeConnector::database_for_root`, which main's refactor dropped. The
/// scanner still verifies DB ownership, exclusions, and schema before
/// opening a live database or any of its sidecars.
pub(crate) fn database_for_root(selected: &Path) -> Option<PathBuf> {
    if out_of_scope(selected) {
        return None;
    }
    let dir = selected_dir(selected);
    let v2 = if let Some(v2) = selected_db_v2(selected) {
        v2.to_owned()
    } else if let Some(sessions) = sessions_ancestor(dir) {
        let depth = partition_depth(dir, sessions)?;
        if !sessions.ends_with("v2/sessions") || (dir != selected && depth != 4) {
            return None;
        }
        sessions.parent()?.to_owned()
    } else if dir == selected && (selected.is_dir() || selected.ends_with(".minimax")) {
        data_v2(dir)
    } else {
        return None;
    };
    Some(v2.join("sqlite/runtime-state.sqlite"))
}

#[cfg(test)]
mod tests {
    use super::{database_for_root, owns_path};
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn the_native_folder_is_owned_wherever_it_is() {
        for path in [
            "/home/u/.minimax",
            "/home/u/.minimax/v2/sessions/2026/12/04/x-session_y/messages.jsonl",
            "/backup/home/.minimax/v2/llm-call.json",
            "/Users/u/.MiniMax/v2/sessions",
        ] {
            assert!(owns_path(Path::new(path)), "{path}");
        }
        for path in [
            "/home/u/.minimax-backup/v2/sessions",
            "/home/u/minimax/v2/sessions",
            "/home/u/.pi/agent/sessions",
        ] {
            assert!(!owns_path(Path::new(path)), "{path}");
        }
    }

    fn session_dir(root: &Path) -> PathBuf {
        let dir = root.join("v2/sessions/2026/12/04/10-20-30-123-session_abc");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn catalog_is_found_from_every_root_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join(".minimax");
        let session = session_dir(&data);
        let catalog = data.join("v2/sqlite/runtime-state.sqlite");

        // The data folder itself.
        assert_eq!(database_for_root(&data), Some(catalog.clone()));
        // The v2 tree.
        assert_eq!(database_for_root(&data.join("v2")), Some(catalog.clone()));
        // A session directory at partition depth 4.
        assert_eq!(database_for_root(&session), Some(catalog.clone()));
        // A record file inside that session directory.
        let messages = session.join("messages.jsonl");
        fs::write(&messages, b"").unwrap();
        assert_eq!(database_for_root(&messages), Some(catalog.clone()));
        // The catalog database itself, and its WAL sidecar.
        fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        fs::write(&catalog, b"").unwrap();
        assert_eq!(database_for_root(&catalog), Some(catalog.clone()));
        let wal = catalog.with_extension("sqlite-wal");
        fs::write(&wal, b"").unwrap();
        assert_eq!(database_for_root(&wal), Some(catalog.clone()));
    }

    #[test]
    fn operational_trees_are_out_of_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join(".minimax");
        session_dir(&data);
        for suffix in ["v2/sqlite/backups", "v2/observability", "v2/mcode/drafts"] {
            let dir = data.join(suffix);
            fs::create_dir_all(&dir).unwrap();
            assert_eq!(database_for_root(&dir), None, "{suffix}");
        }
        // ParentDir components are always out of scope.
        assert_eq!(
            database_for_root(&data.join("v2/../v2")),
            None,
            "parent dir"
        );
    }
}
