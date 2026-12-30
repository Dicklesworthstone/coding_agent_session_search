//! Connector for Apache Maka desktop workspace sessions (GH #570).
//!
//! Parsing, discovery and token extraction live in `franken_agent_detection`.
//! A workspace database also holds Maka's operational state and capability
//! grants, so the database, its sidecars and the rest of Maka's folder are
//! never raw-mirrored.

pub use franken_agent_detection::is_maka_container;

use super::{
    Connector, DetectionResult, DiscoveredSourceFile, NormalizedConversation, ScanContext,
};
use anyhow::Result;
use franken_agent_detection::connectors::SourceScanHooks;
use std::path::{Path, PathBuf};

/// The Maka reader, with each conversation id scoped by its workspace.
///
/// A session id is only known to be unique within one workspace database, and
/// the upstream reader reports it alone. cass keys a conversation by source,
/// agent and id, so two workspaces whose sessions shared an id were stored as
/// one conversation and one workspace's messages stopped being searchable.
/// Here the id is `<session id>@<folder holding the database>`.
#[derive(Default)]
pub struct MakaConnector {
    inner: franken_agent_detection::MakaConnector,
}

impl MakaConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: franken_agent_detection::MakaConnector::new(),
        }
    }
}

/// `conversation` with its id scoped by the folder holding its database; an
/// id stays as it is when that folder has no name.
fn workspace_scoped(mut conversation: NormalizedConversation) -> NormalizedConversation {
    let workspace = conversation
        .source_path
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_owned);
    if let Some(workspace) = workspace
        && let Some(id) = conversation.external_id.take()
    {
        conversation.external_id = Some(format!("{id}@{workspace}"));
    }
    conversation
}

impl Connector for MakaConnector {
    fn detect(&self) -> DetectionResult {
        self.inner.detect()
    }

    fn supports_streaming_scan(&self) -> bool {
        self.inner.supports_streaming_scan()
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        self.inner.discover_source_files(ctx)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        Ok(self
            .inner
            .scan(ctx)?
            .into_iter()
            .map(workspace_scoped)
            .collect())
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.inner.scan_with_callback(ctx, &mut |conversation| {
            on_conversation(workspace_scoped(conversation))
        })
    }

    fn supports_source_boundaries(&self) -> bool {
        self.inner.supports_source_boundaries()
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.inner
            .scan_with_source_boundaries(ctx, hooks, &mut |conversation| {
                on_conversation(workspace_scoped(conversation))
            })
    }
}

const DATABASE: &str = "runtime.sqlite";

/// Maka's own folder, `Maka` in the platform's configuration folder. The
/// reader also accepts the lower-case spelling.
fn native_stores() -> Vec<PathBuf> {
    dirs::config_dir()
        .map(|dir| vec![dir.join("Maka"), dir.join("maka")])
        .unwrap_or_default()
}

/// Whether `path` lies in Maka's own folder. Only the Maka reader may admit
/// conversations from it.
pub(crate) fn owns_path(path: &Path) -> bool {
    native_stores()
        .iter()
        .any(|store| super::path_within_store(path, store))
}

/// The workspace databases the reader selects for `root`, found without
/// opening any: the named database (also through one of its sidecars), one
/// `runtime.sqlite` per workspace of a `Maka` folder or of its `workspaces`
/// list, else `runtime.sqlite` in the root itself.
pub(crate) fn databases_for_root(root: &Path) -> Vec<PathBuf> {
    let named = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "runtime.sqlite"
                    | "runtime.sqlite-wal"
                    | "runtime.sqlite-shm"
                    | "runtime.sqlite-journal"
            )
        });
    if named {
        return vec![root.with_file_name(DATABASE)];
    }
    let list = if root.ends_with("Maka/workspaces") || root.ends_with("maka/workspaces") {
        root.to_path_buf()
    } else if root.ends_with("Maka") || root.ends_with("maka") {
        root.join("workspaces")
    } else {
        return vec![root.join(DATABASE)];
    };
    let Ok(entries) = std::fs::read_dir(&list) else {
        return Vec::new();
    };
    let mut databases: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path().join(DATABASE))
        .collect();
    databases.sort();
    databases
}

