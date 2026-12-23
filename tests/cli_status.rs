use assert_cmd::Command;
use coding_agent_search::search::tantivy::{SCHEMA_HASH, expected_index_dir};
use coding_agent_search::sources::config::{SourceDefinition, SourcesConfig, SyncSchedule};
use coding_agent_search::storage::sqlite::CURRENT_SCHEMA_VERSION;
use fs2::FileExt;
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

fn write_quarantined_manifest(generation_dir: &Path) {
    fs::create_dir_all(generation_dir).expect("create generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": "gen-quarantined",
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 9,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-a",
                "shard_ordinal": 0,
                "state": "quarantined",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 9,
                "message_count": 9,
                "artifact_bytes": 512,
                "stable_hash": "stable-hash-a",
                "reclaimable": false,
                "pinned": false,
                "recovery_reason": null,
                "quarantine_reason": "validation_failed"
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "failed",
            "publish_state": "quarantined",
            "failure_history": []
        }))
        .expect("serialize manifest"),
    )
    .expect("write manifest");
}

fn write_generation_manifest(
    generation_dir: &Path,
    generation_id: &str,
    build_state: &str,
    publish_state: &str,
    shard_state: &str,
    pinned: bool,
    reclaimable: bool,
) {
    fs::create_dir_all(generation_dir).expect("create generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 3,
            "generation_id": generation_id,
            "attempt_id": format!("{generation_id}-attempt"),
            "created_at_ms": 1_733_000_010_000_i64,
            "updated_at_ms": 1_733_000_010_321_i64,
            "source_db_fingerprint": "fp-lifecycle-test",
            "conversation_count": 4,
            "message_count": 12,
            "indexed_doc_count": 12,
            "equivalence_manifest_fingerprint": "eq-lifecycle-test",
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": format!("{generation_id}-shard"),
                "shard_ordinal": 0,
                "state": shard_state,
                "updated_at_ms": 1_733_000_010_222_i64,
                "indexed_doc_count": 12,
                "message_count": 12,
                "artifact_bytes": 256,
                "stable_hash": format!("{generation_id}-stable"),
                "reclaimable": reclaimable,
                "pinned": pinned,
                "recovery_reason": null,
                "quarantine_reason": if shard_state == "quarantined" { Some("validation_failed") } else { None::<&str> }
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": build_state,
            "publish_state": publish_state,
            "failure_history": []
        }))
        .expect("serialize manifest"),
    )
    .expect("write manifest");
    fs::write(
        generation_dir.join("segment"),
        format!("{generation_id}-artifact-bytes"),
    )
    .expect("write generation artifact");
}

fn write_remote_source_config(config_home: &Path) {
    let mut source = SourceDefinition::ssh("status-remote", "user@status-remote");
    source.paths = vec!["~/.codex/sessions".to_string()];
    source.sync_schedule = SyncSchedule::Hourly;
    SourcesConfig {
        sources: vec![source],
        disabled_agents: Vec::new(),
    }
    .save_to(&config_home.join("cass/sources.toml"))
    .expect("write sources config");
}

fn isolated_cass_cmd(temp_home: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1");
    cmd.env("CASS_IGNORE_SOURCES_CONFIG", "1");
    cmd.env("HOME", temp_home);
    cmd.env("XDG_DATA_HOME", temp_home.join(".local/share"));
    cmd.env("XDG_CONFIG_HOME", temp_home.join(".config"));
    cmd.env("CODEX_HOME", temp_home.join(".codex"));
    cmd
}

fn write_ingest_quarantine_record(data_dir: &Path) {
    write_ingest_quarantine_records(data_dir, 1);
}

fn write_ingest_quarantine_records(data_dir: &Path, count: usize) {
    let quarantine_dir = data_dir.join("quarantine");
    fs::create_dir_all(&quarantine_dir).expect("create ingest quarantine dir");
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut lines = String::new();
    for idx in 0..count {
        let started_at = i64::try_from(idx).expect("idx fits i64") + 1;
        let ended_at = started_at + 1;
        let record = json!({
            "schema_version": 1,
            "conversation_id": format!("tester|/logs/demo-{idx}.jsonl|/workspace/demo|poison-{idx}|{started_at}|{ended_at}|1"),
            "schema_version_at_quarantine": CURRENT_SCHEMA_VERSION,
            "first_quarantined_at_ms": now_ms,
            "last_attempt_at_ms": now_ms,
            "attempt_count": 1,
            "reason": "index-ingest-out-of-memory",
            "error_kind": "out-of-memory",
            "last_error": "out of memory",
            "agent_slug": "tester",
            "external_id": format!("poison-{idx}"),
            "source_path": format!("/logs/demo-{idx}.jsonl"),
            "workspace": "/workspace/demo",
            "started_at": started_at,
            "ended_at": ended_at,
            "message_count": 1
        });
        lines.push_str(&format!("{record}\n"));
    }
    fs::write(quarantine_dir.join("index_ingest_poison.jsonl"), lines)
        .expect("write ingest quarantine record");
}

fn seed_active_rebuild_runtime(data_dir: &Path) -> std::fs::File {
    let db_path = data_dir.join("agent_search.db");
    let index_path = expected_index_dir(data_dir);
    fs::create_dir_all(&index_path).expect("create index dir");
    fs::write(
        index_path.join(".lexical-rebuild-state.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 3,
            "schema_hash": SCHEMA_HASH,
            "db": {
                "db_path": db_path.display().to_string(),
                "total_conversations": 10,
                "total_messages": 20,
                "storage_fingerprint": "seed:10"
            },
            "page_size": 1024,
            "committed_offset": 4,
            "committed_conversation_id": 4,
            "processed_conversations": 4,
            "indexed_docs": 20,
            "committed_meta_fingerprint": null,
            "pending": null,
            "completed": false,
            "updated_at_ms": 1_733_000_123_000_i64,
            "runtime": {
                "queue_depth": 3,
                "inflight_message_bytes": 65_536,
                "max_message_bytes_in_flight": 131_072,
                "pending_batch_conversations": 9,
                "pending_batch_message_bytes": 131_072,
                "page_prep_workers": 6,
                "active_page_prep_jobs": 2,
                "ordered_buffered_pages": 4,
                "budget_generation": 1,
                "producer_budget_wait_count": 2,
                "producer_budget_wait_ms": 17,
                "producer_handoff_wait_count": 1,
                "producer_handoff_wait_ms": 9,
                "host_loadavg_1m_milli": 7_250,
                "controller_mode": "pressure_limited",
                "controller_reason": "queue_depth_3_reached_pipeline_capacity_3",
                "staged_merge_workers_max": 3,
                "staged_merge_allowed_jobs": 1,
                "staged_merge_active_jobs": 1,
                "staged_merge_ready_artifacts": 5,
                "staged_merge_ready_groups": 1,
                "staged_merge_controller_reason": "page_prep_workers_saturated_6_of_6",
                "staged_shard_build_workers_max": 6,
                "staged_shard_build_allowed_jobs": 5,
                "staged_shard_build_active_jobs": 4,
                "staged_shard_build_pending_jobs": 2,
                "staged_shard_build_controller_reason": "reserving_1_slots_for_staged_merge_active_jobs_1_ready_groups_1",
                "updated_at_ms": 1_733_000_124_000_i64
            }
        }))
        .expect("serialize rebuild state"),
    )
    .expect("write rebuild state");

    let lock_path = data_dir.join("index-run.lock");
    let mut lock_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open lock file");
    lock_file.lock_exclusive().expect("hold index lock");
    writeln!(
        lock_file,
        "pid={}\nstarted_at_ms={}\ndb_path={}\nmode=index",
        std::process::id(),
        1_733_000_111_000_i64,
        db_path.display()
    )
    .expect("write lock metadata");
    lock_file.flush().expect("flush lock metadata");
    lock_file
}

