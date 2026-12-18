//! GH #621: `CASS_PI_MAX_SOURCE_BYTES` through the Pi connector, a re-executed
//! test child per invalid value, and the real `cass` binary. A Pi session over
//! the 100 MiB default used to fail every index run (exit 9) with no setting
//! that could admit it.
use anyhow::Result;
use coding_agent_search::connectors::{
    Connector, DiscoveredSourceFile, ScanContext, ScanRoot, pi_agent::PiAgentConnector,
};
use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

// The module name is part of each child's `--exact` test path.
mod pi_budget {
    use super::*;

    const POLICY: &str = "CASS_PI_MAX_SOURCE_BYTES";
    const DEFAULT_LIMIT: u64 = 100 * 1024 * 1024;
    const CHILD_ROOT: &str = "CASS_TEST_PI_BUDGET_ROOT";

    fn header(id: &str) -> String {
        json!({"type":"session","id":id,"timestamp":"2026-12-18T10:00:00.000Z","cwd":"/work/budget"})
            .to_string()
    }

    fn message(role: &str, text: &str) -> String {
        json!({"type":"message","timestamp":"2026-12-18T10:00:01.000Z",
            "message":{"role":role,"content":[{"type":"text","text":text}]}})
        .to_string()
    }

    /// A finished session carries a closed session's mtime, outside the
    /// active-session recent-write window.
    fn close(path: &Path) -> Result<()> {
        fs::File::open(path)?.set_modified(SystemTime::now() - Duration::from_secs(7_200))?;
        Ok(())
    }

    /// A small session and a second one that, when `grow`, real valid JSONL
    /// carries past the default budget. Returns (small, big).
    fn fixture(root: &Path, grow: bool) -> Result<(PathBuf, PathBuf)> {
        let sessions = root.join(".pi/agent/sessions/--work-budget--");
        fs::create_dir_all(&sessions)?;
        let small =
            sessions.join("2026-12-18T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl");
        fs::write(
            &small,
            format!(
                "{}\n{}\n",
                header("small-session"),
                message("user", "containmentmarker")
            ),
        )?;
        let big =
            sessions.join("2026-12-18T10-00-00-000Z_22222222-2222-4222-8222-222222222222.jsonl");
        let mut file = fs::File::create(&big)?;
        writeln!(file, "{}", header("big-session"))?;
        writeln!(file, "{}", message("user", "budgetheadneedle"))?;
        if grow {
            // Unrecognized records cross the default with real valid JSONL.
            // They test admission and the whole-session read, not throughput.
            let padding = format!(
                "{}\n",
                json!({"type":"fixture_padding","padding":"x".repeat(65_536)})
            );
            while file.metadata()?.len() <= DEFAULT_LIMIT {
                file.write_all(padding.as_bytes())?;
            }
        }
        writeln!(file, "{}", message("assistant", "budgettailneedle"))?;
        drop(file);
        close(&small)?;
        close(&big)?;
        if grow {
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert!(fs::metadata(&big)?.len() > DEFAULT_LIMIT);
        }
        Ok((small, big))
    }

    fn receipt(path: &Path) -> Result<(blake3::Hash, u64, SystemTime)> {
        let mut file = fs::File::open(path)?;
        let mut hash = blake3::Hasher::new();
        let mut buffer = [0_u8; 65_536];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        let metadata = file.metadata()?;
        Ok((hash.finalize(), metadata.len(), metadata.modified()?))
    }

