//! Connector for MiniMax Code v2 sessions (GH #591).
//!
//! Implementation lives in `franken_agent_detection::connectors::mcode`.

pub use franken_agent_detection::McodeConnector;

use std::path::{Path, PathBuf};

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

#[cfg(test)]
mod tests {
    use super::owns_path;
    use std::path::Path;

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
}