#[test]
fn status_source_scan_currency_reports_overdue_disabled_unknown_and_noop() {
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::Value;

    let mut builder = tempfile::Builder::new();
    builder
        .prefix("cass-source-currency-")
        .disable_cleanup(true);
    let tmp = builder.tempdir().unwrap();
    let home = tmp.path();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .unwrap();
    let data = home.join("data");
    let source = home.join(".codex/sessions/2025/11/25/rollout-test.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let original = include_str!("fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl");
    fs::write(&source, original).unwrap();
    // A finished session. Since stable-prefix admission (f9d7a0a80), a Codex
    // rollout written within the active-session recent-write window (120 s by
    // default) is held back, and the incremental run below keeps the scan clock.
    fs::File::open(&source)
        .and_then(|file| {
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
        })
        .unwrap();
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(30));
        cmd
    };
    cass()
        .args(["index", "--full", "--json", "--no-progress-events"])
        .assert()
        .success();
    let hits = cass()
        .args([
            "search",
            "soldier",
            "--json",
            "--mode",
            "lexical",
            "--fields",
            "content",
            "--no-maintenance",
            "--no-daemon",
            "--limit",
            "3",
        ])
        .output()
        .unwrap();
    assert!(hits.status.success(), "{hits:?}");
    let hits: Value = serde_json::from_slice(&hits.stdout).unwrap();
    assert!(
        hits["hits"].as_array().unwrap().iter().any(|hit| {
            hit["content"]
                .as_str()
                .is_some_and(|text| text.contains("soldier"))
        }),
        "populated archive control: {hits}"
    );

    let database = data.join("agent_search.db");
    // Exercise consumption of a cached structural failure on a real readable,
    // populated archive. Derive its wire shape and fingerprint from the actual
    // full-index writer; this is not a physical-corruption detection fixture.
    let attestation_path = data.join("integrity_attestation.json");
    let original_attestation = fs::read(&attestation_path).unwrap();
    let mut failed_attestation: Value = serde_json::from_slice(&original_attestation).unwrap();
    assert_eq!(failed_attestation["version"], 1);
    assert_eq!(failed_attestation["verdict"], "pass");
    failed_attestation["verdict"] = json!("fail");
    failed_attestation["detail"] = json!("fixture structural failure from a completed probe");
    fs::write(
        &attestation_path,
        serde_json::to_vec(&failed_attestation).unwrap(),
    )
    .unwrap();
    let failed = cass().args(["status", "--json"]).output().unwrap();
    assert!(failed.status.success(), "{failed:?}");
    let failed: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(failed["healthy"], false, "{failed}");
    assert_eq!(failed["database"]["opened"], true, "{failed}");
    assert_ne!(failed["database"]["integrity"], "corrupt", "{failed}");
    assert_eq!(failed["storage_integrity"]["attestation_source"], "cached");
    assert_eq!(
        failed["storage_integrity"]["storage_state"],
        "integrity_failed"
    );
    assert!(
        failed["recommended_action"]
            .as_str()
            .unwrap()
            .contains("do NOT run 'cass index'"),
        "{failed}"
    );
    assert_eq!(failed["recommended_commands"].as_array().unwrap().len(), 1);
    assert_eq!(
        failed["recommended_commands"][0]["id"],
        "inspect-archive-health"
    );
    assert_eq!(failed["recommended_commands"][0]["safety"], "read-only");
    let human = cass()
        .args(["--color", "never", "status"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(
        human.contains("MALFORMED (cached structural integrity probe)"),
        "{human}"
    );
    assert!(human.contains("Do NOT run 'cass index'"), "{human}");
    assert!(human.contains("db=corrupt"), "{human}");
    assert!(!human.contains("cass index --full"), "{human}");

    let assert_corruption_advice = |surface: &str| {
        let output = cass().args([surface, "--json"]).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(if surface == "health" { 1 } else { 0 }),
            "{output:?}"
        );
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["status"], "unhealthy", "{surface}: {payload}");
        assert_eq!(payload["healthy"], false, "{surface}: {payload}");
        assert!(
            payload["recommended_action"]
                .as_str()
                .unwrap()
                .contains("do NOT run 'cass index'"),
            "{surface}: {payload}"
        );
        let commands = payload["recommended_commands"].as_array().unwrap();
        assert_eq!(commands.len(), 1, "{surface}: {payload}");
        assert_eq!(
            commands[0]["id"], "inspect-archive-health",
            "{surface}: {payload}"
        );
        assert_eq!(commands[0]["safety"], "read-only");
        if surface == "triage" {
            assert_eq!(payload["next_command"], commands[0]["command"]);
            assert_ne!(
                payload["readiness"]["database"]["integrity"], "corrupt",
                "cached evidence must not relabel the live probe"
            );
        }
        let human = cass().args(["--color", "never", surface]).output().unwrap();
        assert_eq!(human.status.code(), output.status.code(), "{human:?}");
        let human = String::from_utf8(human.stdout).unwrap();
        assert!(human.contains("db=corrupt"), "{surface}: {human}");
        assert!(!human.contains("cass index --full"), "{surface}: {human}");
    };
    for surface in ["health", "triage"] {
        assert_corruption_advice(surface);
    }
    let binary_only = cass()
        .args(["health", "--binary-only", "--json"])
        .output()
        .unwrap();
    assert!(binary_only.status.success(), "{binary_only:?}");
    let binary_only: Value = serde_json::from_slice(&binary_only.stdout).unwrap();
    assert_eq!(binary_only["healthy"], false, "{binary_only}");
    assert_eq!(binary_only["exit_policy"], "binary-only");

    // Preserve the real derived asset while testing the tempting full-rebuild
    // branch. An absent lexical index must never override known archive damage.
    let index_path = expected_index_dir(&data);
    let retained_index = home.join("retained-lexical-index");
    fs::rename(&index_path, &retained_index).unwrap();
    let missing = cass().args(["status", "--json"]).output().unwrap();
    assert!(missing.status.success(), "{missing:?}");
    let missing: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing["index"]["exists"], false);
    assert_eq!(missing["healthy"], false);
    assert_eq!(
        missing["storage_integrity"]["storage_state"],
        "integrity_failed"
    );
    assert_eq!(missing["recommended_commands"].as_array().unwrap().len(), 1);
    assert_eq!(
        missing["recommended_commands"][0]["id"],
        "inspect-archive-health"
    );
    let human = cass()
        .args(["--color", "never", "status"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains("Do NOT run 'cass index'"), "{human}");
    assert!(!human.contains("run 'cass index --full'"), "{human}");
    assert!(!human.contains("Run 'cass index --full'"), "{human}");
    for surface in ["status", "health", "triage"] {
        assert_corruption_advice(surface);
    }
    fs::rename(&retained_index, &index_path).unwrap();

    for invalidation in ["expired", "fingerprint-mismatch"] {
        let mut ignored = failed_attestation.clone();
        if invalidation == "expired" {
            ignored["checked_at_ms"] =
                json!(chrono::Utc::now().timestamp_millis() - 8 * 86_400_000);
        } else {
            ignored["db_size_bytes"] = json!(fs::metadata(&database).unwrap().len() + 1);
        }
        fs::write(&attestation_path, serde_json::to_vec(&ignored).unwrap()).unwrap();
        let output = cass().args(["status", "--json"]).output().unwrap();
        assert!(output.status.success(), "{invalidation}: {output:?}");
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["healthy"], true, "{invalidation}: {payload}");
        assert_eq!(payload["storage_integrity"]["attestation_source"], "none");
        assert!(
            payload["recommended_commands"]
                .as_array()
                .unwrap()
                .iter()
                .all(|command| command["id"] != "inspect-archive-health"),
            "{invalidation}: {payload}"
        );
        for surface in ["health", "triage"] {
            let output = cass().args([surface, "--json"]).output().unwrap();
            assert!(
                output.status.success(),
                "{invalidation} {surface}: {output:?}"
            );
            let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                payload["healthy"], true,
                "{invalidation} {surface}: {payload}"
            );
            assert!(
                payload["recommended_commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|command| command["id"] != "inspect-archive-health"),
                "{invalidation} {surface}: {payload}"
            );
        }
    }
    fs::write(&attestation_path, original_attestation).unwrap();

    let overdue_at = chrono::Utc::now().timestamp_millis() - 84 * 86_400_000;
    FrankenStorage::open(&database)
        .unwrap()
        .set_last_scan_ts(overdue_at)
        .unwrap();
    // Backdating canonical metadata invalidates the lexical source-epoch
    // proof. Rebuild only the derived asset so the archive is genuinely fresh
    // against SQLite while its last completed source scan stays overdue.
    cass()
        .args(["index", "--force-rebuild", "--json", "--no-progress-events"])
        .assert()
        .success();
    assert_eq!(
        FrankenStorage::open_readonly(&database)
            .unwrap()
            .get_last_scan_ts()
            .unwrap(),
        Some(overdue_at),
        "canonical-only repair must preserve the source-scan watermark"
    );
    let old = cass().args(["status", "--json"]).output().unwrap();
    assert!(old.status.success(), "{old:?}");
    let old: Value = serde_json::from_slice(&old.stdout).unwrap();
    assert_eq!(old["healthy"], true, "{old}");
    assert_eq!(old["index"]["fresh"], true, "{old}");
    assert_eq!(old["source_scan"]["last_completed_at_ms"], overdue_at);
    assert!(old["source_scan"]["age_seconds"].as_u64().unwrap() >= 84 * 86_400);
    assert_eq!(old["source_scan"]["interval_seconds"], 300);
    assert_eq!(old["source_scan"]["overdue"], true);
    let triage = cass()
        .args(["triage", "--json", "--timeout", "10000"])
        .output()
        .unwrap();
    assert!(triage.status.success(), "{triage:?}");
    let triage: Value = serde_json::from_slice(&triage.stdout).unwrap();
    let scan = &triage["readiness"]["source_scan"];
    assert_eq!(scan["last_completed_at_ms"], overdue_at, "{triage}");
    assert_eq!(scan["interval_seconds"], 300, "{triage}");
    assert_eq!(scan["overdue"], true, "{triage}");
    assert!(scan["age_seconds"].as_u64().unwrap() >= 84 * 86_400);
    assert!(
        old["recommended_action"]
            .as_str()
            .unwrap()
            .contains("scan sources"),
        "{old}"
    );
    assert_eq!(old["recommended_commands"][0]["id"], "scan-sources");
    assert!(
        old["recommended_commands"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("cass index --json --no-progress-events --data-dir ")
    );
    assert_eq!(old["recommended_commands"][1]["id"], "verify-source-scan");
    assert!(
        old["recommended_commands"][1]["command"]
            .as_str()
            .unwrap()
            .starts_with("cass status --json --data-dir ")
    );
    let human = cass()
        .args(["--color", "never", "status"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains("Healthy (source scan overdue)"), "{human}");
    assert!(human.contains("Currency: OVERDUE"), "{human}");
    assert!(human.contains("scan sources"), "{human}");
    assert_eq!(
        FrankenStorage::open_readonly(&database)
            .unwrap()
            .get_last_scan_ts()
            .unwrap(),
        Some(overdue_at),
        "status must not update the scan clock or start indexing"
    );

    for interval in ["0", "10000000"] {
        let output = cass()
            .env("CASS_AUTO_REFRESH_SOURCE_SCAN_SECS", interval)
            .args(["status", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["source_scan"]["last_completed_at_ms"], overdue_at);
        assert_eq!(
            payload["source_scan"]["interval_seconds"],
            interval.parse::<u64>().unwrap()
        );
        assert_eq!(payload["source_scan"]["overdue"], false);
        assert!(
            payload["recommended_commands"]
                .as_array()
                .unwrap()
                .iter()
                .all(|command| command["id"] != "scan-sources")
        );
        assert!(
            !payload["recommended_action"]
                .as_str()
                .unwrap_or_default()
                .contains("scan sources")
        );
    }

    FrankenStorage::open(&database)
        .unwrap()
        .set_last_scan_ts(0)
        .unwrap();
    let unknown = cass().args(["status", "--json"]).output().unwrap();
    assert!(unknown.status.success(), "{unknown:?}");
    let unknown: Value = serde_json::from_slice(&unknown.stdout).unwrap();
    assert!(unknown["source_scan"]["last_completed_at_ms"].is_null());
    assert!(unknown["source_scan"]["age_seconds"].is_null());
    assert!(unknown["source_scan"]["overdue"].is_null());
    assert!(
        unknown["recommended_commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|command| command["id"] != "scan-sources")
    );

    cass()
        .args(["index", "--json", "--no-progress-events"])
        .assert()
        .success();
    let recent = cass().args(["status", "--json"]).output().unwrap();
    assert!(recent.status.success(), "{recent:?}");
    let recent: Value = serde_json::from_slice(&recent.stdout).unwrap();
    assert_eq!(recent["healthy"], true, "{recent}");
    assert_eq!(recent["index"]["fresh"], true, "{recent}");
    assert_eq!(recent["source_scan"]["overdue"], false);
    assert!(recent["source_scan"]["age_seconds"].as_u64().unwrap() < 300);
    assert!(
        recent["recommended_commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|command| command["id"] != "scan-sources")
    );
    assert!(
        !recent["recommended_action"]
            .as_str()
            .unwrap_or_default()
            .contains("scan sources")
    );
    assert_eq!(fs::read_to_string(source).unwrap(), original);

    let guide = cass().args(["robot-docs", "guide"]).output().unwrap();
    assert!(guide.status.success(), "{guide:?}");
    assert!(
        String::from_utf8(guide.stdout)
            .unwrap()
            .contains("source_scan.overdue")
    );
}

#[test]
fn status_and_health_json_original_codex_full_plain_append_and_noop() {
    use serde_json::Value;

    let mut builder = tempfile::Builder::new();
    builder
        .prefix("cass-original-codex-health-")
        .disable_cleanup(true);
    #[cfg(unix)]
    let tmp = builder.tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let tmp = builder.tempdir().unwrap();
    let home = tmp.path();
    // Keep dotenv inside the private HOME even when a caller sets TMPDIR.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .unwrap();
    let data = home.join("data");
    let source = home.join(".codex/sessions/2025/11/25/rollout-test.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        &source,
        include_str!("fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl"),
    )
    .unwrap();
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(30));
        cmd
    };
    let cold = cass().args(["health", "--json"]).output().unwrap();
    assert_eq!(cold.status.code(), Some(1), "{cold:?}");
    let cold: Value = serde_json::from_slice(&cold.stdout).unwrap();
    assert_eq!(cold["healthy"], false, "{cold}");
    assert_eq!(cold["status"], "not_initialized", "{cold}");

    let mut append_manifest = None;
    for phase in [
        "full",
        "plain-append",
        "plain-noop",
        "plain-new-session",
        "plain-new-session-noop",
    ] {
        if phase == "plain-append" {
            writeln!(
                OpenOptions::new().append(true).open(&source).unwrap(),
                "{}",
                json!({
                    "timestamp": "2026-11-12T08:00:00.000Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": "zzordinarycodexhealth new persisted provider message"
                        }]
                    }
                })
            )
            .unwrap();
        }
        if phase == "plain-new-session" {
            let mut session: Value = serde_json::from_str(
                include_str!("fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl")
                    .lines()
                    .next()
                    .unwrap(),
            )
            .unwrap();
            session["payload"]["id"] = json!("second-codex-health-session");
            let mut second = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(source.with_file_name("rollout-second.jsonl"))
                .unwrap();
            writeln!(second, "{session}").unwrap();
            writeln!(
                second,
                "{}",
                json!({
                    "timestamp": "2026-11-12T08:01:00.000Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": "zznewcodexsessionhealth new persisted provider session"
                        }]
                    }
                })
            )
            .unwrap();
        }
        let mut index = cass();
        index.args(["index", "--json", "--no-progress-events"]);
        if phase == "full" {
            index.arg("--full");
        }
        let indexed = index.output().unwrap();
        assert!(indexed.status.success(), "{phase}: {indexed:?}");
        let health = cass().args(["health", "--json"]).output().unwrap();
        assert!(health.status.success(), "{phase}: {health:?}");
        let health: Value = serde_json::from_slice(&health.stdout).unwrap();
        assert_eq!(health["healthy"], true, "{phase}: {health}");
        let status = cass().args(["status", "--json"]).output().unwrap();
        assert!(status.status.success(), "{phase}: {status:?}");
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["index"]["status"], "ready", "{phase}: {status}");
        assert_eq!(status["index"]["fresh"], true, "{phase}: {status}");
        let query = if phase == "full" {
            "soldier"
        } else if matches!(phase, "plain-new-session" | "plain-new-session-noop") {
            "zznewcodexsessionhealth"
        } else {
            "zzordinarycodexhealth"
        };
        let hits = cass()
            .args([
                "search",
                query,
                "--json",
                "--mode",
                "lexical",
                "--fields",
                "content",
                "--no-maintenance",
                "--no-daemon",
                "--limit",
                "3",
            ])
            .output()
            .unwrap();
        assert!(hits.status.success(), "{phase}: {hits:?}");
        let hits: Value = serde_json::from_slice(&hits.stdout).unwrap();
        assert!(
            hits["hits"].as_array().unwrap().iter().any(|hit| {
                hit.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains(query))
            }),
            "{phase}: {hits}"
        );
        let manifest = fs::read(expected_index_dir(&data).join("MANIFEST")).unwrap();
        if matches!(phase, "plain-append" | "plain-new-session") {
            append_manifest = Some(manifest);
        } else if matches!(phase, "plain-noop" | "plain-new-session-noop") {
            assert_eq!(Some(&manifest), append_manifest.as_ref());
        }
    }
}

