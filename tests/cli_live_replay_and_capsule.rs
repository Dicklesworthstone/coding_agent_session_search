//! Real-binary E2E CLI tests for opt-in read-only incident/event capture and
//! isolated offline replay on `cass swarm replay-fixture` and
//! `cass swarm repro-capsule` (#610).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};
use tempfile::TempDir;

fn isolated_home() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg_data = tmp.path().join("xdg-data");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&xdg_data).expect("create xdg_data");
    (tmp, home, xdg_data)
}

fn run_cass(home: &Path, xdg_data: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(cargo_bin("cass"));
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_DATA_HOME", xdg_data)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_CACHE_HOME", home.join("xdg-cache"))
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_SEMANTIC_EMBEDDER", "hash")
        .env("NO_COLOR", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CODEX_HOME", home.join(".codex-empty"))
        .env("CLAUDE_HOME", home.join(".claude-empty"))
        .env("GEMINI_HOME", home.join(".gemini-empty"))
        .env_remove("CLAUDE_CONFIG_DIR");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn cass")
}

fn parse_stdout_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "cass exited with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid JSON stdout ({err}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn acceptance_1_disposable_incident_failed_check_and_retry_roundtrips_in_isolated_replay() {
    let (capture_tmp, cap_home, cap_xdg) = isolated_home();
    let incident_file = capture_tmp.path().join("disposable_incident.json");
    let incident_doc = json!({
        "incident_id": "inc-check-retry-01",
        "incident_kind": "ci-failure",
        "cass_version": "0.12.0",
        "command": "cass doctor --json",
        "expected": "exit_code=0 status=pass",
        "actual": "exit_code=1 status=failed",
        "env": {
            "os": "linux",
            "arch": "x86_64",
            "ci": true
        },
        "evidence_refs": [
            "/workspace/logs/check-attempt-1.log:17",
            "/workspace/logs/check-attempt-2.log:42"
        ],
        "events": [
            {
                "seq": 1,
                "ts_ms": 1_750_000_001_000i64,
                "event_id": "ev-check-fail-1",
                "kind": "check_failed",
                "actor": "ci-runner",
                "bead": "bd-demo-1",
                "check_name": "index-integrity",
                "outcome": "failed",
                "payload": {
                    "attempt": 1,
                    "exit_code": 1,
                    "expected_status": "pass",
                    "actual_status": "failed"
                }
            },
            {
                "seq": 2,
                "ts_ms": 1_750_000_005_000i64,
                "event_id": "ev-check-retry-2",
                "parent_event_id": "ev-check-fail-1",
                "retry_of": "ev-check-fail-1",
                "kind": "check_retry",
                "actor": "ci-runner",
                "bead": "bd-demo-1",
                "check_name": "index-integrity",
                "outcome": "passed",
                "payload": {
                    "attempt": 2,
                    "exit_code": 0,
                    "retry": true,
                    "passed": true
                }
            }
        ]
    });
    fs::write(
        &incident_file,
        serde_json::to_vec_pretty(&incident_doc).expect("serialize incident"),
    )
    .expect("write incident");

    let incident_arg = incident_file.to_string_lossy().into_owned();

    // Verify default empty preview remains isolated and empty when no capture flags are given.
    let empty_replay = parse_stdout_json(&run_cass(
        &cap_home,
        &cap_xdg,
        &["swarm", "replay-fixture", "--json"],
        &[],
    ));
    assert_eq!(empty_replay["manifest"]["event_count"], json!(0));
    assert_eq!(empty_replay["_meta"]["source"], json!("live"));

    let empty_capsule = parse_stdout_json(&run_cass(
        &cap_home,
        &cap_xdg,
        &["swarm", "repro-capsule", "--json"],
        &[],
    ));
    assert_eq!(empty_capsule["capsule"]["command"], json!(""));
    assert_eq!(empty_capsule["_meta"]["source"], json!("live"));

    // Generate BOTH artifacts via CLI without using --fixture as input.
    let captured_replay = parse_stdout_json(&run_cass(
        &cap_home,
        &cap_xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--incident-path",
            &incident_arg,
            "--incident-id",
            "inc-check-retry-01",
        ],
        &[],
    ));
    assert_eq!(captured_replay["status"], json!("ok"));
    assert_eq!(captured_replay["_meta"]["source"], json!("captured"));
    assert_eq!(captured_replay["capture"]["outcome"], json!("complete"));
    assert_eq!(captured_replay["manifest"]["event_count"], json!(2));
    assert_eq!(
        captured_replay["capture"]["mismatch"]["expected"],
        json!("exit_code=0 status=pass")
    );
    assert_eq!(
        captured_replay["capture"]["mismatch"]["actual"],
        json!("exit_code=1 status=failed")
    );
    let captured_events = captured_replay["events"].as_array().expect("events array");
    assert_eq!(captured_events.len(), 2);
    assert_eq!(captured_events[0]["kind"], json!("check_failed"));
    assert_eq!(
        captured_events[0]["payload"]["event_id"],
        json!("ev-check-fail-1")
    );
    assert_eq!(captured_events[1]["kind"], json!("check_retry"));
    assert_eq!(
        captured_events[1]["payload"]["retry_of"],
        json!("ev-check-fail-1")
    );

    let captured_capsule = parse_stdout_json(&run_cass(
        &cap_home,
        &cap_xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--incident-path",
            &incident_arg,
            "--incident-id",
            "inc-check-retry-01",
        ],
        &[],
    ));
    assert_eq!(captured_capsule["status"], json!("ok"));
    assert_eq!(captured_capsule["_meta"]["source"], json!("captured"));
    assert_eq!(captured_capsule["capture"]["outcome"], json!("complete"));
    assert_eq!(
        captured_capsule["capsule"]["expected"],
        json!("exit_code=0 status=pass")
    );
    assert_eq!(
        captured_capsule["capsule"]["actual"],
        json!("exit_code=1 status=failed")
    );
    assert_eq!(
        captured_capsule["capsule"]["health_excerpt"]["causal_sequence"]
            .as_array()
            .expect("causal_sequence")
            .len(),
        2
    );

    // Replay BOTH emitted artifacts in a completely isolated environment
    // (original incident file does not exist here; drop capture_tmp first).
    drop(capture_tmp);
    let (_iso_tmp, iso_home, iso_xdg) = isolated_home();
    let replay_saved = iso_home.join("replay-fixture.fixture.json");
    let capsule_saved = iso_home.join("repro-capsule.fixture.json");
    fs::write(
        &replay_saved,
        serde_json::to_vec_pretty(&captured_replay).expect("serialize replay"),
    )
    .expect("write replay saved");
    fs::write(
        &capsule_saved,
        serde_json::to_vec_pretty(&captured_capsule).expect("serialize capsule"),
    )
    .expect("write capsule saved");

    let replayed_fixture = parse_stdout_json(&run_cass(
        &iso_home,
        &iso_xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--fixture",
            "replay-fixture.fixture.json",
        ],
        &[],
    ));
    assert_eq!(
        replayed_fixture["manifest"]["deterministic_hash"],
        captured_replay["manifest"]["deterministic_hash"]
    );
    assert_eq!(replayed_fixture["events"], captured_replay["events"]);
    assert_eq!(
        replayed_fixture["capture"]["mismatch"],
        captured_replay["capture"]["mismatch"]
    );
    assert_eq!(replayed_fixture["capture"]["outcome"], json!("complete"));

    let replayed_capsule = parse_stdout_json(&run_cass(
        &iso_home,
        &iso_xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--fixture",
            "repro-capsule.fixture.json",
        ],
        &[],
    ));
    assert_eq!(
        replayed_capsule["manifest"]["capsule_id"],
        captured_capsule["manifest"]["capsule_id"]
    );
    assert_eq!(
        replayed_capsule["capsule"]["expected"],
        captured_capsule["capsule"]["expected"]
    );
    assert_eq!(
        replayed_capsule["capsule"]["actual"],
        captured_capsule["capsule"]["actual"]
    );
    assert_eq!(
        replayed_capsule["capsule"]["health_excerpt"]["causal_sequence"],
        captured_capsule["capsule"]["health_excerpt"]["causal_sequence"]
    );
}

