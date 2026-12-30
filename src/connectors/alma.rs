//! Connector for the Alma desktop app's chat history (GH #572).
//!
//! Parsing, discovery and token extraction live in `franken_agent_detection`.
//! Alma keeps provider credentials in the same database as its chats, so the
//! database, its sidecars and the rest of Alma's folder are never raw-mirrored.

pub use franken_agent_detection::{AlmaConnector, is_alma_container};

use std::path::{Path, PathBuf};

const DATABASE: &str = "chat_threads.db";

/// Alma's own folder, `~/Library/Application Support/alma`. As with the
/// reader's default root, only macOS has one.
fn native_store() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::config_dir().map(|dir| dir.join("alma"))
    } else {
        None
    }
}

/// Whether `path` lies in Alma's own folder, which also holds the app's
/// desktop state. Only the Alma reader may admit conversations from it.
pub(crate) fn owns_path(path: &Path) -> bool {
    native_store().is_some_and(|store| super::path_within_store(path, &store))
}

/// The database the reader selects for `root`, found without opening it: the
/// named database (also through one of its sidecars), else `chat_threads.db`
/// in the root or in its `alma` folder.
pub(crate) fn database_for_root(root: &Path) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    let named = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["-wal", "-shm", "-journal"]
                .into_iter()
                .find_map(|suffix| name.strip_suffix(suffix))
                .filter(|owner| !owner.is_empty())
                .unwrap_or(name)
                == DATABASE
        });
    if named {
        return Some(root.with_file_name(DATABASE));
    }
    [root.join(DATABASE), root.join("alma").join(DATABASE)]
        .into_iter()
        .find(|database| database.is_file())
}

#[cfg(test)]
mod tests {
    use super::database_for_root;
    use std::fs;

    #[test]
    fn the_watched_database_is_the_one_the_reader_selects() {
        let temp = tempfile::TempDir::new().unwrap();
        let store = temp.path().join("alma");
        fs::create_dir(&store).unwrap();
        let database = store.join("chat_threads.db");

        // A named database or sidecar selects its database, even before
        // the app creates it.
        for named in [
            "chat_threads.db",
            "chat_threads.db-wal",
            "chat_threads.db-journal",
        ] {
            assert_eq!(
                database_for_root(&store.join(named)).as_deref(),
                Some(database.as_path())
            );
        }
        // A folder selects only a database that exists.
        assert_eq!(database_for_root(&store), None);
        assert_eq!(database_for_root(temp.path()), None);
        fs::write(&database, b"").unwrap();
        assert_eq!(
            database_for_root(&store).as_deref(),
            Some(database.as_path())
        );
        assert_eq!(
            database_for_root(temp.path()).as_deref(),
            Some(database.as_path())
        );
        // Other files and databases are not Alma's.
        for other in ["threads.db", "chat_threads.db.bak", "-wal"] {
            assert_eq!(database_for_root(&store.join(other)), None, "{other}");
        }
    }
}