#[test]
fn watch_once_publishes_settled_source_proof_and_respects_audit_budget() {
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::Value;

    for start_with_full_index in [false, true] {
        let tmp = tempfile::Builder::new()
            .prefix("cass-watch-once-health-")
            .disable_cleanup(true)
            .tempdir()
            .unwrap();
        let home = tmp.path();
        eprintln!("Watch-once health regression artifacts: {}", home.display());
        // Do not let dotenv search ancestors of the private HOME.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(home.join(".env"))
            .unwrap();
        let data = home.join("data");
        let source = home.join(".claude/projects/health/session.jsonl");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(
            &source,
            include_str!("fixtures/claude_code_real/projects/-test-project/agent-test123.jsonl"),
        )
        .unwrap();
        // Every write to the session here is a finished one. Since stable-prefix
        // admission (90e68ceac, for Claude Code JSONL), a source written within
        // the active-session recent-write window (120 s by default) keeps its
        // trailing record pending, so its root's watch replay never settles.
        let age_closed_session = || {
            fs::File::open(&source)
                .and_then(|file| {
                    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
                })
                .unwrap();
        };
        age_closed_session();
        let cass = || {
            let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
            cmd.env_clear();
            for key in ["PATH", "SystemRoot", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            cmd.current_dir(home)
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_CACHE_HOME", home.join(".cache"))
                .env("CODEX_HOME", home.join(".codex"))
                .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
                .env("CASS_DATA_DIR", &data)
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_IGNORE_SOURCES_CONFIG", "1")
                .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
                .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
                .env("FRANKENSEARCH_MODEL_DIR", "")
                .env("RUST_MIN_STACK", "134217728")
                .timeout(Duration::from_secs(30));
            cmd
        };
        let index = |path: Option<&Path>, automatic_limit: Option<&str>| {
            let mut cmd = cass();
            cmd.args(["index", "--json", "--no-progress-events"]);
            if let Some(path) = path {
                cmd.arg("--watch-once").arg(path);
            } else {
                cmd.arg("--full");
            }
            if let Some(limit) = automatic_limit {
                cmd.env(
                    "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
                    limit,
                );
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "index: {output:?}");
        };
        let ready = |phase: &str| {
            let health = cass().args(["health", "--json"]).output().unwrap();
            assert!(health.status.success(), "{phase}: {health:?}");
            let health: Value = serde_json::from_slice(&health.stdout).unwrap();
            assert_eq!(health["healthy"], true, "{phase}: {health}");
            let status = cass().args(["status", "--json"]).output().unwrap();
            assert!(status.status.success(), "{phase}: {status:?}");
            let status: Value = serde_json::from_slice(&status.stdout).unwrap();
            assert_eq!(status["index"]["status"], "ready", "{phase}: {status}");
            assert_eq!(status["index"]["fresh"], true, "{phase}: {status}");
        };
        if start_with_full_index {
            // An explicit full index retains its existing audit exemption.
            index(None, Some("1"));
        } else {
            index(Some(&source), None);
        }
        ready("initial publication");

        writeln!(
            OpenOptions::new().append(true).open(&source).unwrap(),
            "{}",
            json!({
                "type": "user",
                "uuid": "watch-once-health-append",
                "parentUuid": "msg-001",
                "sessionId": "test-session",
                "timestamp": "2026-11-11T02:00:01.000Z",
                "cwd": "/test/project",
                "message": {"role": "user", "content": "zzwatchoncehealthyappend real provider input"}
            })
        )
        .unwrap();
        // The append still changes the source's size, so it is still reparsed.
        age_closed_session();
        index(Some(&source), None);
        ready("watch-once append");
        let hit = cass()
            .args([
                "search",
                "zzwatchoncehealthyappend",
                "--json",
                "--mode",
                "lexical",
                "--no-maintenance",
                "--no-daemon",
                "--limit",
                "1",
            ])
            .output()
            .unwrap();
        assert!(hit.status.success(), "{hit:?}");
        let hit: Value = serde_json::from_slice(&hit.stdout).unwrap();
        assert_eq!(hit["hits"].as_array().unwrap().len(), 1, "{hit}");

        let generation = expected_index_dir(&data);
        let manifest_before = fs::read(generation.join("MANIFEST")).unwrap();
        index(Some(&source), None);
        ready("watch-once no-op");
        assert_eq!(
            fs::read(generation.join("MANIFEST")).unwrap(),
            manifest_before,
            "freshness verification must not republish the native index"
        );
        let unclaimed = home.join("unclaimed.input");
        fs::write(&unclaimed, "not a provider transcript").unwrap();
        index(Some(&unclaimed), None);
        ready("unclaimed watch-once no-op");
        assert_eq!(
            fs::read(generation.join("MANIFEST")).unwrap(),
            manifest_before
        );

        // A same-count raw edit is not an index-produced metadata transition.
        // Passive reads and a size-deferred one-shot run cannot renew its proof.
        // The edit leaves role, author, created_at and content alone: since
        // 90e68ceac a Claude message whose canonical projection differs from
        // its source is refused as conflicting history ("reconciliation is
        // required", exit 9) before any audit runs.
        let proof_path = generation.join(".lexical-rebuild-state.json");
        let proof_before = fs::read(&proof_path).unwrap();
        let storage = FrankenStorage::open(&data.join("agent_search.db")).unwrap();
        assert_eq!(
            storage
                .raw()
                .execute("UPDATE messages SET extra_json = '{\"raw_edit\":true}' WHERE idx = 0")
                .unwrap(),
            1
        );
        storage.close_without_checkpoint().unwrap();
        let health = cass().args(["health", "--json"]).output().unwrap();
        assert_eq!(health.status.code(), Some(1), "{health:?}");
        assert_eq!(fs::read(&proof_path).unwrap(), proof_before);
        // An index run that skips the audit vouches for the archive as it
        // leaves it (GH #603). Health accepts that, and still says so.
        index(Some(&source), Some("1"));
        let health = cass().args(["health", "--json"]).output().unwrap();
        assert_eq!(health.status.code(), Some(0), "{health:?}");
        let health: Value = serde_json::from_slice(&health.stdout).unwrap();
        let state = &health["state"]["index"];
        assert_eq!(state["content_audit_deferred"], true, "{health}");
        assert_eq!(state["fresh"], false, "{health}");
        assert_eq!(state["status"], "unverified", "{health}");
        assert_ne!(health["warnings"].as_array().map(Vec::len), Some(0));
        let proof_after: Value = serde_json::from_slice(&fs::read(&proof_path).unwrap()).unwrap();
        let proof_before: Value = serde_json::from_slice(&proof_before).unwrap();
        assert_eq!(
            proof_after["completed_source_epoch"], proof_before["completed_source_epoch"],
            "a deferred audit must not copy the changed archive epoch"
        );
        assert_eq!(
            fs::read(generation.join("MANIFEST")).unwrap(),
            manifest_before
        );

        for flag in ["--full", "--force-rebuild"] {
            let output = cass()
                .args([
                    "index",
                    "--json",
                    "--no-progress-events",
                    flag,
                    "--watch-once",
                ])
                .arg(&source)
                .env(
                    "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
                    "1",
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{flag}: {output:?}");
            ready(flag);
        }
    }
}

/// GH #578: while watch replay debt is pending, status and triage must name a
/// command that can clear it. A plain `cass index` succeeds and leaves the
/// debt in place; the next `--watch-once` of a path in that source replays it.
/// The debt row is the exact record an interrupted watch of this Claude root
/// leaves behind, written while no cass process runs.
#[test]
fn pending_watch_replay_hint_names_a_command_that_clears_it() {
    use serde_json::Value;

    let tmp = tempfile::Builder::new()
        .prefix("cass-gh578-replay-hint-")
        .tempdir()
        .unwrap();
    let home = tmp.path();
    // Do not let dotenv search ancestors of the private HOME.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .unwrap();
    let data = home.join("data");
    let source = home.join(".claude/projects/health/session.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        &source,
        include_str!("fixtures/claude_code_real/projects/-test-project/agent-test123.jsonl"),
    )
    .unwrap();
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            // The fixture is seconds old. Inside the active-session window
            // watch-once treats it as still being written and keeps the debt.
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(30));
        cmd
    };
    let index = |watch_once: Option<&Path>, full: bool| {
        let mut cmd = cass();
        cmd.args(["index", "--json", "--no-progress-events"]);
        if full {
            cmd.arg("--full");
        }
        if let Some(path) = watch_once {
            cmd.arg("--watch-once").arg(path);
        }
        cmd.output().unwrap()
    };
    let payload = |command: &str| -> Value {
        let output = cass().args([command, "--json"]).output().unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{command}: {error}: {output:?}"))
    };
    let assert_replay_hint = |phase: &str| {
        let status = payload("status");
        assert_eq!(
            status["pending"]["lexical_replay"], true,
            "{phase}: watch replay debt must still be pending: {status}"
        );
        for (command, state) in [("status", status), ("triage", payload("triage"))] {
            let action = state["recommended_action"].as_str().unwrap_or_default();
            assert!(
                action.contains("cass index --full")
                    && action.contains("cass index --watch-once")
                    && !action.contains("to refresh the index"),
                "{phase}: {command} must name a command that clears watch replay debt: {state}"
            );
        }
    };

    let full = index(None, true);
    assert!(full.status.success(), "full: {full:?}");
    {
        use coding_agent_search::franken_sync::compat::ConnectionExt;
        use coding_agent_search::storage::sqlite::FrankenStorage;
        let root = fs::canonicalize(home.join(".claude/projects")).unwrap();
        // WatchLexicalReplayDebt serializes its fields in declaration order,
        // and its key is the BLAKE3 hash of exactly that value.
        let value = format!(
            r#"{{"connector":"cd","source_id":"local","path":{}}}"#,
            serde_json::to_string(&root).unwrap()
        );
        let key = format!(
            "watch_lexical_replay_v1:{}",
            blake3::hash(value.as_bytes()).to_hex()
        );
        let storage = FrankenStorage::open(&data.join("agent_search.db")).unwrap();
        storage
            .raw()
            .execute_compat(
                "INSERT INTO meta(key, value) VALUES (?1, ?2)",
                coding_agent_search::franken_sync::params![key.as_str(), value.as_str()],
            )
            .unwrap();
        storage.close().unwrap();
    }
    assert_replay_hint("interrupted watch debt");

    let plain = index(None, false);
    assert!(plain.status.success(), "plain: {plain:?}");
    assert_replay_hint("after a plain cass index");

    // The debt names the whole source root. A watch-once narrowed to one
    // session file cannot discharge it, which is why the hint asks for the
    // root directory.
    let single_file = index(Some(&source), false);
    assert!(
        single_file.status.success(),
        "file watch-once: {single_file:?}"
    );
    assert_replay_hint("after a watch-once of one session file");

    let replayed = index(Some(&home.join(".claude/projects")), false);
    assert!(replayed.status.success(), "root watch-once: {replayed:?}");
    let status = payload("status");
    assert_eq!(status["pending"]["lexical_replay"], false, "{status}");
    assert!(
        !status["recommended_action"]
            .as_str()
            .unwrap_or_default()
            .contains("cass index --watch-once"),
        "{status}"
    );
}

