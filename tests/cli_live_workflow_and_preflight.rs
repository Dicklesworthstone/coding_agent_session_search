//! Real-binary CLI E2E acceptance tests for live bounded workflow analytics,
//! macro preflight readiness, and resource planning (#609).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use fs2::FileExt;
use serde_json::{Value, json};
use tempfile::TempDir;

const NOW_MS: i64 = 1_780_000_000_000;
const DAY_MS: i64 = 86_400_000;

fn run_cass_json(args: &[&str], env_extra: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(cargo_bin("cass"));
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1");
    for (k, v) in env_extra {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("spawn cass binary");
    assert!(
        output.status.success(),
        "cass {:?} failed ({:?})\nstdout: {}\nstderr: {}",
        args,
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).expect("parse cass JSON output")
}

fn create_sqlite_archive(db_path: &Path, message_rows: usize) {
    let conn = rusqlite::Connection::open(db_path).expect("create test sqlite db");
    conn.execute_batch(
        "CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT);
         PRAGMA journal_mode = DELETE;",
    )
    .expect("init schema");
    for i in 0..message_rows {
        conn.execute(
            "INSERT INTO messages (id, content) VALUES (?1, ?2)",
            rusqlite::params![i as i64 + 1, format!("msg-{i}")],
        )
        .expect("insert message");
    }
}

fn create_full_ready_archive(dir: &Path, messages: usize) -> (PathBuf, PathBuf, PathBuf) {
    let data_dir = dir.join("data");
    let workspace = dir.join("workspace");
    let config_dir = data_dir.join("config");
    let index_dir = data_dir.join("index");
    let models_dir = data_dir.join("models").join("minilm");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&index_dir).unwrap();
    fs::create_dir_all(&models_dir).unwrap();

    create_sqlite_archive(&data_dir.join("agent_search.db"), messages);
    fs::write(index_dir.join("meta.json"), r#"{"segments": []}"#).unwrap();
    fs::write(
        models_dir.join("model.onnx"),
        b"synthetic-onnx-weights-bytes",
    )
    .unwrap();
    fs::write(config_dir.join("sources.toml"), b"# empty sources\n").unwrap();
    (data_dir, workspace, config_dir)
}

fn macro_readiness<'a>(payload: &'a Value, id: &str) -> &'a str {
    payload["macros"]
        .as_array()
        .expect("macros array")
        .iter()
        .find(|m| m["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("macro {id} not found"))["readiness"]
        .as_str()
        .expect("readiness string")
}

fn plan_status<'a>(payload: &'a Value, action: &str) -> &'a str {
    payload["plans"]
        .as_array()
        .expect("plans array")
        .iter()
        .find(|p| p["action"].as_str() == Some(action))
        .unwrap_or_else(|| panic!("plan {action} not found"))["action_status"]
        .as_str()
        .expect("action_status string")
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, (u64, String)> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, (u64, String)>) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel, (0, "dir".to_string()));
                walk(base, &path, out);
            } else if meta.is_file() {
                let bytes = fs::read(&path).unwrap();
                let hash = blake3::hash(&bytes).to_hex().to_string();
                out.insert(rel, (meta.len(), hash));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn acceptance_1_isolated_archive_reconciles_counts_filters_window_and_undated_rule() {
    let tmp = TempDir::new().unwrap();
    let (data_dir, workspace, _) = create_full_ready_archive(tmp.path(), 12);

    // Seed dated successes, failures, retries, outstanding evidence, one
    // boundary record (exact window edge), one expired record, and one undated record.
    let records = [
        // In-window dated success (cc, repo-a)
        json!({
            "ts_ms": NOW_MS - 2 * DAY_MS,
            "agent": "cc",
            "source": "local",
            "workspace": "repo-a",
            "skill": "ubs",
            "command": "cargo test",
            "proof_gate": "unit",
            "file_area": "/home/alice/repo-a/src/lib.rs",
            "outcome": "success",
            "duration_ms": 1000
        }),
        // Exact window boundary (NOW_MS - 7 * DAY_MS) -> MUST be included in 7-day window!
        json!({
            "ts_ms": NOW_MS - 7 * DAY_MS,
            "agent": "cc",
            "source": "local",
            "workspace": "repo-a",
            "skill": "ubs",
            "command": "cargo clippy",
            "proof_gate": "clippy",
            "file_area": "/home/alice/repo-a/src/main.rs",
            "outcome": "failure",
            "duration_ms": 2000
        }),
        // In-window retry (cod, repo-a)
        json!({
            "ts_ms": NOW_MS - DAY_MS,
            "agent": "cod",
            "source": "local",
            "workspace": "repo-a",
            "skill": "verify",
            "command": "cargo test",
            "proof_gate": "e2e",
            "file_area": "/home/alice/repo-a/tests/e2e.rs",
            "outcome": "retry",
            "duration_ms": 3000
        }),
        // In-window outstanding evidence (cod, repo-b)
        json!({
            "ts_ms": NOW_MS - 3 * DAY_MS,
            "agent": "cod",
            "source": "remote",
            "workspace": "repo-b",
            "skill": "verify",
            "command": "cargo check",
            "proof_gate": "audit",
            "file_area": "/home/alice/repo-b/src/mod.rs",
            "outcome": "outstanding_evidence",
            "duration_ms": 4000
        }),
        // Just outside 7-day window (NOW_MS - 7 * DAY_MS - 1) -> MUST be excluded!
        json!({
            "ts_ms": NOW_MS - 7 * DAY_MS - 1,
            "agent": "cc",
            "source": "local",
            "workspace": "repo-a",
            "skill": "ubs",
            "command": "cargo test",
            "proof_gate": "old",
            "file_area": "/home/alice/repo-a/src/old.rs",
            "outcome": "success",
            "duration_ms": 500
        }),
        // Undated record (no ts_ms) -> included by default, excluded with --exclude-undated!
        json!({
            "agent": "cc",
            "source": "local",
            "workspace": "repo-a",
            "skill": "ubs",
            "command": "cargo test",
            "proof_gate": "undated",
            "file_area": "/home/alice/repo-a/src/undated.rs",
            "outcome": "clean_close",
            "duration_ms": 1500
        }),
    ];
    let events_file = data_dir.join("workflow_events.jsonl");
    let body = records
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&events_file, format!("{body}\n")).unwrap();

    let data_str = data_dir.to_string_lossy().into_owned();
    let ws_str = workspace.to_string_lossy().into_owned();
    let now_str = NOW_MS.to_string();

    // 1. Default undated-record rule (included) over 7-day window.
    let out = run_cass_json(
        &[
            "swarm",
            "workflow-analytics",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--window-days",
            "7",
            "--now-ms",
            &now_str,
        ],
        &[],
    );
    assert_eq!(out["window"]["now_ms"], json!(NOW_MS));
    assert_eq!(out["window"]["window_days"], json!(7));
    assert_eq!(out["window"]["undated_record_rule"], json!("included"));
    assert_eq!(out["summary"]["total_records"], json!(6));
    assert_eq!(out["summary"]["dated_records_out_of_window"], json!(1));
    assert_eq!(out["summary"]["undated_records_total"], json!(1));
    assert_eq!(out["summary"]["undated_records_in_scope"], json!(1));
    assert_eq!(out["summary"]["records_in_scope"], json!(5));
    assert_eq!(out["overall_outcomes"]["counts"]["clean_close"], json!(2));
    assert_eq!(out["overall_outcomes"]["counts"]["failed_gate"], json!(1));
    assert_eq!(out["overall_outcomes"]["counts"]["reopen"], json!(1));
    assert_eq!(out["overall_outcomes"]["counts"]["proof_debt"], json!(1));
    assert_eq!(
        out["observations"]["sources"]["workflow_records"]["status"],
        json!("observed")
    );
    // Raw path must never leak.
    let serialized = serde_json::to_string(&out).unwrap();
    assert!(
        !serialized.contains("/home/alice"),
        "raw path leaked: {serialized}"
    );

    // 2. Explicit --exclude-undated rule drops ONLY the undated record.
    let no_undated = run_cass_json(
        &[
            "swarm",
            "workflow-analytics",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--window-days",
            "7",
            "--now-ms",
            &now_str,
            "--exclude-undated",
        ],
        &[],
    );
    assert_eq!(
        no_undated["window"]["undated_record_rule"],
        json!("excluded")
    );
    assert_eq!(no_undated["summary"]["undated_records_in_scope"], json!(0));
    assert_eq!(no_undated["summary"]["records_in_scope"], json!(4));
    assert_eq!(
        no_undated["overall_outcomes"]["counts"]["clean_close"],
        json!(1)
    );
    assert_eq!(
        no_undated["overall_outcomes"]["counts"]["failed_gate"],
        json!(1)
    );
    assert_eq!(no_undated["overall_outcomes"]["counts"]["reopen"], json!(1));
    assert_eq!(
        no_undated["overall_outcomes"]["counts"]["proof_debt"],
        json!(1)
    );

    // 3. Attribute filters reconcile accurately (--agent cod --workspace-filter repo-b).
    let filtered = run_cass_json(
        &[
            "swarm",
            "workflow-analytics",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--window-days",
            "7",
            "--now-ms",
            &now_str,
            "--agent",
            "cod",
            "--workspace-filter",
            "repo-b",
        ],
        &[],
    );
    assert_eq!(filtered["summary"]["records_in_scope"], json!(1));
    assert_eq!(
        filtered["overall_outcomes"]["counts"]["proof_debt"],
        json!(1)
    );
    assert_eq!(
        filtered["overall_outcomes"]["counts"]["clean_close"],
        json!(0)
    );
    assert_eq!(filtered["overall_outcomes"]["counts"]["reopen"], json!(0));
    assert_eq!(
        filtered["overall_outcomes"]["counts"]["failed_gate"],
        json!(0)
    );
}