    fn isolated(executable: &Path, root: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .current_dir(root)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("XDG_CONFIG_HOME", root.join(".config"))
            .env("XDG_DATA_HOME", root.join(".local/share"))
            .env("APPDATA", root.join("AppData/Roaming"))
            .env("LOCALAPPDATA", root.join("AppData/Local"))
            .env("CASS_DATA_DIR", root.join("archive"))
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728");
        if let Ok(system_root) = dotenvy::var("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
        command
    }

    fn run_child(root: &Path, test: &str, limit: &str) -> Result<()> {
        let target = format!("pi_budget::{test}");
        let mut command = isolated(&std::env::current_exe()?, root);
        command
            .args(["--exact", &target, "--nocapture"])
            .env(CHILD_ROOT, root)
            .env(POLICY, limit);
        let output = assert_cmd::Command::from_std(command)
            .timeout(Duration::from_secs(120))
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert!(output.status.success(), "{limit}: {stdout}\n{stderr}");
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert!(
            stdout.contains("test result: ok. 1 passed"),
            "empty test selection: {stdout}"
        );
        Ok(())
    }

    #[test]
    fn invalid_budget_is_rejected_before_source_callbacks() -> Result<()> {
        if let Ok(root) = dotenvy::var(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let ctx = ScanContext::with_roots(
                root.join("archive"),
                vec![ScanRoot::local(root.join(".pi/agent"))],
                None,
            );
            let mut predicate = |_: &DiscoveredSourceFile| -> bool {
                panic!("invalid budget must fail before admission callbacks")
            };
            let mut complete =
                |_: &SourceCompletion| -> Result<()> { panic!("invalid budget cannot complete") };
            let mut hooks = SourceScanHooks {
                should_scan_source: Some(&mut predicate),
                on_source_complete: Some(&mut complete),
            };
            let error = PiAgentConnector::new()
                .scan_with_source_boundaries(&ctx, &mut hooks, &mut |_| {
                    panic!("invalid budget cannot emit")
                })
                .unwrap_err();
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert!(error.to_string().contains(POLICY), "{error:#}");
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert!(!root.join("archive").exists());
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        fixture(root.path(), false)?;
        for limit in ["0", "not-a-byte-count", "1073741825"] {
            run_child(
                root.path(),
                "invalid_budget_is_rejected_before_source_callbacks",
                limit,
            )?;
        }
        Ok(())
    }

    #[test]
    fn larger_budget_admits_a_session_over_the_default_into_real_lexical_search() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (small, big) = fixture(root.path(), true)?;
        let before = receipt(&big)?;
        let binary = Path::new(assert_cmd::cargo::cargo_bin!("cass"));

        // Default budget: the over-budget session is reported by path with the
        // setting that admits it, not as an unreadable source or data dir.
        let mut rejected = assert_cmd::Command::from_std(isolated(binary, root.path()));
        let output = rejected
            .args(["index", "--full", "--json", "--no-progress-events"])
            .timeout(Duration::from_secs(300))
            .output()?;
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert_eq!(output.status.code(), Some(9), "{output:?}");
        let failed: Value = serde_json::from_slice(&output.stdout)?;
        let diagnostics = failed["indexing_stats"]["connector_diagnostics"]
            .as_array()
            .expect("connector diagnostics");
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["failure_kind"] == "source-over-read-budget"
                    && diagnostic["source_path"].as_str() == big.to_str()
                    && diagnostic["safe_next_action"]
                        .as_str()
                        .is_some_and(|action| action.contains(POLICY))
            }),
            "{failed}"
        );
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic["failure_kind"] == "unreadable-source"),
            "{failed}"
        );
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert_eq!(receipt(&big)?, before);

        // Same archive, no --full: a larger budget must retry the refused
        // session rather than advance past its missing history.
        let mut admitted = assert_cmd::Command::from_std(isolated(binary, root.path()));
        let output = admitted
            .env(POLICY, "134217728")
            .args(["index", "--json", "--no-progress-events"])
            .timeout(Duration::from_secs(300))
            .output()?;
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        for (needle, path) in [
            ("containmentmarker", &small),
            ("budgetheadneedle", &big),
            ("budgettailneedle", &big),
        ] {
            let mut search = assert_cmd::Command::from_std(isolated(binary, root.path()));
            let output = search
                .args([
                    "search",
                    needle,
                    "--mode",
                    "lexical",
                    "--json",
                    "--robot-meta",
                    "--no-maintenance",
                    "--limit",
                    "10",
                    "--timeout",
                    "5000",
                ])
                .timeout(Duration::from_secs(30))
                .output()?;
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert!(output.status.success(), "{output:?}");
            let value: Value = serde_json::from_slice(&output.stdout)?;
            let hits = value["hits"].as_array().expect("search hits");
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert!(
                hits.iter().any(|hit| hit["agent"] == "pi_agent"
                    && hit["source_path"].as_str() == path.to_str()),
                "missing {needle}: {value}"
            );
            // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
            assert_eq!(value["_meta"]["search_mode"], "lexical", "{value}");
        }
        // ubs:ignore[rust.panic.assert-macros] -- Intentional test assertion.
        assert_eq!(
            receipt(&big)?,
            before,
            "index/search must preserve the provider source"
        );
        Ok(())
    }
}