/// GH #578: an agent that runs the first writing entry of `recommended_commands`
/// until status settles must clear pending watch replay. A plain `cass index`
/// never clears it, so a list that offers one keeps such an agent looping.
/// The archive holds an OpenCode database and a Claude Code root, each with
/// the exact debt row an interrupted watch of that source leaves behind.
#[test]
fn pending_watch_replay_recommended_commands_clear_it_when_followed() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::franken_sync::{Connection, params};
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::Value;

    let tmp = tempfile::Builder::new()
        .prefix("cass-gh578-replay-commands-")
        .tempdir()
        .unwrap();
    let home = tmp.path();
    // Do not let dotenv search ancestors of the private HOME.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .unwrap();
    let data = home.join("data");
    let claude_root = home.join(".claude/projects");
    let session = claude_root.join("health/session.jsonl");
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::write(
        &session,
        include_str!("fixtures/claude_code_real/projects/-test-project/agent-test123.jsonl"),
    )
    .unwrap();
    // An OpenCode 1.2+ store with one session, in its default location.
    let opencode_db = home.join(".local/share/opencode/opencode.db");
    fs::create_dir_all(opencode_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(opencode_db.to_string_lossy().as_ref()).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE session (
                id TEXT PRIMARY KEY, project_id TEXT, title TEXT, directory TEXT,
                time_created INTEGER, time_updated INTEGER
             );
             CREATE TABLE message (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL,
                time_created INTEGER, time_updated INTEGER
             );
             CREATE TABLE part (
                id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                data TEXT NOT NULL, time_created INTEGER, time_updated INTEGER
             );",
        )
        .unwrap();
        let timestamp = 1_767_225_600_000_i64;
        conn.execute_compat(
            "INSERT INTO session VALUES ('ses-gh578', 'project', 'gh578', '/work', ?1, ?1)",
            params![timestamp],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message VALUES ('msg-gh578', 'ses-gh578', ?1, ?2, ?2)",
            params![
                json!({"role": "user", "time": {"created": timestamp}}).to_string(),
                timestamp
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part VALUES ('prt-gh578', 'msg-gh578', 'ses-gh578', ?1, ?2, ?2)",
            params![
                json!({"type": "text", "text": "cassgh578opencodereplay"}).to_string(),
                timestamp
            ],
        )
        .unwrap();
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    }
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            // The fixtures are seconds old. Inside the active-session window
            // watch-once treats them as still being written and keeps the debt.
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(60));
        cmd
    };
    let status = || -> Value {
        let output = cass().args(["status", "--json"]).output().unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("status: {error}: {output:?}"))
    };

    let full = cass()
        .args(["index", "--full", "--json", "--no-progress-events"])
        .output()
        .unwrap();
    assert!(full.status.success(), "initial full index: {full:?}");
    let claude_root = fs::canonicalize(&claude_root).unwrap();
    let opencode_db = fs::canonicalize(&opencode_db).unwrap();
    {
        // WatchLexicalReplayDebt serializes its fields in declaration order
        // (connector code, source id, path), and its key is the BLAKE3 hash
        // of exactly that value.
        let storage = FrankenStorage::open(&data.join("agent_search.db")).unwrap();
        for (connector, root) in [("cd", &claude_root), ("oc", &opencode_db)] {
            let value = format!(
                r#"{{"connector":"{connector}","source_id":"local","path":{}}}"#,
                serde_json::to_string(root).unwrap()
            );
            let key = format!(
                "watch_lexical_replay_v1:{}",
                blake3::hash(value.as_bytes()).to_hex()
            );
            storage
                .raw()
                .execute_compat(
                    "INSERT INTO meta(key, value) VALUES (?1, ?2)",
                    params![key.as_str(), value.as_str()],
                )
                .unwrap();
        }
        storage.close().unwrap();
    }
    let pending = status();
    assert_eq!(pending["pending"]["lexical_replay"], true, "{pending}");

    // Follow the list the way an agent does: run its first command that is
    // not a read-only probe, then read status again.
    let mut followed: Vec<String> = Vec::new();
    let mut settled = None;
    for _ in 0..4 {
        let state = status();
        if state["pending"]["lexical_replay"] == false {
            settled = Some(state);
            break;
        }
        let commands = state["recommended_commands"]
            .as_array()
            .unwrap_or_else(|| panic!("recommended_commands missing: {state}"));
        let next = commands
            .iter()
            .find(|command| command["safety"] != "read-only")
            .unwrap_or_else(|| panic!("no writing command to follow: {state}"));
        let line = next["command"].as_str().unwrap();
        let argv = shell_words::split(line).unwrap();
        assert_eq!(argv.first().map(String::as_str), Some("cass"), "{line}");
        let output = cass().args(&argv[1..]).output().unwrap();
        assert!(output.status.success(), "{line}: {output:?}");
        followed.push(next["id"].as_str().unwrap_or_default().to_string());
    }
    let settled = settled.unwrap_or_else(|| {
        panic!(
            "following recommended_commands must clear watch replay debt; \
             ran {followed:?} and it is still pending: {}",
            status()
        )
    });
    assert!(
        settled["recommended_commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|command| ![
                "finish-watch-replay-full",
                "replay-watch-root",
                "verify-watch-replay"
            ]
            .contains(&command["id"].as_str().unwrap_or_default())),
        "{settled}"
    );
    // A full scan acknowledges the OpenCode database's debt; the Claude
    // root needs a watch-once of that whole root.
    assert_eq!(
        followed,
        ["finish-watch-replay-full", "replay-watch-root"],
        "{settled}"
    );

    let roots = pending["pending"]["lexical_replay_roots"]
        .as_array()
        .unwrap_or_else(|| panic!("pending roots missing: {pending}"));
    let mut listed: Vec<(String, String, bool)> = roots
        .iter()
        .map(|root| {
            assert_eq!(root["source_id"], "local", "{root}");
            (
                root["connector"].as_str().unwrap().to_string(),
                root["path"].as_str().unwrap().to_string(),
                root["full_index_clears"].as_bool().unwrap(),
            )
        })
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        [
            (
                "claude".to_string(),
                claude_root.display().to_string(),
                false
            ),
            (
                "opencode".to_string(),
                opencode_db.display().to_string(),
                true
            ),
        ],
        "{pending}"
    );
    let commands = pending["recommended_commands"].as_array().unwrap();
    let ids: Vec<&str> = commands
        .iter()
        .map(|command| command["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "finish-watch-replay-full",
            "replay-watch-root",
            "verify-watch-replay"
        ],
        "{pending}"
    );
    assert!(
        shell_words::split(commands[1]["command"].as_str().unwrap())
            .unwrap()
            .windows(2)
            .any(|pair| pair[0] == "--watch-once" && Path::new(&pair[1]) == claude_root.as_path()),
        "{pending}"
    );
    assert_eq!(
        settled["pending"]["lexical_replay_roots"],
        Value::Null,
        "{settled}"
    );
}