#[test]
fn acceptance_2_single_prerequisite_flips_and_missing_or_timed_out_never_satisfied() {
    let tmp = TempDir::new().unwrap();
    let (data_dir, workspace, config_dir) = create_full_ready_archive(tmp.path(), 42);
    let data_str = data_dir.to_string_lossy().into_owned();
    let ws_str = workspace.to_string_lossy().into_owned();
    let cfg_str = config_dir.to_string_lossy().into_owned();

    // Baseline: all archive prerequisites satisfied (DB, lexical index, model, no active rebuild, writable config).
    let base_macros = run_cass_json(
        &[
            "swarm",
            "macros",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--config-dir",
            &cfg_str,
        ],
        &[],
    );
    assert_eq!(
        macro_readiness(&base_macros, "investigate-no-hit-search"),
        "ready"
    );
    assert_eq!(
        macro_readiness(&base_macros, "create-support-capsule"),
        "ready"
    );
    assert_eq!(macro_readiness(&base_macros, "onboard-source"), "ready");
    // Unobservable facts retain `unknown`, never satisfied.
    assert_eq!(macro_readiness(&base_macros, "prepare-release"), "unknown");

    let base_plan = run_cass_json(
        &[
            "swarm",
            "resource-plan",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
        ],
        &[],
    );
    assert_eq!(base_plan["inputs"]["cass"]["message_count"], json!(42));
    assert_eq!(
        base_plan["inputs"]["cass"]["semantic_model_installed"],
        json!(true)
    );
    assert_eq!(base_plan["inputs"]["cass"]["active_rebuild"], json!(false));
    assert!(base_plan["inputs"]["cass"]["db_size_mb"].as_u64().is_some());
    assert_eq!(plan_status(&base_plan, "semantic-backfill"), "estimated");
    assert_eq!(plan_status(&base_plan, "full-index"), "estimated");

    // Flip 1: Active rebuild (hold a real exclusive flock on index-run.lock).
    {
        let lock_path = data_dir.join("index-run.lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&lock_path)
            .unwrap();
        lock_file.lock_exclusive().unwrap();
        fs::write(
            &lock_path,
            format!("pid={}\nmode=full\n", std::process::id()),
        )
        .unwrap();

        let rebuild_macros = run_cass_json(
            &[
                "swarm",
                "macros",
                "--json",
                "--data-dir",
                &data_str,
                "--workspace",
                &ws_str,
                "--config-dir",
                &cfg_str,
            ],
            &[],
        );
        // Only dependent search readiness flips to blocked; DB-only & config-only stay ready!
        assert_eq!(
            macro_readiness(&rebuild_macros, "investigate-no-hit-search"),
            "blocked"
        );
        assert_eq!(
            macro_readiness(&rebuild_macros, "create-support-capsule"),
            "ready"
        );
        assert_eq!(macro_readiness(&rebuild_macros, "onboard-source"), "ready");

        let rebuild_plan = run_cass_json(
            &[
                "swarm",
                "resource-plan",
                "--json",
                "--data-dir",
                &data_str,
                "--workspace",
                &ws_str,
            ],
            &[],
        );
        assert_eq!(
            rebuild_plan["inputs"]["cass"]["active_rebuild"],
            json!(true)
        );
        assert_eq!(plan_status(&rebuild_plan, "full-index"), "blocked");
        assert_eq!(plan_status(&rebuild_plan, "semantic-backfill"), "blocked");
        // Active rebuild blocks all heavy resource-plan actions with `active-rebuild-in-progress`
        // (matching the guided_ops golden contract), while `swarm macros` kept non-search macros ready.
        assert_eq!(plan_status(&rebuild_plan, "support-capsule"), "blocked");
        assert!(
            rebuild_plan["plans"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["action"] == "support-capsule")
                .unwrap()["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == "active-rebuild-in-progress")
        );

        lock_file.unlock().unwrap();
    }
    // Truncate lock file back to clean empty (inactive) state without removing it.
    fs::write(data_dir.join("index-run.lock"), b"").unwrap();

    // Flip 2: Absent semantic model (move model.onnx aside via rename into sibling backup).
    let model_path = data_dir.join("models").join("minilm").join("model.onnx");
    let model_backup = tmp.path().join("model.onnx.bak");
    fs::rename(&model_path, &model_backup).unwrap();

    let no_model_macros = run_cass_json(
        &[
            "swarm",
            "macros",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--config-dir",
            &cfg_str,
        ],
        &[],
    );
    assert_eq!(
        macro_readiness(&no_model_macros, "investigate-no-hit-search"),
        "blocked"
    );
    assert_eq!(
        macro_readiness(&no_model_macros, "create-support-capsule"),
        "ready"
    );
    assert_eq!(macro_readiness(&no_model_macros, "onboard-source"), "ready");

    let no_model_plan = run_cass_json(
        &[
            "swarm",
            "resource-plan",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
        ],
        &[],
    );
    assert_eq!(
        no_model_plan["inputs"]["cass"]["semantic_model_installed"],
        json!(false)
    );
    assert_eq!(plan_status(&no_model_plan, "semantic-backfill"), "blocked");
    // Full lexical index and support-capsule are independent of semantic model and stay estimated!
    assert_eq!(plan_status(&no_model_plan, "full-index"), "estimated");
    assert_eq!(plan_status(&no_model_plan, "support-capsule"), "estimated");
    assert_eq!(
        no_model_plan["concurrency_caps"]["max_semantic_batches"],
        json!(0)
    );
    fs::rename(&model_backup, &model_path).unwrap();

    // Flip 3: Timed-out sources (--probe-budget-ms 0) MUST NEVER count as satisfied!
    let timed_out_macros = run_cass_json(
        &[
            "swarm",
            "macros",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--config-dir",
            &cfg_str,
            "--probe-budget-ms",
            "0",
        ],
        &[],
    );
    assert_eq!(timed_out_macros["summary"]["ready_count"], json!(0));
    assert_eq!(
        macro_readiness(&timed_out_macros, "investigate-no-hit-search"),
        "unknown"
    );
    assert_eq!(
        macro_readiness(&timed_out_macros, "create-support-capsule"),
        "unknown"
    );
    assert_eq!(
        macro_readiness(&timed_out_macros, "onboard-source"),
        "unknown"
    );
    assert_eq!(
        timed_out_macros["observations"]["sources"]["archive_db"]["status"],
        json!("timed_out")
    );

    let timed_out_plan = run_cass_json(
        &[
            "swarm",
            "resource-plan",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--probe-budget-ms",
            "0",
        ],
        &[],
    );
    assert_eq!(
        timed_out_plan["inputs"]["cass"]["message_count"],
        Value::Null
    );
    assert_eq!(timed_out_plan["inputs"]["cass"]["db_size_mb"], Value::Null);
    assert_eq!(
        timed_out_plan["inputs"]["cass"]["active_rebuild"],
        Value::Null
    );
    assert_eq!(
        timed_out_plan["inputs"]["cass"]["semantic_model_installed"],
        Value::Null
    );
    assert_eq!(
        timed_out_plan["inputs"]["build_pressure"]["level"],
        json!("unknown")
    );
}

#[test]
fn acceptance_3_measured_empty_vs_denied_and_stale_bounded_redacted_zero_writes_or_execs() {
    let tmp = TempDir::new().unwrap();
    let (data_dir, workspace, config_dir) = create_full_ready_archive(tmp.path(), 0);
    // Fresh empty workflow event log -> measured empty archive.
    fs::write(data_dir.join("workflow_events.jsonl"), b"").unwrap();

    // Build a spy PATH directory to prove ZERO subprocesses (df, git, sh, ps) execute.
    let spy_bin = tmp.path().join("spy-bin");
    let spy_marker = tmp.path().join("subprocess-executed.marker");
    fs::create_dir_all(&spy_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for tool in ["df", "git", "ps", "sqlite3"] {
            let script = format!(
                "#!/bin/sh\necho {tool} >> {}\nexit 99\n",
                spy_marker.display()
            );
            let p = spy_bin.join(tool);
            fs::write(&p, script).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let spy_path = format!(
        "{}:{}",
        spy_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let data_str = data_dir.to_string_lossy().into_owned();
    let ws_str = workspace.to_string_lossy().into_owned();
    let cfg_str = config_dir.to_string_lossy().into_owned();

    // Snapshot full archive tree BEFORE running all 3 live previews.
    let before = snapshot_tree(&data_dir);

    // 1. Measured empty archive: fresh DB with 0 messages + fresh empty events log.
    let empty_plan = run_cass_json(
        &[
            "swarm",
            "resource-plan",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
        ],
        &[("PATH", &spy_path)],
    );
    assert_eq!(
        empty_plan["observations"]["archive_state"],
        json!("measured_empty")
    );
    assert_eq!(
        empty_plan["observations"]["sources"]["archive_db"]["status"],
        json!("measured_empty")
    );
    assert_eq!(empty_plan["inputs"]["cass"]["message_count"], json!(0));
    assert_eq!(
        empty_plan["observations"]["subprocesses_executed"],
        json!(0)
    );

    let empty_analytics = run_cass_json(
        &[
            "swarm",
            "workflow-analytics",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
        ],
        &[("PATH", &spy_path)],
    );
    assert_eq!(
        empty_analytics["observations"]["workflow_records_state"],
        json!("measured_empty")
    );
    assert_eq!(empty_analytics["summary"]["records_in_scope"], json!(0));

    let empty_macros = run_cass_json(
        &[
            "swarm",
            "macros",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--config-dir",
            &cfg_str,
        ],
        &[("PATH", &spy_path)],
    );
    assert_eq!(
        macro_readiness(&empty_macros, "create-support-capsule"),
        "ready"
    );

    // Verify ZERO writes & ZERO command executions!
    let after = snapshot_tree(&data_dir);
    assert_eq!(
        before, after,
        "live previews must not mutate or create any files"
    );
    assert!(
        !spy_marker.exists(),
        "live previews must never execute external commands"
    );

    // 2. Stale source: advance --now-ms far past --freshness-ttl-ms without touching DB.
    let future_now = (chrono::Utc::now().timestamp_millis() + 10 * DAY_MS).to_string();
    let stale_macros = run_cass_json(
        &[
            "swarm",
            "macros",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--config-dir",
            &cfg_str,
            "--now-ms",
            &future_now,
            "--freshness-ttl-ms",
            "1000",
        ],
        &[("PATH", &spy_path)],
    );
    assert_eq!(
        stale_macros["observations"]["sources"]["archive_db"]["status"],
        json!("stale")
    );
    assert_eq!(
        stale_macros["observations"]["sources"]["archive_db"]["freshness"],
        json!("stale")
    );
    assert_eq!(
        macro_readiness(&stale_macros, "create-support-capsule"),
        "unknown"
    );

    // 3. Bounded reads + redaction on oversized secret-bearing workflow log.
    let secret = ["sk-ant-", "api03-", "TOPSECRETSENTINEL99999"].concat();
    let mut big_lines = String::new();
    for i in 0..80 {
        let rec = json!({
            "ts_ms": NOW_MS - 1000,
            "agent": "cc",
            "source": "local",
            "workspace": "repo-x",
            "skill": format!("skill-{i}"),
            "command": format!("run with {secret}"),
            "proof_gate": "gate",
            "file_area": format!("/home/alice/private/file-{i}.rs"),
            "outcome": "success"
        });
        big_lines.push_str(&serde_json::to_string(&rec).unwrap());
        big_lines.push('\n');
    }
    fs::write(data_dir.join("workflow_events.jsonl"), &big_lines).unwrap();
    let now_str = NOW_MS.to_string();
    let bounded = run_cass_json(
        &[
            "swarm",
            "workflow-analytics",
            "--json",
            "--data-dir",
            &data_str,
            "--workspace",
            &ws_str,
            "--now-ms",
            &now_str,
            "--max-read-bytes",
            "2048",
            "--max-records",
            "5",
        ],
        &[("PATH", &spy_path)],
    );
    assert_eq!(bounded["observations"]["truncated"], json!(true));
    assert!(
        bounded["observations"]["sources"]["workflow_records"]["bytes_read"]
            .as_u64()
            .unwrap()
            <= 2048
    );
    assert!(bounded["summary"]["total_records"].as_u64().unwrap() <= 5);
    let bounded_text = serde_json::to_string(&bounded).unwrap();
    assert!(
        !bounded_text.contains(&secret),
        "secret leaked in analytics"
    );
    assert!(
        !bounded_text.contains("/home/alice"),
        "raw path leaked in analytics"
    );

    // 4. Denied source (chmod 000 on Unix, skipped only when running as root).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_root = unsafe { libc::geteuid() == 0 };
        if !is_root {
            let db_path = data_dir.join("agent_search.db");
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).unwrap();
            let denied = run_cass_json(
                &[
                    "swarm",
                    "resource-plan",
                    "--json",
                    "--data-dir",
                    &data_str,
                    "--workspace",
                    &ws_str,
                ],
                &[("PATH", &spy_path)],
            );
            // Restore permissions immediately so tempdir cleanup succeeds.
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();

            assert_eq!(denied["observations"]["archive_state"], json!("denied"));
            assert_eq!(
                denied["observations"]["sources"]["archive_db"]["status"],
                json!("denied")
            );
            assert_eq!(denied["inputs"]["cass"]["message_count"], Value::Null);
            assert_eq!(denied["inputs"]["cass"]["db_size_mb"], Value::Null);
        }
    }
    assert!(!spy_marker.exists(), "no spy binary may ever execute");
}