#[test]
fn acceptance_2_duplicates_missing_predecessor_partial_evidence_and_empty_window() {
    let (tmp, home, xdg) = isolated_home();

    // 2A: Duplicate + out-of-order events vs clean events -> identical canonical digests.
    let clean_path = tmp.path().join("clean.jsonl");
    let dup_path = tmp.path().join("dup.jsonl");
    let ev1 = json!({
        "incident_id": "inc-dedup",
        "seq": 1,
        "ts_ms": 1_750_001_000_000i64,
        "event_id": "ev-1",
        "kind": "check_failed",
        "outcome": "failed",
        "expected": "status=pass",
        "actual": "status=failed"
    });
    let ev2 = json!({
        "incident_id": "inc-dedup",
        "seq": 2,
        "ts_ms": 1_750_001_002_000i64,
        "event_id": "ev-2",
        "parent_event_id": "ev-1",
        "retry_of": "ev-1",
        "kind": "check_retry",
        "outcome": "passed"
    });
    fs::write(&clean_path, format!("{ev1}\n{ev2}\n")).expect("write clean");
    fs::write(&dup_path, format!("{ev2}\n{ev1}\n{ev1}\n{ev2}\n")).expect("write dup");

    let clean_arg = clean_path.to_string_lossy().into_owned();
    let dup_arg = dup_path.to_string_lossy().into_owned();

    let clean_replay = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--events-path",
            &clean_arg,
        ],
        &[],
    ));
    let dup_replay = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--events-path",
            &dup_arg,
        ],
        &[],
    ));
    assert_eq!(
        clean_replay["manifest"]["deterministic_hash"],
        dup_replay["manifest"]["deterministic_hash"],
        "duplicate and reordered events must yield identical deterministic_hash"
    );
    assert_eq!(dup_replay["manifest"]["event_count"], json!(2));
    assert_eq!(dup_replay["capture"]["duplicate_events_dropped"], json!(2));
    assert_eq!(dup_replay["capture"]["outcome"], json!("complete"));

    // 2B: Missing predecessor + sequence gap + partial evidence -> explicit omissions + incomplete outcome.
    let gap_path = tmp.path().join("gap_partial.json");
    let gap_doc = json!({
        "incident_id": "inc-gap",
        "incident_kind": "doctor-incident",
        "partial_evidence": true,
        "missing_evidence_refs": ["/var/log/dropped.log"],
        "expected": "status=ok",
        "actual": "status=degraded",
        "events": [
            {
                "seq": 1,
                "ts_ms": 1_750_002_000_000i64,
                "event_id": "ev-start",
                "kind": "check_failed",
                "outcome": "failed"
            },
            {
                "seq": 3,
                "ts_ms": 1_750_002_005_000i64,
                "event_id": "ev-orphan-retry",
                "parent_event_id": "ev-missing-2",
                "retry_of": "ev-missing-2",
                "kind": "check_retry",
                "outcome": "passed",
                "partial_evidence": true
            }
        ]
    });
    fs::write(
        &gap_path,
        serde_json::to_vec_pretty(&gap_doc).expect("serialize gap"),
    )
    .expect("write gap");
    let gap_arg = gap_path.to_string_lossy().into_owned();

    let gap_replay = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--incident-path",
            &gap_arg,
        ],
        &[],
    ));
    let gap_capsule = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--incident-path",
            &gap_arg,
        ],
        &[],
    ));

    for (label, out) in [("replay", &gap_replay), ("capsule", &gap_capsule)] {
        assert_eq!(out["capture"]["outcome"], json!("incomplete"), "{label}");
        assert_eq!(out["status"], json!("partial"), "{label}");
        assert_eq!(
            out["summary"]["recommended_action"],
            json!("inspect-incomplete-capture"),
            "{label}"
        );
        let missing = out["capture"]["missing_predecessors"]
            .as_array()
            .expect("missing_predecessors");
        assert!(
            missing
                .iter()
                .any(|m| m["kind"] == json!("missing_predecessor")
                    && m["missing_predecessor"] == json!("ev-missing-2")),
            "{label}: missing predecessor must be explicit: {missing:?}"
        );
        assert!(
            missing.iter().any(|m| m["kind"] == json!("sequence_gap")),
            "{label}: sequence gap must be explicit: {missing:?}"
        );
        let omissions = out["capture"]["omissions"].as_array().expect("omissions");
        assert!(
            omissions
                .iter()
                .any(|o| o["kind"] == json!("partial_evidence")),
            "{label}: partial evidence omission must be explicit: {omissions:?}"
        );
    }

    // 2C: Empty time window -> explicit `empty` outcome distinct from `incomplete`.
    let empty_replay = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--events-path",
            &clean_arg,
            "--from-ts-ms",
            "1900000000000",
            "--to-ts-ms",
            "1900000005000",
        ],
        &[],
    ));
    let empty_capsule = parse_stdout_json(&run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--events-path",
            &clean_arg,
            "--from-ts-ms",
            "1900000000000",
            "--to-ts-ms",
            "1900000005000",
        ],
        &[],
    ));
    for (label, out) in [("replay", &empty_replay), ("capsule", &empty_capsule)] {
        assert_eq!(out["capture"]["outcome"], json!("empty"), "{label}");
        assert_eq!(out["status"], json!("empty"), "{label}");
        assert_ne!(out["capture"]["outcome"], gap_replay["capture"]["outcome"]);
        assert_ne!(out["status"], gap_replay["status"]);
        assert_eq!(
            out["summary"]["recommended_action"],
            json!("empty-capture-window"),
            "{label}"
        );
    }
}