#[cfg(test)]
mod tests {
    use super::{databases_for_root, workspace_scoped};
    use crate::connectors::{NormalizedConversation, path_within_store};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn a_session_id_is_scoped_by_the_folder_holding_its_database() {
        let conversation = |path: &str, id: Option<&str>| NormalizedConversation {
            agent_slug: "maka".into(),
            external_id: id.map(str::to_owned),
            title: None,
            workspace: None,
            source_path: PathBuf::from(path),
            started_at: None,
            ended_at: None,
            metadata: serde_json::Value::Null,
            messages: Vec::new(),
        };
        let id =
            |path: &str, id: Option<&str>| workspace_scoped(conversation(path, id)).external_id;
        let red = "/home/u/.config/Maka/workspaces/red/runtime.sqlite";
        let blue = "/home/u/.config/Maka/workspaces/blue/runtime.sqlite";
        assert_eq!(id(red, Some("s")).as_deref(), Some("s@red"));
        assert_eq!(id(blue, Some("s")).as_deref(), Some("s@blue"));
        assert_ne!(id(red, Some("s")), id(blue, Some("s")));
        // A database named directly takes the folder it is in.
        assert_eq!(
            id("/backups/maka-copy/runtime.sqlite", Some("s")).as_deref(),
            Some("s@maka-copy")
        );
        // Nothing to scope by, or nothing to scope.
        assert_eq!(id("runtime.sqlite", Some("s")).as_deref(), Some("s"));
        assert_eq!(id(red, None), None);
    }

    #[test]
    fn the_watched_databases_are_the_ones_the_reader_selects() {
        let temp = tempfile::TempDir::new().unwrap();
        let app = temp.path().join("Maka");
        let list = app.join("workspaces");
        for workspace in ["b", "a"] {
            fs::create_dir_all(list.join(workspace)).unwrap();
        }
        // A file is not a workspace, and the reader does not follow links.
        fs::write(list.join("notes.txt"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(list.join("a"), list.join("linked")).unwrap();
        let expected = vec![
            list.join("a").join("runtime.sqlite"),
            list.join("b").join("runtime.sqlite"),
        ];
        assert_eq!(databases_for_root(&app), expected);
        assert_eq!(databases_for_root(&list), expected);

        let database = list.join("a").join("runtime.sqlite");
        for named in ["runtime.sqlite", "runtime.sqlite-wal", "runtime.sqlite-shm"] {
            assert_eq!(
                databases_for_root(&list.join("a").join(named)),
                vec![database.clone()]
            );
        }
        // Any other root names its own database, which may not exist.
        assert_eq!(databases_for_root(&list.join("a")), vec![database.clone()]);
        // A similarly named folder is not a workspace list.
        let other = temp.path().join("Maka-old").join("workspaces");
        assert_eq!(
            databases_for_root(&other),
            vec![other.join("runtime.sqlite")]
        );
        assert!(databases_for_root(&temp.path().join("missing").join("Maka")).is_empty());
    }

    #[test]
    fn a_store_folder_covers_its_contents_as_spelled_and_resolved() {
        let temp = tempfile::TempDir::new().unwrap();
        let store = temp.path().join("Maka");
        fs::create_dir_all(store.join("workspaces").join("w")).unwrap();
        let database = store.join("workspaces").join("w").join("runtime.sqlite");
        fs::write(&database, b"").unwrap();
        assert!(path_within_store(&database, &store));
        assert!(path_within_store(&store, &store));
        assert!(!path_within_store(&temp.path().join("Maka-old"), &store));
        assert!(!path_within_store(temp.path(), &store));
        #[cfg(unix)]
        {
            // A link from elsewhere into the store is the store's.
            let link = temp.path().join("shortcut");
            std::os::unix::fs::symlink(store.join("workspaces"), &link).unwrap();
            assert!(path_within_store(
                &link.join("w").join("runtime.sqlite"),
                &store
            ));
            assert!(!path_within_store(
                &link.join("w").join("runtime.sqlite"),
                &temp.path().join("other")
            ));
        }
    }
}