#[test]
fn status_and_health_json_surface_ingest_quarantine_as_nonfatal_degraded() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let index_out = isolated_cass_cmd(test_home.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(
        index_out.status.success(),
        "cass index --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&index_out.stdout),
        String::from_utf8_lossy(&index_out.stderr)
    );

    write_ingest_quarantine_record(&data_dir);

    let status_out = isolated_cass_cmd(test_home.path())
        .args([
            "status",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass status --json");
    assert!(
        status_out.status.success(),
        "cass status --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_payload: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("status JSON");
    assert_eq!(status_payload["status"].as_str(), Some("healthy"));
    assert_eq!(status_payload["healthy"].as_bool(), Some(true));
    assert_eq!(status_payload["health_level"].as_str(), Some("degraded"));
    assert_eq!(
        status_payload["index"]["quarantined_conversations"].as_u64(),
        Some(1)
    );
    assert_eq!(
        status_payload["ingest_quarantine"]["quarantined_conversations"].as_u64(),
        Some(1)
    );
    assert!(
        status_payload["warnings"]
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty()),
        "status should expose a nonfatal ingest-quarantine warning: {status_payload}"
    );
    assert!(
        status_payload["recommended_action"]
            .as_str()
            .is_some_and(|action| action.contains("quarantine")),
        "status should recommend inspecting quarantine state: {status_payload}"
    );

    let health_out = isolated_cass_cmd(test_home.path())
        .args([
            "health",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass health --json");
    assert!(
        health_out.status.success(),
        "cass health --json should remain exit 0 for nonfatal ingest quarantine: stdout={} stderr={}",
        String::from_utf8_lossy(&health_out.stdout),
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health_payload: serde_json::Value =
        serde_json::from_slice(&health_out.stdout).expect("health JSON");
    assert_eq!(health_payload["status"].as_str(), Some("healthy"));
    assert_eq!(health_payload["healthy"].as_bool(), Some(true));
    assert_eq!(health_payload["health_level"].as_str(), Some("degraded"));
    assert_eq!(
        health_payload["ingest_quarantine"]["quarantined_conversations"].as_u64(),
        Some(1)
    );
    assert!(
        health_payload["warnings"]
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty()),
        "health should expose a nonfatal ingest-quarantine warning: {health_payload}"
    );
}

/// uojcg.3.3: health/status/triage and search --robot-meta must carry a
/// structured `search_completeness` verdict so agents can tell a *stale* index
/// (still complete) from one that *excludes known conversations* (quarantined).
#[test]
fn readiness_surfaces_report_degraded_search_completeness_when_quarantined() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let index_out = isolated_cass_cmd(test_home.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(
        index_out.status.success(),
        "cass index --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&index_out.stdout),
        String::from_utf8_lossy(&index_out.stderr)
    );

    write_ingest_quarantine_record(&data_dir);

    // The degraded (but searchable) verdict every readiness surface must agree on.
    let assert_degraded = |payload: &serde_json::Value, surface: &str| {
        let sc = &payload["search_completeness"];
        assert_eq!(
            sc["quarantine_status"].as_str(),
            Some("degraded"),
            "{surface} search_completeness should be degraded: {payload}"
        );
        assert_eq!(
            sc["quarantined_conversations"].as_u64(),
            Some(1),
            "{surface} should count the quarantined conversation: {payload}"
        );
        assert_eq!(
            sc["complete"].as_bool(),
            Some(false),
            "{surface} coverage is incomplete: {payload}"
        );
        assert_eq!(
            sc["can_search"].as_bool(),
            Some(true),
            "{surface} ordinary search still runs: {payload}"
        );
        assert_eq!(
            sc["coverage_suspect"].as_bool(),
            Some(false),
            "{surface} a single non-burst quarantine is not suspect: {payload}"
        );
        assert!(
            sc["next_command"]
                .as_str()
                .is_some_and(|cmd| cmd.contains("quarantine")),
            "{surface} should point at the quarantine inspect command: {payload}"
        );
    };

    for surface in ["status", "triage"] {
        let out = isolated_cass_cmd(test_home.path())
            .args([
                surface,
                "--data-dir",
                data_dir.to_str().expect("utf8"),
                "--json",
            ])
            .output()
            .expect("run cass readiness surface --json");
        assert!(
            out.status.success(),
            "cass {surface} --json failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse readiness surface JSON");
        assert_degraded(&payload, surface);
    }
    // triage must also surface the quarantine facts inside its readiness block.
    let triage_out = isolated_cass_cmd(test_home.path())
        .args([
            "triage",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass triage --json");
    let triage_payload: serde_json::Value =
        serde_json::from_slice(&triage_out.stdout).expect("triage JSON");
    assert_eq!(
        triage_payload["readiness"]["ingest_quarantine"]["quarantined_conversations"].as_u64(),
        Some(1),
        "triage readiness should now include ingest_quarantine: {triage_payload}"
    );

    // health (exit 0 for a single nonfatal quarantine) carries the same verdict.
    let health_out = isolated_cass_cmd(test_home.path())
        .args([
            "health",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass health --json");
    assert!(
        health_out.status.success(),
        "cass health --json should stay exit 0 for a single nonfatal quarantine: stdout={} stderr={}",
        String::from_utf8_lossy(&health_out.stdout),
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health_payload: serde_json::Value =
        serde_json::from_slice(&health_out.stdout).expect("health JSON");
    assert_degraded(&health_payload, "health");

    // search --robot-meta carries the compact verdict in its _meta header.
    let search_out = isolated_cass_cmd(test_home.path())
        .args([
            "search",
            "anything",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--robot",
            "--robot-meta",
        ])
        .output()
        .expect("run cass search --robot --robot-meta");
    let search_payload: serde_json::Value =
        serde_json::from_slice(&search_out.stdout).expect("search JSON");
    let search_meta = &search_payload["_meta"]["search_completeness"];
    assert_eq!(
        search_meta["quarantine_status"].as_str(),
        Some("degraded"),
        "search --robot-meta should carry the degraded completeness verdict: {search_payload}"
    );
    assert_eq!(search_meta["quarantined_conversations"].as_u64(), Some(1));
}

/// uojcg.3.3: with no quarantine, every readiness surface reports complete
/// coverage (`ok`), and search --robot-meta omits the verdict entirely so the
/// common payload is unchanged.
#[test]
fn readiness_surfaces_report_complete_search_coverage_without_quarantine() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let index_out = isolated_cass_cmd(test_home.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(index_out.status.success());

    for surface in ["status", "health", "triage"] {
        let out = isolated_cass_cmd(test_home.path())
            .args([
                surface,
                "--data-dir",
                data_dir.to_str().expect("utf8"),
                "--json",
            ])
            .output()
            .expect("run cass readiness surface --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse readiness surface JSON");
        let sc = &payload["search_completeness"];
        assert_eq!(
            sc["quarantine_status"].as_str(),
            Some("ok"),
            "{surface} should report complete coverage: {payload}"
        );
        assert_eq!(sc["complete"].as_bool(), Some(true), "{surface}: {payload}");
        assert_eq!(
            sc["quarantined_conversations"].as_u64(),
            Some(0),
            "{surface}: {payload}"
        );
    }

    // No quarantine => search --robot-meta omits the verdict (no new bytes).
    let search_out = isolated_cass_cmd(test_home.path())
        .args([
            "search",
            "anything",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--robot",
            "--robot-meta",
        ])
        .output()
        .expect("run cass search --robot --robot-meta");
    let search_payload: serde_json::Value =
        serde_json::from_slice(&search_out.stdout).expect("search JSON");
    assert!(
        search_payload["_meta"].get("search_completeness").is_none(),
        "search --robot-meta should omit search_completeness when nothing is quarantined: {search_payload}"
    );
}

/// uojcg.9.2/9.5: status/triage/doctor --json carry a root_cause attribution
/// (family/locus/confidence/evidence_refs/summary). On a clean, freshly-indexed
/// dir no signal implicates a family, so the attribution is the explicit
/// unknown/unknown record — the field is always present and well-shaped.
#[test]
fn status_triage_doctor_emit_root_cause_attribution() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let index_out = isolated_cass_cmd(test_home.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(index_out.status.success());

    let assert_root_cause = |rc: &serde_json::Value, surface: &str| {
        assert!(
            rc.get("schema_version")
                .and_then(serde_json::Value::as_u64)
                .is_some(),
            "{surface} root_cause needs schema_version: {rc}"
        );
        assert_eq!(
            rc["family"].as_str(),
            Some("unknown"),
            "{surface} clean dir => unknown family: {rc}"
        );
        assert_eq!(
            rc["confidence"].as_str(),
            Some("unknown"),
            "{surface} clean dir => unknown confidence: {rc}"
        );
        assert!(
            rc.get("locus")
                .and_then(serde_json::Value::as_str)
                .is_some()
        );
        assert!(
            rc.get("evidence_refs")
                .map(serde_json::Value::is_array)
                .unwrap_or(false)
        );
        assert!(
            rc.get("summary")
                .and_then(serde_json::Value::as_str)
                .is_some()
        );
    };

    for surface in ["status", "triage"] {
        let out = isolated_cass_cmd(test_home.path())
            .args([
                surface,
                "--data-dir",
                data_dir.to_str().expect("utf8"),
                "--json",
            ])
            .output()
            .expect("run cass readiness surface --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse readiness surface JSON");
        assert_root_cause(&payload["root_cause"], surface);
    }

    let doctor_out = isolated_cass_cmd(test_home.path())
        .args([
            "doctor",
            "check",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass doctor check --json");
    let doctor_payload: serde_json::Value =
        serde_json::from_slice(&doctor_out.stdout).expect("parse doctor JSON");
    assert_root_cause(&doctor_payload["root_cause"], "doctor");
}

#[test]
fn status_and_health_json_escalate_recent_ingest_quarantine_bursts() {
    let test_home = tempfile::Builder::new()
        .prefix("cass quarantine burst-")
        .disable_cleanup(true)
        .tempdir()
        .expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(test_home.path().join(".env"))
        .unwrap();
    let source = test_home
        .path()
        .join(".codex/sessions/2025/11/25/rollout-test.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        &source,
        include_str!("fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl"),
    )
    .unwrap();
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(test_home.path())
            .env("HOME", test_home.path())
            .env("USERPROFILE", test_home.path())
            .env("XDG_DATA_HOME", test_home.path().join(".local/share"))
            .env("XDG_CONFIG_HOME", test_home.path().join(".config"))
            .env("CODEX_HOME", test_home.path().join(".codex"))
            .env("CLAUDE_CONFIG_DIR", test_home.path().join(".claude"))
            .env("CASS_DATA_DIR", &data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("CASS_INGEST_QUARANTINE_CIRCUIT_LIMIT", "3")
            .env("CASS_INGEST_QUARANTINE_CIRCUIT_WINDOW_SECS", "3600")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(30));
        cmd
    };

    let index_out = cass()
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(
        index_out.status.success(),
        "cass index --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&index_out.stdout),
        String::from_utf8_lossy(&index_out.stderr)
    );

    let ready = cass().args(["triage", "--json"]).output().unwrap();
    assert!(ready.status.success(), "{ready:?}");
    let ready: serde_json::Value = serde_json::from_slice(&ready.stdout).unwrap();
    assert_eq!(ready["healthy"], true, "{ready}");
    assert_eq!(ready["readiness"]["index"]["fresh"], true, "{ready}");
    let search = cass()
        .args([
            "search",
            "soldier",
            "--json",
            "--mode",
            "lexical",
            "--fields",
            "content",
            "--no-maintenance",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert!(search.status.success(), "{search:?}");
    let search: serde_json::Value = serde_json::from_slice(&search.stdout).unwrap();
    assert!(
        search["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["content"]
                .as_str()
                .is_some_and(|text| text.contains("soldier"))),
        "{search}"
    );

    write_ingest_quarantine_records(&data_dir, 3);

    let status_out = cass()
        .args([
            "status",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .env("CASS_INGEST_QUARANTINE_CIRCUIT_LIMIT", "3")
        .output()
        .expect("run cass status --json");
    assert!(
        status_out.status.success(),
        "cass status --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_payload: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("status JSON");
    assert_eq!(status_payload["status"].as_str(), Some("unhealthy"));
    assert_eq!(status_payload["healthy"].as_bool(), Some(false));
    assert_eq!(status_payload["health_level"].as_str(), Some("critical"));
    assert_eq!(
        status_payload["ingest_quarantine"]["circuit_breaker_active"].as_bool(),
        Some(true)
    );

    let health_out = cass()
        .args([
            "health",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .env("CASS_INGEST_QUARANTINE_CIRCUIT_LIMIT", "3")
        .output()
        .expect("run cass health --json");
    assert!(
        !health_out.status.success(),
        "cass health --json should exit nonzero for critical ingest quarantine readiness: stdout={} stderr={}",
        String::from_utf8_lossy(&health_out.stdout),
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health_payload: serde_json::Value =
        serde_json::from_slice(&health_out.stdout).expect("health JSON");
    assert_eq!(health_payload["status"].as_str(), Some("unhealthy"));
    assert_eq!(health_payload["healthy"].as_bool(), Some(false));
    assert_eq!(health_payload["health_level"].as_str(), Some("critical"));
    assert!(
        health_payload["errors"]
            .as_array()
            .is_some_and(|errors| errors.iter().any(|err| err
                .as_str()
                .is_some_and(|msg| msg.contains("quarantine circuit breaker")))),
        "health should expose the circuit breaker as an error: {health_payload}"
    );

    // These records exercise persisted-policy consumption, not a real OOM.
    // Every readiness consumer must inspect them before proposing more writes.
    let assert_critical = |label: &str| {
        for surface in ["status", "health", "triage"] {
            let output = cass().args([surface, "--json"]).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if surface == "health" { 1 } else { 0 }),
                "{label} {surface}: {output:?}"
            );
            let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(payload["healthy"], false, "{label} {surface}: {payload}");
            assert_eq!(
                payload["search_completeness"]["coverage_suspect"], true,
                "{payload}"
            );
            let commands = payload["recommended_commands"].as_array().unwrap();
            assert_eq!(commands.len(), 1, "{label} {surface}: {payload}");
            assert_eq!(commands[0]["id"], "inspect-ingest-quarantine", "{payload}");
            assert_eq!(commands[0]["safety"], "read-only");
            assert_eq!(
                commands[0]["command"],
                format!(
                    "cass quarantine list --json --data-dir '{}'",
                    data_dir.display()
                )
            );
            assert!(
                !payload["recommended_action"]
                    .as_str()
                    .unwrap()
                    .contains("cass index --full"),
                "{payload}"
            );
            if surface == "triage" {
                assert_eq!(payload["next_command"], commands[0]["command"]);
            }
            let output = cass().args(["--color", "never", surface]).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if surface == "health" { 1 } else { 0 }),
                "{output:?}"
            );
            let human = String::from_utf8(output.stdout).unwrap();
            assert!(
                human.contains("cass quarantine list --json"),
                "{label} {surface}: {human}"
            );
            assert!(
                !human.contains("cass index --full"),
                "{label} {surface}: {human}"
            );
        }
    };
    assert_critical("ready");
    let listing = cass()
        .args([
            "quarantine",
            "list",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(listing.status.success(), "{listing:?}");
    let listing: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(listing["circuit_breaker_active"], true, "{listing}");
    assert_eq!(listing["entries"].as_array().unwrap().len(), 3, "{listing}");
    for limit in ["4", "0"] {
        for surface in ["status", "health", "triage"] {
            let output = cass()
                .env("CASS_INGEST_QUARANTINE_CIRCUIT_LIMIT", limit)
                .args([surface, "--json"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "limit={limit} {surface}: {output:?}"
            );
            let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                payload["healthy"], true,
                "limit={limit} {surface}: {payload}"
            );
            assert_eq!(
                payload["search_completeness"]["coverage_suspect"], false,
                "{payload}"
            );
        }
    }
    coding_agent_search::storage::sqlite::FrankenStorage::open(&data_dir.join("agent_search.db"))
        .unwrap()
        .set_last_scan_ts(1)
        .unwrap();
    let stale = cass().args(["status", "--json"]).output().unwrap();
    let stale: serde_json::Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(stale["index"]["fresh"], false, "{stale}");
    assert_critical("stale canonical epoch");
    let index_path = expected_index_dir(&data_dir);
    let retained = test_home.path().join("retained-real-index");
    fs::rename(&index_path, &retained).unwrap();
    assert_critical("missing index");
    // This marker deliberately selects the legacy-layout detection branch;
    // it is not proof of querying or rebuilding a historical Tantivy index.
    fs::create_dir_all(&index_path).unwrap();
    fs::write(index_path.join("meta.json"), b"{}").unwrap();
    let legacy = cass().args(["status", "--json"]).output().unwrap();
    let legacy: serde_json::Value = serde_json::from_slice(&legacy.stdout).unwrap();
    assert_eq!(legacy["index"]["engine_incompatible"], true, "{legacy}");
    assert_critical("legacy marker");
    fs::rename(&index_path, test_home.path().join("retained-legacy-marker")).unwrap();
    fs::rename(&retained, &index_path).unwrap();
}

#[test]
fn status_and_health_json_surface_remote_source_sync_summary_without_live_probe() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    write_remote_source_config(test_home.path());

    let status_out = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args([
            "status",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("XDG_DATA_HOME", test_home.path())
        .env("XDG_CONFIG_HOME", test_home.path())
        .env("HOME", test_home.path())
        .output()
        .expect("run cass status --json");
    assert!(
        status_out.status.success(),
        "cass status --json failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );

    let status_payload: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("status JSON");
    let status_remote = &status_payload["remote_source_sync"];
    assert_eq!(status_remote["checked"].as_bool(), Some(true));
    assert_eq!(status_remote["archive_checked"].as_bool(), Some(false));
    assert_eq!(
        status_remote["live_remote_probe_attempted"].as_bool(),
        Some(false)
    );
    assert_eq!(
        status_remote["remote_source_state"].as_str(),
        Some("local_mirror_gap")
    );
    assert_eq!(
        status_remote["sync_staleness"].as_str(),
        Some("never_synced")
    );
    assert_eq!(
        status_remote["local_mirror_state"].as_str(),
        Some("missing")
    );
    assert_eq!(
        status_remote["configured_remote_source_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        status_remote["recommended_action"].as_str(),
        Some("cass sources sync --all --json")
    );
    assert_eq!(
        status_payload["doctor_summary"]["remote_source_sync"]["remote_source_state"].as_str(),
        Some("local_mirror_gap")
    );

    let health_out = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args([
            "health",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("XDG_DATA_HOME", test_home.path())
        .env("XDG_CONFIG_HOME", test_home.path())
        .env("HOME", test_home.path())
        .output()
        .expect("run cass health --json");
    let health_payload: serde_json::Value =
        serde_json::from_slice(&health_out.stdout).expect("health JSON");
    assert_eq!(
        health_payload["remote_source_sync"]["remote_source_state"].as_str(),
        Some("local_mirror_gap")
    );
    assert_eq!(
        health_payload["remote_source_sync"]["source"].as_str(),
        Some("health-fast-local-config")
    );
    assert_eq!(
        health_payload["remote_source_sync"]["live_remote_probe_attempted"].as_bool(),
        Some(false)
    );
    assert_eq!(
        health_payload["doctor_summary"]["remote_source_sync"]["recommended_action"].as_str(),
        Some("cass sources sync --all --json")
    );
}

#[test]
fn status_json_surfaces_runtime_queue_and_byte_budget_headroom() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let _lock = seed_active_rebuild_runtime(&data_dir);

    let out = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args([
            "status",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
        ])
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE", "5")
        .env("XDG_DATA_HOME", test_home.path())
        .env("HOME", test_home.path())
        .output()
        .expect("run cass status --json");
    assert!(
        out.status.success(),
        "cass status --json failed: {:?}",
        out.status
    );

    let stdout = String::from_utf8(out.stdout).expect("utf8");
    let payload: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let runtime = &payload["rebuild"]["pipeline"]["runtime"];
    let rebuild_progress = &payload["rebuild_progress"];

    assert_eq!(runtime["queue_depth"].as_u64(), Some(3));
    assert_eq!(runtime["queue_capacity"].as_u64(), Some(5));
    assert_eq!(runtime["queue_headroom"].as_u64(), Some(2));
    assert_eq!(runtime["inflight_message_bytes"].as_u64(), Some(65_536));
    assert_eq!(
        runtime["max_message_bytes_in_flight"].as_u64(),
        Some(131_072)
    );
    assert_eq!(
        runtime["inflight_message_bytes_headroom"].as_u64(),
        Some(65_536)
    );
    assert_eq!(rebuild_progress["active"].as_bool(), Some(true));
    assert_eq!(
        rebuild_progress["processed_conversations"].as_u64(),
        Some(4)
    );
    assert_eq!(rebuild_progress["total_conversations"].as_u64(), Some(10));
    assert_eq!(
        rebuild_progress["remaining_conversations"].as_u64(),
        Some(6)
    );
    assert_eq!(rebuild_progress["completion_ratio"].as_f64(), Some(0.4));
    assert_eq!(rebuild_progress["queue_depth"].as_u64(), Some(3));
    assert_eq!(rebuild_progress["queue_capacity"].as_u64(), Some(5));
    assert_eq!(rebuild_progress["queue_headroom"].as_u64(), Some(2));
    assert_eq!(
        rebuild_progress["inflight_message_bytes"].as_u64(),
        Some(65_536)
    );
    assert_eq!(
        rebuild_progress["inflight_message_bytes_headroom"].as_u64(),
        Some(65_536)
    );
    assert_eq!(
        rebuild_progress["controller_mode"].as_str(),
        Some("pressure_limited")
    );
    assert_eq!(
        rebuild_progress["controller_reason"].as_str(),
        Some("queue_depth_3_reached_pipeline_capacity_3")
    );
}

#[test]
fn status_json_surfaces_quarantine_gc_summary() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let backups_dir = data_dir.join("backups");
    fs::create_dir_all(&backups_dir).expect("create backups dir");

    let failed_seed_root =
        backups_dir.join("agent_search.db.20260423T120000.12345.deadbeef.failed-baseline-seed.bak");
    fs::write(&failed_seed_root, b"seed-backup").expect("write failed seed bundle");
    fs::write(
        failed_seed_root.with_file_name(format!(
            "{}-wal",
            failed_seed_root
                .file_name()
                .and_then(|name| name.to_str())
                .expect("file name")
        )),
        b"seed-wal",
    )
    .expect("write failed seed wal");

    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"retained-live-segment-old")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"retained-live-segment-new")
        .expect("write newer retained publish backup");

    let generation_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined");
    write_quarantined_manifest(&generation_dir);
    fs::write(
        generation_dir.join("segment-a"),
        b"quarantined-generation-bytes",
    )
    .expect("write quarantined generation artifact");

    let out = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args([
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .env("XDG_DATA_HOME", test_home.path())
        .env("XDG_CONFIG_HOME", test_home.path())
        .env("HOME", test_home.path())
        .output()
        .expect("run cass status --json");
    assert!(
        out.status.success(),
        "cass status --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let quarantine = &payload["quarantine"];
    let summary = &quarantine["summary"];

    assert_eq!(summary["gc_eligible_asset_count"].as_u64(), Some(1));
    assert!(
        summary["gc_eligible_bytes"].as_u64().unwrap_or(0) > 0,
        "one retained publish backup should fall outside the retention cap"
    );
    assert_eq!(summary["inspection_required_asset_count"].as_u64(), Some(3));
    assert!(
        summary["inspection_required_bytes"].as_u64().unwrap_or(0) > 0,
        "failed seed bundles and quarantined lexical generation should remain inspection-only"
    );
    assert_eq!(
        summary["retained_publish_backup_retention_limit"].as_u64(),
        Some(1)
    );

    let failed_seed_entries = quarantine["failed_seed_bundle_files"]
        .as_array()
        .expect("status.quarantine must expose failed seed bundle entries");
    assert_eq!(
        failed_seed_entries.len(),
        2,
        "status.quarantine must preserve full failed seed bundle inventory, not only summary"
    );
    assert!(failed_seed_entries.iter().all(|entry| {
        entry["path"]
            .as_str()
            .is_some_and(|path| path.contains(".failed-baseline-seed.bak"))
            || entry["path"].as_str().is_some_and(|path| {
                path.contains(".failed-baseline-seed.bak-wal")
                    || path.ends_with(".failed-baseline-seed.bak-wal")
            })
    }));

    let retained_backups = quarantine["retained_publish_backups"]
        .as_array()
        .expect("status.quarantine must expose retained publish backups");
    assert_eq!(
        retained_backups.len(),
        2,
        "status.quarantine must preserve retained publish backup details"
    );
    assert!(
        retained_backups
            .iter()
            .any(|entry| entry["safe_to_gc"].as_bool() == Some(true)),
        "one retained publish backup should be GC-eligible outside the cap"
    );
    assert!(
        retained_backups
            .iter()
            .any(|entry| entry["safe_to_gc"].as_bool() == Some(false)),
        "one retained publish backup should remain protected by the cap"
    );

    let lexical_generations = quarantine["lexical_generations"]
        .as_array()
        .expect("status.quarantine must expose lexical generation inventory");
    assert_eq!(lexical_generations.len(), 1);
    assert_eq!(
        lexical_generations[0]["generation_id"].as_str(),
        Some("gen-quarantined")
    );
    assert_eq!(
        lexical_generations[0]["publish_state"].as_str(),
        Some("quarantined")
    );

    let inspection_artifacts = quarantine["quarantined_artifacts"]
        .as_array()
        .expect("status.quarantine must expose flattened quarantined artifacts");
    assert!(
        inspection_artifacts.iter().any(|entry| {
            entry["artifact_kind"].as_str() == Some("lexical_generation")
                && entry["generation_id"].as_str() == Some("gen-quarantined")
        }),
        "status.quarantine must include the quarantined lexical generation artifact"
    );
    assert!(
        inspection_artifacts.iter().any(|entry| {
            entry["artifact_kind"].as_str() == Some("lexical_shard")
                && entry["generation_id"].as_str() == Some("gen-quarantined")
                && entry["shard_id"].as_str() == Some("shard-a")
        }),
        "status.quarantine must include the quarantined shard artifact"
    );
}

#[test]
fn status_json_surfaces_lexical_generation_lifecycle_inventory() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let generation_root = index_path.parent().expect("index parent");

    write_generation_manifest(
        &generation_root.join("generation-current"),
        "gen-current",
        "validated",
        "published",
        "published",
        true,
        false,
    );
    write_generation_manifest(
        &generation_root.join("generation-staged"),
        "gen-staged",
        "built",
        "staged",
        "staged",
        false,
        true,
    );
    write_generation_manifest(
        &generation_root.join("generation-failed"),
        "gen-failed",
        "failed",
        "staged",
        "abandoned",
        false,
        true,
    );
    write_generation_manifest(
        &generation_root.join("generation-superseded"),
        "gen-superseded",
        "validated",
        "superseded",
        "published",
        false,
        true,
    );
    write_generation_manifest(
        &generation_root.join("generation-quarantined"),
        "gen-quarantined",
        "failed",
        "quarantined",
        "quarantined",
        false,
        false,
    );
    write_generation_manifest(
        &data_dir
            .join("synced-sessions")
            .join("remote-a")
            .join("generation-decoy-outside-index"),
        "gen-decoy-outside-index",
        "validated",
        "published",
        "published",
        false,
        false,
    );

    let out = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args([
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("XDG_DATA_HOME", test_home.path())
        .env("XDG_CONFIG_HOME", test_home.path())
        .env("HOME", test_home.path())
        .output()
        .expect("run cass status --json");
    assert!(
        out.status.success(),
        "cass status --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let summary = &payload["quarantine"]["summary"];

    assert_eq!(summary["lexical_generation_count"].as_u64(), Some(5));
    assert_eq!(
        summary["lexical_generation_publish_state_counts"]["published"].as_u64(),
        Some(1)
    );
    assert_eq!(
        summary["lexical_generation_publish_state_counts"]["staged"].as_u64(),
        Some(2)
    );
    assert_eq!(
        summary["lexical_generation_publish_state_counts"]["superseded"].as_u64(),
        Some(1)
    );
    assert_eq!(
        summary["lexical_generation_publish_state_counts"]["quarantined"].as_u64(),
        Some(1)
    );
    assert_eq!(
        summary["lexical_generation_build_state_counts"]["validated"].as_u64(),
        Some(2)
    );
    assert_eq!(
        summary["lexical_generation_build_state_counts"]["built"].as_u64(),
        Some(1)
    );
    assert_eq!(
        summary["lexical_generation_build_state_counts"]["failed"].as_u64(),
        Some(2)
    );
    assert_eq!(
        summary["lexical_quarantined_generation_count"].as_u64(),
        Some(1)
    );
}

/// WS-B.4a (q2vn9): `status --json` and `health --json` must expose the
/// archive's physical footprint from metadata alone, so an untruncated WAL is
/// visible without a shell. Positive observable: `database.wal_bytes` equals
/// the sidecar's actual length, including after the sidecar is grown (sparse,
/// so the test costs no disk). Planted negative: a data dir with no archive
/// reports `db_bytes` 0, `wal_bytes` 0 and `shm_present` false instead of
/// omitting the keys. No-claim: nothing here proves the values are cheap to
/// compute on a large archive; the observation surfaces read metadata only
/// by construction.
#[test]
fn status_and_health_report_archive_footprint_from_metadata() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let index_out = isolated_cass_cmd(test_home.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --json");
    assert!(
        index_out.status.success(),
        "cass index --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&index_out.stdout),
        String::from_utf8_lossy(&index_out.stderr)
    );

    let db_path = data_dir.join("agent_search.db");
    let wal_path = data_dir.join("agent_search.db-wal");
    let footprint = |surface: &str| -> serde_json::Value {
        let out = isolated_cass_cmd(test_home.path())
            .args([
                surface,
                "--data-dir",
                data_dir.to_str().expect("utf8"),
                "--json",
            ])
            .output()
            .unwrap_or_else(|err| panic!("run cass {surface} --json: {err}"));
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "{surface} json: {err}\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        // `status` carries the database block at the top level; `health`
        // nests the same state meta under `state`.
        if surface == "health" {
            payload["state"]["database"].clone()
        } else {
            payload["database"].clone()
        }
    };

    let db_len = fs::metadata(&db_path).expect("db metadata").len();
    let wal_len = fs::metadata(&wal_path).map_or(0, |meta| meta.len());
    for surface in ["status", "health"] {
        let database = footprint(surface);
        assert_eq!(
            database["db_bytes"].as_u64(),
            Some(db_len),
            "{surface}: {database}"
        );
        assert_eq!(
            database["wal_bytes"].as_u64(),
            Some(wal_len),
            "{surface}: {database}"
        );
        assert!(
            database["shm_present"].is_boolean(),
            "{surface}: {database}"
        );
    }

    // Grow the sidecar past anything the engine would leave behind; a sparse
    // tail of zeros is invalid WAL content the engine ignores, but it is the
    // size an operator would see with `ls -l`.
    let grown: u64 = 48 * 1024 * 1024;
    let wal = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&wal_path)
        .expect("open wal sidecar");
    wal.set_len(grown).expect("grow wal sidecar");
    drop(wal);
    let database = footprint("status");
    assert_eq!(database["wal_bytes"].as_u64(), Some(grown), "{database}");
    assert_eq!(
        fs::metadata(&wal_path).expect("wal metadata").len(),
        grown,
        "status must not checkpoint or truncate the sidecar"
    );

    // Planted negative: no archive at all still reports the keys, as zeros.
    let empty_dir = test_home.path().join("empty-data");
    fs::create_dir_all(&empty_dir).expect("create empty data dir");
    let out = isolated_cass_cmd(test_home.path())
        .args([
            "status",
            "--data-dir",
            empty_dir.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run cass status --json on an empty data dir");
    let payload: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("status json on empty data dir");
    assert_eq!(
        payload["database"]["exists"].as_bool(),
        Some(false),
        "{payload}"
    );
    assert_eq!(
        payload["database"]["db_bytes"].as_u64(),
        Some(0),
        "{payload}"
    );
    assert_eq!(
        payload["database"]["wal_bytes"].as_u64(),
        Some(0),
        "{payload}"
    );
    assert_eq!(
        payload["database"]["shm_present"].as_bool(),
        Some(false),
        "{payload}"
    );
}

/// GH #615: a reboot that renumbers the archive's mount (btrfs gives a
/// subvolume a new anonymous device number each time it is mounted) must not
/// make a verified lexical index incompatible. To cass, a remount is exactly a
/// saved device number that differs from the archive's current one, so the
/// test rewrites the saved number. A different birth time still means a
/// different archive and is still refused.
#[cfg(unix)]
#[test]
fn gh615_a_new_device_number_after_a_remount_keeps_the_lexical_index_ready() {
    use serde_json::Value;
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // Keep dotenv inside the private HOME.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .unwrap();
    let data = home.join("data");
    let source = home.join(".codex/sessions/2025/11/25/rollout-test.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(
        &source,
        include_str!("fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl"),
    )
    .unwrap();
    let cass = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_SEMANTIC_DOWNLOAD_POLICY", "opt_in")
            .env("FRANKENSEARCH_MODEL_DIR", "")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(Duration::from_secs(60));
        cmd
    };
    let indexed = cass()
        .args(["index", "--full", "--json", "--no-progress-events"])
        .output()
        .unwrap();
    assert!(indexed.status.success(), "{indexed:?}");
    let index_status = |label: &str| {
        let status = cass().args(["status", "--json"]).output().unwrap();
        assert!(status.status.success(), "{label}: {status:?}");
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        status["index"].clone()
    };
    let search = || {
        cass()
            .args([
                "search",
                "soldier",
                "--json",
                "--mode",
                "lexical",
                "--no-maintenance",
                "--no-daemon",
                "--limit",
                "3",
            ])
            .output()
            .unwrap()
    };
    let before = index_status("before");
    assert_eq!(before["status"], "ready", "{before}");
    assert!(search().status.success());

    // Rewrite the binding in both saved lexical states, as a reboot leaves it.
    let index = expected_index_dir(&data);
    let rewrite = |change: &dyn Fn(&mut Value)| {
        let mut rewritten = 0;
        for name in [
            ".lexical-rebuild-state.json",
            ".lexical-published-state.json",
        ] {
            let path = index.join(name);
            let Ok(bytes) = fs::read(&path) else { continue };
            let mut state: Value = serde_json::from_slice(&bytes).unwrap();
            change(&mut state["resume_binding"]["archive_identity"]);
            fs::write(&path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
            rewritten += 1;
        }
        assert!(
            rewritten > 0,
            "no saved lexical state under {}",
            index.display()
        );
    };
    let device = fs::metadata(data.join("agent_search.db")).unwrap().dev();
    let saved: Value =
        serde_json::from_slice(&fs::read(index.join(".lexical-rebuild-state.json")).unwrap())
            .unwrap();
    let identity = &saved["resume_binding"]["archive_identity"];
    assert_eq!(identity["device"], json!(device), "{saved}");
    let birth_time_recorded = identity["created_ns"].is_string();
    rewrite(&|identity| identity["device"] = json!(device + 18));

    let remounted = index_status("remounted");
    if !birth_time_recorded {
        // Without a birth time the inode alone could be reused by another
        // archive, so the device number stays part of the identity.
        eprintln!("GH615: this file system records no birth time; device stays strict");
        assert_eq!(remounted["status"], "incompatible", "{remounted}");
        return;
    }
    assert_eq!(remounted["status"], "ready", "{remounted}");
    assert_eq!(remounted["fresh"], before["fresh"], "{remounted}");
    let hits = search();
    assert!(hits.status.success(), "{hits:?}");
    let hits: Value = serde_json::from_slice(&hits.stdout).unwrap();
    assert!(
        !hits["hits"].as_array().unwrap().is_empty(),
        "remounted archive lost its lexical hits: {hits}"
    );

    // Another birth time is another file at the same path: still refused.
    rewrite(&|identity| identity["created_ns"] = json!("1"));
    let replaced = index_status("replaced");
    assert_eq!(replaced["status"], "incompatible", "{replaced}");
    let refused = search();
    assert_eq!(refused.status.code(), Some(5), "{refused:?}");
    let error: Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "maintenance-required", "{error}");
}