#[test]
fn acceptance_3_sentinel_private_text_absent_and_replay_never_runs_command_or_reads_archive() {
    let (tmp, home, xdg) = isolated_home();

    // Seed a sentinel live archive DB to verify neither capture nor replay mutates it.
    let archive_dir = xdg.join("coding-agent-search");
    fs::create_dir_all(&archive_dir).expect("create archive dir");
    let archive_db = archive_dir.join("agent_search.db");
    let archive_sentinel_bytes = b"LIVE_ARCHIVE_SENTINEL_DO_NOT_READ_OR_MUTATE_8842";
    fs::write(&archive_db, archive_sentinel_bytes).expect("write fake live db");

    // Put sentinel text into directory name, incident_id, event details, env, and paths.
    let sentinel_detail = "SENTINEL_PRIVATE_EVENT_DETAIL_ALPHA_9941";
    let sentinel_env = "SENTINEL_PRIVATE_ENV_SECRET_BETA_7732";
    let sentinel_ambient = "SENTINEL_AMBIENT_ENV_GAMMA_6623";
    let sentinel_path = "SENTINEL_PRIVATE_PATH_DELTA_5514";
    let sentinel_session = "SENTINEL_PRIVATE_SESSION_EPSILON_4405";
    let sentinel_incident_id = "inc-SENTINEL_PRIVATE_ID_ZETA_3396";

    let trap_marker = tmp.path().join("recorded_command_must_never_run.marker");
    let secret_dir = tmp.path().join(sentinel_path);
    fs::create_dir_all(&secret_dir).expect("create sentinel dir");
    let incident_file = secret_dir.join("private_incident.json");

    let doc = json!({
        "incident_id": sentinel_incident_id,
        "incident_kind": "search-miss",
        "command": format!(
            "sh -c touch {}/{} --secret-dir /Users/alice/{}",
            tmp.path().display(),
            trap_marker.file_name().unwrap().to_string_lossy(),
            sentinel_path
        ),
        "expected": "status=ok exit_code=0",
        "actual": "status=failed exit_code=2",
        "private_session_text": format!("private transcript {sentinel_session}"),
        "env": {
            "os": "linux",
            "arch": "x86_64",
            "PRIVATE_TOKEN": sentinel_env,
            "CUSTOM_HOME": format!("/home/alice/{sentinel_path}")
        },
        "evidence_refs": [
            format!("/home/alice/{sentinel_path}/session.jsonl:19")
        ],
        "events": [
            {
                "seq": 1,
                "ts_ms": 1_750_003_000_000i64,
                "event_id": "ev-priv-1",
                "kind": "check_failed",
                "actor": format!("/home/alice/{sentinel_path}/agent"),
                "payload": {
                    "details": format!("do not leak {sentinel_detail}"),
                    "message": format!("user prompt {sentinel_session}"),
                    "stdout": format!("env dump {sentinel_env}"),
                    "path": format!("/home/alice/{sentinel_path}/file.rs"),
                    "outcome": "failed",
                    "exit_code": 2
                }
            }
        ]
    });
    fs::write(
        &incident_file,
        serde_json::to_vec_pretty(&doc).expect("serialize private doc"),
    )
    .expect("write private doc");

    let incident_arg = incident_file.to_string_lossy().into_owned();
    let ambient = [("CASS_SENTINEL_AMBIENT", sentinel_ambient)];

    let replay_out = run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--incident-path",
            &incident_arg,
            "--incident-id",
            sentinel_incident_id,
        ],
        &ambient,
    );
    let replay_json = parse_stdout_json(&replay_out);

    let capsule_out = run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--incident-path",
            &incident_arg,
            "--incident-id",
            sentinel_incident_id,
        ],
        &ambient,
    );
    let capsule_json = parse_stdout_json(&capsule_out);

    // Also verify error diagnostics never echo sentinel paths when a nonexistent path is passed.
    let missing_path = secret_dir.join("nonexistent_file.json");
    let missing_arg = missing_path.to_string_lossy().into_owned();
    let err_out = run_cass(
        &home,
        &xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--incident-path",
            &missing_arg,
        ],
        &ambient,
    );
    assert!(!err_out.status.success(), "missing path must fail closed");

    // Replay both artifacts in an isolated dir and verify command is never run & no sentinels leak.
    let (_iso_tmp, iso_home, iso_xdg) = isolated_home();
    let iso_replay_path = iso_home.join("replay-fixture.fixture.json");
    let iso_capsule_path = iso_home.join("repro-capsule.fixture.json");
    fs::write(
        &iso_replay_path,
        serde_json::to_vec_pretty(&replay_json).expect("serialize replay"),
    )
    .expect("write iso replay");
    fs::write(
        &iso_capsule_path,
        serde_json::to_vec_pretty(&capsule_json).expect("serialize capsule"),
    )
    .expect("write iso capsule");

    let iso_replay_out = run_cass(
        &iso_home,
        &iso_xdg,
        &[
            "swarm",
            "replay-fixture",
            "--json",
            "--fixture",
            "replay-fixture.fixture.json",
        ],
        &ambient,
    );
    let iso_replay_json = parse_stdout_json(&iso_replay_out);

    let iso_capsule_out = run_cass(
        &iso_home,
        &iso_xdg,
        &[
            "swarm",
            "repro-capsule",
            "--json",
            "--fixture",
            "repro-capsule.fixture.json",
        ],
        &ambient,
    );
    let iso_capsule_json = parse_stdout_json(&iso_capsule_out);

    let sentinels = [
        sentinel_detail,
        sentinel_env,
        sentinel_ambient,
        sentinel_path,
        sentinel_session,
        sentinel_incident_id,
        "LIVE_ARCHIVE_SENTINEL",
    ];
    let surfaces = [
        (
            "captured_replay_stdout",
            String::from_utf8_lossy(&replay_out.stdout).into_owned(),
        ),
        (
            "captured_replay_stderr",
            String::from_utf8_lossy(&replay_out.stderr).into_owned(),
        ),
        (
            "captured_capsule_stdout",
            String::from_utf8_lossy(&capsule_out.stdout).into_owned(),
        ),
        (
            "captured_capsule_stderr",
            String::from_utf8_lossy(&capsule_out.stderr).into_owned(),
        ),
        (
            "error_stdout",
            String::from_utf8_lossy(&err_out.stdout).into_owned(),
        ),
        (
            "error_stderr",
            String::from_utf8_lossy(&err_out.stderr).into_owned(),
        ),
        (
            "replayed_fixture_stdout",
            String::from_utf8_lossy(&iso_replay_out.stdout).into_owned(),
        ),
        (
            "replayed_capsule_stdout",
            String::from_utf8_lossy(&iso_capsule_out.stdout).into_owned(),
        ),
    ];
    for (surface_name, text) in &surfaces {
        for sentinel in &sentinels {
            assert!(
                !text.contains(sentinel),
                "sentinel `{sentinel}` leaked in {surface_name}:\n{text}"
            );
        }
    }

    assert_eq!(
        iso_replay_json["manifest"]["deterministic_hash"],
        replay_json["manifest"]["deterministic_hash"]
    );
    assert_eq!(
        iso_capsule_json["manifest"]["capsule_id"],
        capsule_json["manifest"]["capsule_id"]
    );
    assert!(
        !trap_marker.exists(),
        "recorded command must NEVER be executed during capture or replay"
    );
    assert_eq!(
        fs::read(&archive_db).expect("read live archive db"),
        archive_sentinel_bytes,
        "live archive DB must remain byte-identical"
    );
    assert_eq!(replay_json["capture"]["live_archive_read"], json!(false));
    assert_eq!(
        capsule_json["capture"]["ambient_env_captured"],
        json!(false)
    );
}
