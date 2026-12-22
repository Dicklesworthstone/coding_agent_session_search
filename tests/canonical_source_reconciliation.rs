//! GH #593: Migrated pre-0.12.0 archives whose current transcript projections
//! differ from archived canonical rows must:
//! 1. Stay fail-closed on ordinary `cass index` while reporting exact
//!    per-connector `deferred_reconciliation` counts + sample paths and
//!    honest `search_completeness.complete == false` in `cass status`, without
//!    triggering gratuitous full lexical rebuild loops on repeated unchanged runs.
//! 2. Reconcile cleanly in bulk via `cass index --full --reconcile-sources`
//!    (and per-source via `--watch-once <path> --reconcile-sources`), preserving
//!    conversation IDs and untouched healthy conversations, advancing connector
//!    watermarks, clearing status debt, and converging to exit 0 no-op runs.
//! 3. Keep negative controls fail-closed (ordinary runs still refuse to change
//!    archived messages; `--reconcile-sources` still refuses 0-byte truncated or
//!    partial active files without erasing canonical history).
#![cfg(unix)]

use coding_agent_search::franken_sync::compat::{ConnectionExt, ParamValue, RowExt};
use coding_agent_search::search::tantivy::expected_index_dir;
use coding_agent_search::storage::sqlite::SqliteStorage;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn cass(home: &Path) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", "/usr/bin:/bin")
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CASS_DATA_DIR", home.join("data"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_STREAMING_INDEX", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .timeout(Duration::from_secs(240))
        .args(["--color", "never"]);
    command
}

fn age_hours(path: &Path, hours: u64) {
    fs::File::open(path)
        .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(hours * 3_600)))
        .expect("set mtime");
}

fn write_claude(path: &Path, session_id: &str, messages: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = String::new();
    for (idx, text) in messages.iter().enumerate() {
        let role = if idx % 2 == 0 { "user" } else { "assistant" };
        let rec = json!({
            "type": role,
            "sessionId": session_id,
            "uuid": format!("{session_id}-{idx}"),
            "timestamp": format!("2026-08-01T10:00:{:02}Z", idx + 1),
            "cwd": "/work/migrated-claude",
            "message": {"role": role, "content": text},
        });
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    fs::write(path, out).unwrap();
    age_hours(path, 3);
}

fn write_codex(path: &Path, session_id: &str, messages: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = String::new();
    out.push_str(
        &json!({
            "timestamp": "2026-08-01T10:00:00Z",
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": "/work/migrated-codex"}
        })
        .to_string(),
    );
    out.push('\n');
    for (idx, text) in messages.iter().enumerate() {
        let rec = json!({
            "timestamp": format!("2026-08-01T10:00:{:02}Z", idx + 1),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": text}]
            }
        });
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    fs::write(path, out).unwrap();
    age_hours(path, 3);
}

fn write_pi_family(path: &Path, sid: &str, cwd: &str, messages: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = String::new();
    out.push_str(
        &json!({
            "type": "session",
            "version": 3,
            "id": sid,
            "timestamp": "2026-08-01T10:00:00.000Z",
            "cwd": cwd,
        })
        .to_string(),
    );
    out.push('\n');
    let mut prev = "model-0".to_string();
    out.push_str(
        &json!({
            "type": "model_change",
            "id": prev,
            "parentId": Value::Null,
            "timestamp": "2026-08-01T10:00:00.000Z",
            "model": "synthetic/model",
        })
        .to_string(),
    );
    out.push('\n');
    for (idx, text) in messages.iter().enumerate() {
        let cur = format!("msg-{idx}");
        let rec = json!({
            "type": "message",
            "id": cur,
            "parentId": prev,
            "timestamp": format!("2026-08-01T10:00:{:02}.000Z", idx + 1),
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": text}],
                "timestamp": 1_754_042_401_000_i64 + (idx as i64) * 1_000,
            }
        });
        out.push_str(&rec.to_string());
        out.push('\n');
        prev = cur;
    }
    fs::write(path, out).unwrap();
    age_hours(path, 3);
}

fn search(home: &Path, token: &str) -> Vec<Value> {
    let output = cass(home)
        .args(["search", token, "--json", "--limit", "10"])
        .output()
        .expect("search");
    assert!(
        output.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("json");
    parsed["hits"].as_array().cloned().unwrap_or_default()
}

fn search_hits(home: &Path, token: &str) -> usize {
    search(home, token).len()
}

/// Hits on messages that hold `token` themselves. A search also matches
/// titles, and a session's title is its first prompt, so a word of that prompt
/// finds the session's other messages too.
fn message_hits(home: &Path, token: &str) -> usize {
    search(home, token)
        .iter()
        .filter(|hit| {
            hit["content"]
                .as_str()
                .is_some_and(|content| content.contains(token))
        })
        .count()
}

fn find_connector<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["indexing_stats"]["connectors"]
        .as_array()
        .expect("connectors array")
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("connector {name} missing in {report}"))
}

#[test]
fn gh593_migrated_archive_defers_with_diagnostics_avoids_rebuild_loop_and_reconciles_in_bulk() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    let data_dir = home.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    // Create 5 transcripts on disk: 4 whose 0.12.0 parser projections differ
    // from legacy pre-0.12.0 canonical rows (both ProjectionMismatch and
    // HistoryBeyondPrefix across Claude, Codex, OMP, Pi), plus 1 healthy
    // untouched Claude transcript that should never be re-segmented.
    let claude_drift = home.join(".claude/projects/migrated/session-drift.jsonl");
    let claude_healthy = home.join(".claude/projects/migrated/session-healthy.jsonl");
    let codex_shorter = home.join(".codex/sessions/2026/08/01/rollout-shorter.jsonl");
    let omp_drift = home.join(".omp/agent/sessions/--work-omp--/2026-08-01_omp-drift.jsonl");
    let pi_drift = home.join(".pi/agent/sessions/--work-pi--/2026-08-01_pi-drift.jsonl");

    write_claude(
        &claude_drift,
        "claude-drift-593",
        &["gh593_claude_current_turn0", "gh593_claude_current_turn1"],
    );
    write_claude(
        &claude_healthy,
        "claude-healthy-593",
        &["gh593_claude_healthy_turn0"],
    );
    write_codex(
        &codex_shorter,
        "codex-shorter-593",
        &["gh593_codex_current_turn0"],
    );
    write_pi_family(
        &omp_drift,
        "omp-drift-593",
        "/work/omp",
        &["gh593_omp_current_turn0", "gh593_omp_current_turn1"],
    );
    write_pi_family(
        &pi_drift,
        "pi-drift-593",
        "/work/pi",
        &["gh593_pi_current_turn0", "gh593_pi_current_turn1"],
    );

    // Seed an initial archive via normal `cass index` so the healthy file and
    // lexical generation start completely valid, then mutate the 4 target
    // conversations in SQLite (clearing prefix markers + source ledger) to
    // replicate a pre-0.12.0 migrated archive accurately.
    let init = cass(home)
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("initial index");
    assert!(
        init.status.success(),
        "initial index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    let (healthy_msg_ids_before, drifted_conv_ids): (Vec<i64>, Vec<(String, i64)>) = {
        let storage = SqliteStorage::open(&db_path).expect("open db");
        let healthy_path = claude_healthy.display().to_string();
        let healthy_ids: Vec<i64> = storage
            .raw()
            .query_map_collect(
                "SELECT m.id FROM messages m
                 JOIN conversations c ON c.id = m.conversation_id
                 WHERE c.source_path = ?1
                 ORDER BY m.idx",
                &[ParamValue::from(healthy_path.as_str())],
                |row| row.get_typed(0),
            )
            .expect("healthy message ids");
        assert!(
            !healthy_ids.is_empty(),
            "healthy claude conversation must be indexed before mutation"
        );

        // Replace the 4 conversations with pre-0.12.0 legacy rows (no prefix
        // requirement metadata, drifted/extra legacy messages) and remove
        // their source-ledger entries so 0.12.0 must re-read them.
        let targets: [(&str, &Path); 4] = [
            ("claude", &claude_drift),
            ("codex", &codex_shorter),
            ("omp", &omp_drift),
            ("pi_agent", &pi_drift),
        ];
        let mut drifted_ids = Vec::new();
        for (label, path) in targets {
            let path_str = path.display().to_string();
            let conv_id: i64 = storage
                .raw()
                .query_row_map(
                    "SELECT id FROM conversations WHERE source_path = ?1",
                    &[ParamValue::from(path_str.as_str())],
                    |row| row.get_typed(0),
                )
                .unwrap_or_else(|err| {
                    let all_rows: Vec<(String, Option<String>)> = storage
                        .raw()
                        .query_map_collect(
                            "SELECT source_path, external_id FROM conversations ORDER BY id",
                            &[],
                            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
                        )
                        .unwrap_or_default();
                    panic!("find seeded conv for {label} ({path_str}): {err}; rows={all_rows:?}")
                });
            drifted_ids.push((path_str, conv_id));
            storage
                .raw()
                .execute_compat(
                    "UPDATE conversations SET metadata_json = '{}', metadata_bin = NULL WHERE id = ?1",
                    &[ParamValue::from(conv_id)],
                )
                .expect("clear prefix metadata");
            if label == "codex" {
                // Pre-0.12.0 archive had an extra message at idx 1 -> HistoryBeyondPrefix.
                storage
                    .raw()
                    .execute_compat(
                        "INSERT INTO messages(conversation_id, idx, role, created_at, content)
                         VALUES(?1, 1, 'user', 1754042402000, 'gh593_codex_legacy_extra_turn1')",
                        &[ParamValue::from(conv_id)],
                    )
                    .expect("insert extra codex message");
            } else {
                // Pre-0.12.0 archive had different idx 0 projection -> ProjectionMismatch(0).
                let legacy_text = format!("gh593_legacy_before_{label}");
                storage
                    .raw()
                    .execute_compat(
                        "UPDATE messages SET content = ?1 WHERE conversation_id = ?2 AND idx = 0",
                        &[
                            ParamValue::from(legacy_text.as_str()),
                            ParamValue::from(conv_id),
                        ],
                    )
                    .expect("update legacy content");
            }
        }
        // Clear source ledger + connector watermarks to simulate first post-migration pass.
        storage
            .raw()
            .execute_compat(
                "DELETE FROM meta WHERE key LIKE 'source_ingest_v1:%' OR key LIKE 'last_scan_ts%'",
                &[],
            )
            .expect("clear ledger");

        drifted_ids.sort();
        (healthy_ids, drifted_ids)
    };
    assert_eq!(drifted_conv_ids.len(), 4);

    // Refresh lexical checkpoint from the seeded legacy DB so subsequent
    // ordinary runs start from a matching completed lexical checkpoint.
    let rebuild_legacy = cass(home)
        .args(["index", "--force-rebuild", "--json", "--no-progress-events"])
        .output()
        .expect("rebuild legacy lexical");
    assert!(rebuild_legacy.status.success());

    // Step 1: Ordinary `cass index --json` (twice, unchanged) MUST:
    // - exit 9 with actionable `--reconcile-sources` hint,
    // - report exact per-connector `deferred_reconciliation` counts + samples,
    // - NOT set `lexical_update_deferred: true` (no full lexical rebuild loop!).
    let index_dir = expected_index_dir(&data_dir);
    let checkpoint_path = index_dir.join(".lexical-rebuild-state.json");
    let manifest_path = index_dir.join("MANIFEST");
    let checkpoint_before: Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).expect("read lexical checkpoint"))
            .expect("parse checkpoint before");
    let manifest_before = fs::read(&manifest_path).expect("read lexical MANIFEST before");
    let manifest_mtime_before = fs::metadata(&manifest_path)
        .expect("stat lexical MANIFEST before")
        .modified()
        .expect("manifest mtime before");
    for run in 1..=2 {
        let output = cass(home)
            .args(["index", "--json", "--no-progress-events"])
            .output()
            .expect("ordinary index");
        assert_eq!(
            output.status.code(),
            Some(9),
            "run {run}: ordinary index must fail closed on deferred sources: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).expect("parse json");
        assert_eq!(report["success"], false, "{report}");
        assert_eq!(report["deferred_reconciliation_sources"], 4, "{report}");
        assert_eq!(
            report["indexing_stats"]["deferred_reconciliation_sources"], 4,
            "{report}"
        );
        assert_eq!(
            report["indexing_stats"]["lexical_update_deferred"], false,
            "run {run}: canonical refusals without lexical mutation must not force lexical rebuilds: {report}"
        );
        assert!(
            report["hint"]
                .as_str()
                .is_some_and(|h| h.contains("--reconcile-sources")),
            "run {run}: missing bulk reconciliation hint: {report}"
        );
        for (connector, expected_path) in [
            ("claude", &claude_drift),
            ("codex", &codex_shorter),
            ("omp", &omp_drift),
            ("pi_agent", &pi_drift),
        ] {
            let entry = find_connector(&report, connector);
            assert_eq!(
                entry["deferred_reconciliation"], 1,
                "run {run} connector={connector}: {entry}"
            );
            let sample = entry["deferred_reconciliation_sample"]
                .as_array()
                .expect("sample array");
            assert_eq!(sample.len(), 1, "{entry}");
            assert_eq!(
                Path::new(sample[0].as_str().unwrap()),
                expected_path.as_path(),
                "{entry}"
            );
        }
        let checkpoint_bytes = fs::read(&checkpoint_path).expect("checkpoint after refusal");
        let checkpoint_after: Value =
            serde_json::from_slice(&checkpoint_bytes).expect("parse checkpoint after");
        assert_eq!(
            checkpoint_after["completed"], true,
            "run {run}: lexical checkpoint must remain completed: {checkpoint_after}"
        );
        assert!(
            checkpoint_after["pending"].is_null(),
            "run {run}: lexical checkpoint must not mark pending rebuild: {checkpoint_after}"
        );
        assert_eq!(
            checkpoint_after["indexed_docs"], checkpoint_before["indexed_docs"],
            "run {run}: indexed doc count must stay unchanged on mutation-free refusal"
        );
        assert_eq!(
            checkpoint_after["committed_meta_fingerprint"],
            checkpoint_before["committed_meta_fingerprint"],
            "run {run}: committed meta fingerprint must stay unchanged"
        );
        assert_eq!(
            fs::read(&manifest_path).expect("manifest after refusal"),
            manifest_before,
            "run {run}: lexical MANIFEST must not be rewritten on mutation-free refusal"
        );
        assert_eq!(
            fs::metadata(&manifest_path)
                .expect("stat manifest after refusal")
                .modified()
                .expect("manifest mtime after"),
            manifest_mtime_before,
            "run {run}: lexical MANIFEST mtime must stay unchanged (no lexical rebuild)"
        );
    }

    // Step 2: `cass status --json` must honestly report incomplete search
    // coverage (`search_completeness.complete == false`) and expose
    // `index.canonical_reconciliation_deferred`.
    let status_before_out = cass(home)
        .args(["status", "--json"])
        .output()
        .expect("status before");
    let status_before: Value =
        serde_json::from_slice(&status_before_out.stdout).expect("status json");
    assert_eq!(
        status_before["search_completeness"]["complete"], false,
        "{status_before}"
    );
    assert_eq!(
        status_before["index"]["canonical_reconciliation_deferred"]["total_sources"], 4,
        "{status_before}"
    );

    // A preview must leave both the DB and any uncheckpointed receipts or
    // watermarks in the WAL alone. Check the lexical checkpoint as well.
    let fingerprints = || {
        [
            db_path.clone(),
            data_dir.join("agent_search.db-wal"),
            checkpoint_path.clone(),
            manifest_path.clone(),
        ]
        .map(|path| match fs::read(&path) {
            Ok(bytes) => Some(blake3::hash(&bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => panic!("read {}: {err}", path.display()),
        })
    };
    let before = fingerprints();
    assert!(before[0].is_some());
    let (code, preview) = index_json(home, &["--full", "--reconcile-sources", "--dry-run"]);
    assert_eq!(code, Some(0), "{preview}");
    assert_eq!(fingerprints(), before);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["would_reconcile_sources"], 4);
    let sources = preview["sources"].as_array().expect("preview sources");
    assert_eq!(sources.len(), 4, "healthy source must be absent: {preview}");
    for (path, connector, parsed) in [
        (&claude_drift, "claude_code", 2),
        (&codex_shorter, "codex", 1),
        (&omp_drift, "omp", 2),
        (&pi_drift, "pi_agent", 2),
    ] {
        let entry = sources
            .iter()
            .find(|row| row["source_path"] == path.to_str().unwrap())
            .unwrap_or_else(|| panic!("missing {connector} in {preview}"));
        assert_eq!(entry["connector"], connector);
        assert_eq!(entry["archived_rows"], 2);
        assert_eq!(entry["parsed_rows"], parsed);
        assert_eq!(entry["unmatched_archived_messages"], 1);
        assert_eq!(entry["proof_kind"], "stable_prefix");
        assert_eq!(entry["would_reconcile"], true);
    }
    let (code, selected) = index_json(
        home,
        &[
            "--watch-once",
            codex_shorter.to_str().unwrap(),
            "--reconcile-sources",
            "--dry-run",
        ],
    );
    assert_eq!(code, Some(0), "{selected}");
    assert_eq!(fingerprints(), before);
    assert_eq!(selected["sources"].as_array().unwrap().len(), 1);
    assert_eq!(selected["sources"][0]["connector"], "codex");
    assert!(sources.contains(&selected["sources"][0]));

    // Step 3: Run ONE bulk reconciliation command (`cass index --full --reconcile-sources --json`).
    let reconciled_out = cass(home)
        .args([
            "index",
            "--full",
            "--reconcile-sources",
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("bulk reconcile");
    assert!(
        reconciled_out.status.success(),
        "bulk reconcile failed: code={:?} stdout={} stderr={}",
        reconciled_out.status.code(),
        String::from_utf8_lossy(&reconciled_out.stdout),
        String::from_utf8_lossy(&reconciled_out.stderr)
    );
    let reconciled: Value = serde_json::from_slice(&reconciled_out.stdout).expect("reconcile json");
    assert_eq!(reconciled["success"], true, "{reconciled}");
    assert_eq!(
        reconciled["indexing_stats"]["scan_had_errors"], false,
        "{reconciled}"
    );
    assert_eq!(
        reconciled["indexing_stats"]["reconciled_sources"], 4,
        "{reconciled}"
    );
    assert_eq!(
        preview["would_reconcile_sources"],
        reconciled["indexing_stats"]["reconciled_sources"]
    );
    let (code, clean) = index_json(home, &["--full", "--reconcile-sources", "--dry-run"]);
    assert_eq!(code, Some(0), "{clean}");
    assert_eq!(clean["sources"], json!([]), "{clean}");
    assert!(
        reconciled["indexing_stats"]
            .get("deferred_reconciliation_sources")
            .is_none(),
        "{reconciled}"
    );

    // Verify conversation IDs were preserved AND the untouched healthy
    // conversation kept its exact original message IDs (not re-segmented!).
    {
        let storage = SqliteStorage::open_readonly(&db_path).expect("open ro");
        let healthy_path = claude_healthy.display().to_string();
        for source in sources {
            let id = source["conversation_id"].as_i64().unwrap();
            let actual = storage.fetch_messages(id).expect("reconciled messages");
            assert_eq!(source["parsed_rows"], actual.len(), "{source}");
        }
        let healthy_ids_after: Vec<i64> = storage
            .raw()
            .query_map_collect(
                "SELECT m.id FROM messages m
                 JOIN conversations c ON c.id = m.conversation_id
                 WHERE c.source_path = ?1
                 ORDER BY m.idx",
                &[ParamValue::from(healthy_path.as_str())],
                |row| row.get_typed(0),
            )
            .expect("healthy ids after");
        assert_eq!(
            healthy_ids_after, healthy_msg_ids_before,
            "already-matching healthy conversation must not be re-segmented"
        );
        let mut drifted_ids_after: Vec<(String, i64)> = drifted_conv_ids
            .iter()
            .map(|(path_str, _)| {
                let id: i64 = storage
                    .raw()
                    .query_row_map(
                        "SELECT id FROM conversations WHERE source_path = ?1",
                        &[ParamValue::from(path_str.as_str())],
                        |row| row.get_typed(0),
                    )
                    .expect("drifted id after");
                (path_str.clone(), id)
            })
            .collect();
        drifted_ids_after.sort();
        assert_eq!(
            drifted_ids_after, drifted_conv_ids,
            "reconciled conversations must preserve their canonical conversation IDs"
        );
    }

    // Current content from all 4 providers is searchable; legacy stale text is gone.
    for token in [
        "gh593_claude_current_turn0",
        "gh593_claude_healthy_turn0",
        "gh593_codex_current_turn0",
        "gh593_omp_current_turn0",
        "gh593_pi_current_turn0",
    ] {
        assert!(
            search_hits(home, token) >= 1,
            "missing reconciled token {token}"
        );
    }
    assert_eq!(search_hits(home, "gh593_codex_legacy_extra_turn1"), 0);
    assert_eq!(search_hits(home, "gh593_legacy_before_claude"), 0);

    // Step 4: Follow-up ordinary `cass index` AND `cass index --full` with no
    // changes exit 0 with zero deferrals and zero lexical rebuilds.
    for args in [
        vec!["index", "--json", "--no-progress-events"],
        vec!["index", "--full", "--json", "--no-progress-events"],
    ] {
        let out = cass(home).args(&args).output().expect("followup index");
        assert!(
            out.status.success(),
            "followup {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).expect("followup json");
        assert_eq!(report["success"], true, "{report}");
        assert_eq!(
            report["indexing_stats"]["lexical_update_deferred"], false,
            "{report}"
        );
        assert!(
            report["indexing_stats"]
                .get("deferred_reconciliation_sources")
                .is_none(),
            "{report}"
        );
    }

    // Step 5: `cass status --json` now reports `search_completeness.complete == true`
    // and omits `canonical_reconciliation_deferred`.
    let status_after_out = cass(home)
        .args(["status", "--json"])
        .output()
        .expect("status after");
    let status_after: Value =
        serde_json::from_slice(&status_after_out.stdout).expect("status json");
    assert_eq!(
        status_after["search_completeness"]["complete"], true,
        "{status_after}"
    );
    assert!(
        status_after["index"]
            .get("canonical_reconciliation_deferred")
            .is_none(),
        "{status_after}"
    );
}

#[test]
fn gh593_watch_once_reconcile_and_negative_controls_fail_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();

    let codex_path = home.join(".codex/sessions/2026/08/01/rollout-watch-reconcile.jsonl");
    write_codex(
        &codex_path,
        "codex-watch-593",
        &["gh593_watch_original_turn0", "gh593_watch_original_turn1"],
    );

    let init = cass(home)
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("init");
    assert!(init.status.success());
    assert!(search_hits(home, "gh593_watch_original_turn0") >= 1);

    // Rewrite the file in place (complete, inactive).
    write_codex(
        &codex_path,
        "codex-watch-593",
        &["gh593_watch_revised_turn0"],
    );

    // Negative control 1: ordinary `cass index` (without `--reconcile-sources`)
    // MUST still fail closed with exit 9 and preserve the original history!
    let ordinary = cass(home)
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("ordinary after rewrite");
    assert_eq!(
        ordinary.status.code(),
        Some(9),
        "ordinary index must refuse rewritten transcript: stdout={} stderr={}",
        String::from_utf8_lossy(&ordinary.stdout),
        String::from_utf8_lossy(&ordinary.stderr)
    );
    assert!(search_hits(home, "gh593_watch_original_turn0") >= 1);
    assert_eq!(search_hits(home, "gh593_watch_revised_turn0"), 0);

    // Single-source `--watch-once <path> --reconcile-sources` reconciles the
    // revised source cleanly (even with a stale source_ingest_ledger receipt!).
    let watch_rec = cass(home)
        .args([
            "index",
            "--watch-once",
            &codex_path.display().to_string(),
            "--reconcile-sources",
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("watch-once reconcile");
    assert!(
        watch_rec.status.success(),
        "watch-once reconcile failed: stdout={} stderr={}",
        String::from_utf8_lossy(&watch_rec.stdout),
        String::from_utf8_lossy(&watch_rec.stderr)
    );
    assert!(search_hits(home, "gh593_watch_revised_turn0") >= 1);
    assert_eq!(search_hits(home, "gh593_watch_original_turn0"), 0);

    // Negative control 2: truncating the source to 0 bytes MUST fail closed
    // even when `--reconcile-sources` is explicitly passed, preserving the
    // canonical history intact!
    fs::write(&codex_path, "").unwrap();
    age_hours(&codex_path, 3);
    let empty_rec = cass(home)
        .args([
            "index",
            "--full",
            "--reconcile-sources",
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("empty truncate reconcile");
    assert_eq!(
        empty_rec.status.code(),
        Some(9),
        "0-byte truncated file must fail closed even under --reconcile-sources: stdout={} stderr={}",
        String::from_utf8_lossy(&empty_rec.stdout),
        String::from_utf8_lossy(&empty_rec.stderr)
    );
    assert!(
        search_hits(home, "gh593_watch_revised_turn0") >= 1,
        "0-byte truncation must never erase canonical history"
    );

    // Negative control 3: a freshly written partial/unterminated file (within
    // the recent-write window) MUST NOT reconcile even under `--reconcile-sources`!
    let mut partial = fs::read_to_string(PathBuf::from(&codex_path)).unwrap();
    assert!(partial.is_empty());
    partial.push_str(
        &json!({
            "timestamp": "2026-08-01T10:00:00Z",
            "type": "session_meta",
            "payload": {"id": "codex-watch-593", "cwd": "/work/migrated-codex"}
        })
        .to_string(),
    );
    partial.push('\n');
    partial.push_str(
        &json!({
            "timestamp": "2026-08-01T10:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "gh593_active_partial_turn0"}]
            }
        })
        .to_string(),
    );
    partial.push('\n');
    // Unterminated trailing line + current mtime => partial capture!
    partial.push_str("{\"timestamp\":\"2026-08-01T10:00:02Z\",\"type\":\"response_item\"");
    fs::write(&codex_path, partial).unwrap();

    let partial_rec = cass(home)
        .args([
            "index",
            "--full",
            "--reconcile-sources",
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("partial reconcile");
    assert_eq!(
        partial_rec.status.code(),
        Some(9),
        "active partial capture must fail closed even under --reconcile-sources: stdout={} stderr={}",
        String::from_utf8_lossy(&partial_rec.stdout),
        String::from_utf8_lossy(&partial_rec.stderr)
    );
    assert!(
        search_hits(home, "gh593_watch_revised_turn0") >= 1,
        "partial capture must preserve prior canonical history"
    );
    assert_eq!(search_hits(home, "gh593_active_partial_turn0"), 0);
}

/// The preview tells a message that follows a changed redaction policy from
/// one that the current file no longer has (GH #622).
#[test]
fn gh622_preview_does_not_count_messages_that_differ_only_by_an_older_mask() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let path = home.join(".codex/sessions/2026/08/01/rollout-masked.jsonl");
    let sid = "codex-masked-622";
    write_codex(&path, sid, &["was hidden", "kept", "old text"]);
    let (code, initial) = index_json(home, &[]);
    assert_eq!(code, Some(0), "{initial}");
    let storage = SqliteStorage::open(&home.join("data/agent_search.db")).unwrap();
    let hidden = storage
        .raw()
        .execute("UPDATE messages SET content = '[REDACTED]' WHERE content = 'was hidden'")
        .unwrap();
    assert_eq!(hidden, 1);
    drop(storage);

    write_codex(&path, sid, &["was hidden", "kept", "new text"]);
    let args = ["--full", "--reconcile-sources", "--dry-run"];
    let (code, preview) = index_json(home, &args);
    assert_eq!(code, Some(0), "{preview}");
    let row = &preview["sources"][0];
    assert_eq!(row["archived_rows"], 3, "{preview}");
    assert_eq!(row["unmatched_archived_messages"], 1, "{preview}");
    assert_eq!(row["would_reconcile"], true);
}

#[test]
fn gh593_preview_counts_shifted_duplicates_and_compressed_rollouts_reconcile() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let path = home.join(".codex/sessions/2026/08/01/rollout-preview.jsonl");
    let sid = "codex-preview-593";
    write_codex(&path, sid, &["old text", "repeat", "shifted", "repeat"]);
    let (code, initial) = index_json(home, &[]);
    assert_eq!(code, Some(0), "{initial}");

    write_codex(&path, sid, &["shifted", "repeat"]);
    let args = ["--full", "--reconcile-sources", "--dry-run"];
    let (code, preview) = index_json(home, &args);
    assert_eq!(code, Some(0), "{preview}");
    let row = &preview["sources"][0];
    assert_eq!(row["archived_rows"], 4, "{preview}");
    assert_eq!(row["parsed_rows"], 2);
    assert_eq!(row["unmatched_archived_messages"], 2);
    assert_eq!(row["would_reconcile"], true);
    assert!(!preview.to_string().contains("old text"));
    assert!(!preview.to_string().contains("shifted"));

    let packed = path.with_extension("jsonl.zst");
    let compressed = zstd::bulk::compress(&fs::read(&path).unwrap(), 3).unwrap();
    fs::write(&packed, compressed).unwrap();
    age_hours(&packed, 3);
    fs::rename(&path, home.join("retained-original")).unwrap();
    let (code, preview) = index_json(home, &args);
    assert_eq!(code, Some(0), "{preview}");
    let row = &preview["sources"][0];
    assert_eq!(row["source_path"], packed.to_str().unwrap(), "{preview}");
    assert_eq!(row["proof_kind"], "codex_compressed_rollout");
    assert_eq!(row["unmatched_archived_messages"], 2);
    assert_eq!(row["would_reconcile"], true);
    assert_eq!(preview["would_reconcile_sources"], 1);

    // Without the flag the archive keeps all four messages.
    let (code, refused) = index_json(home, &["--full"]);
    assert_eq!(code, Some(9), "{refused}");
    assert_eq!(claude_rows(home, &path), (1, 4));

    let (code, applied) = index_json(home, &["--full", "--reconcile-sources"]);
    assert_eq!(code, Some(0), "{applied}");
    assert_eq!(find_connector(&applied, "codex")["reconciled_sources"], 1);
    assert_eq!(claude_rows(home, &path), (0, 0));
    assert_eq!(claude_rows(home, &packed), (1, 2));
    assert!(search_hits(home, "shifted") > 0);
    assert_eq!(search_hits(home, "old"), 0);

    // The archive is settled: ordinary runs succeed and change nothing.
    for args in [&[][..], &["--full"][..]] {
        let (code, repeat) = index_json(home, args);
        assert_eq!(code, Some(0), "{repeat}");
        assert_eq!(claude_rows(home, &packed), (1, 2));
    }
    let (code, preview) = index_json(home, &["--full", "--reconcile-sources", "--dry-run"]);
    assert_eq!(code, Some(0), "{preview}");
    assert_eq!(preview["sources"], json!([]));
}

#[test]
fn gh593_preview_requires_reconcile_sources_and_an_existing_archive() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let (code, report) = index_json(home, &["--dry-run"]);
    assert_ne!(code, Some(0), "{report}");
    let (code, report) = index_json(home, &["--full", "--reconcile-sources", "--dry-run"]);
    assert_eq!(code, Some(3), "{report}");
    assert!(!home.join("data/agent_search.db").exists());
}

/// Claude Code writes non-message entries (`last-prompt`, `mode`,
/// `permission-mode`, `session-owner`) at the head of a session file.
fn claude_with_header(session_id: &str, header: &[(&str, Value)], messages: &[&str]) -> String {
    let mut out = String::new();
    for (kind, extra) in header {
        let mut rec = json!({"type": kind, "sessionId": session_id});
        if let (Some(rec), Some(extra)) = (rec.as_object_mut(), extra.as_object()) {
            rec.extend(extra.clone());
        }
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    for (idx, text) in messages.iter().enumerate() {
        let role = if idx % 2 == 0 { "user" } else { "assistant" };
        let rec = json!({
            "type": role,
            "sessionId": session_id,
            "uuid": format!("{session_id}-{idx}"),
            "timestamp": format!("2026-08-01T10:00:{:02}Z", idx + 1),
            "cwd": "/work/resumed-claude",
            "message": {"role": role, "content": text},
        });
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    out
}

/// The advice given for one source in a `cass index` report.
fn advice_for<'a>(report: &'a Value, source: &str) -> Vec<&'a str> {
    report["indexing_stats"]["connector_diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["source_path"] == source)
        .filter_map(|entry| entry["safe_next_action"].as_str())
        .collect()
}

/// GH #616: resuming a session makes Claude Code rewrite the header block at
/// the start of an already indexed file. An ordinary `cass index` takes that
/// and the new messages, resume after resume, because every archived message
/// is still in place. It refuses (exit 9) a rewrite that changes, moves or
/// drops one, leaves the archive alone, and names the recovery.
#[test]
fn gh616_claude_header_rewrite_needs_no_reconciliation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    fs::create_dir_all(home.join("data")).unwrap();
    let path = home.join(".claude/projects/resumed/session-616.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let source = path.display().to_string();
    let sid = "claude-resumed-616";
    let [first, second, third] = [
        "quokkaheadermarmalade",
        "zephyrplinthsextant",
        "vexillumtundracipher",
    ];
    let write = |hours: u64, header: &[(&str, Value)], messages: &[&str]| {
        fs::write(&path, claude_with_header(sid, header, messages)).unwrap();
        age_hours(&path, hours);
    };
    let original = [("permission-mode", json!({"permissionMode": "default"}))];
    write(30, &original, &[first, second]);

    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "initial index: {report}");
    assert_eq!(claude_rows(home, &path), (1, 2));
    let hits = || [first, second, third].map(|word| message_hits(home, word));
    assert_eq!(hits(), [1, 1, 0]);

    let resumed = [
        ("last-prompt", json!({"lastPrompt": "continue"})),
        ("permission-mode", json!({"permissionMode": "plan"})),
        ("session-owner", json!({"owner": "first-resume"})),
    ];
    let resumed_again = [
        ("last-prompt", json!({"lastPrompt": "again"})),
        ("mode", json!({"mode": "default"})),
        ("permission-mode", json!({"permissionMode": "default"})),
        ("session-owner", json!({"owner": "second-resume"})),
    ];
    type Header<'a> = &'a [(&'a str, Value)];
    let accepted: [(&str, Header, &[&str]); 3] = [
        ("header only", &resumed, &[first, second]),
        (
            "header and a new message",
            &resumed_again,
            &[first, second, third],
        ),
        ("a shorter file", &[], &[first, second, third]),
    ];
    let mut hours = 29;
    for (name, header, messages) in accepted {
        write(hours, header, messages);
        hours -= 1;
        for run in ["first", "next"] {
            let (code, report) = index_json(home, &[]);
            assert_eq!(code, Some(0), "{name}, {run} run: {report}");
        }
        let count = messages.len();
        assert_eq!(claude_rows(home, &path), (1, count as i64), "{name}");
        assert_eq!(hits(), [1, 1, usize::from(count == 3)], "{name}");
    }

    let refused: [(&str, &[&str]); 3] = [
        ("changed", &["narwhalcolophon", second, third]),
        ("moved", &[second, first, third]),
        ("dropped", &[first, second]),
    ];
    for (name, messages) in refused {
        write(hours, &resumed, messages);
        hours -= 1;
        let (code, report) = index_json(home, &[]);
        assert_eq!(code, Some(9), "a {name} message is refused: {report}");
        let advice = advice_for(&report, &source);
        assert!(
            !advice.is_empty() && advice.iter().all(|a| a.contains("--reconcile-sources")),
            "{name}: the refusal must name the recovery: {advice:?} in {report}"
        );
        assert_eq!(claude_rows(home, &path), (1, 3), "{name}");
        assert_eq!(hits(), [1, 1, 1], "{name}");
        assert_eq!(message_hits(home, "narwhalcolophon"), 0, "{name}");
    }

    // A refusal does not use up the saved proof.
    write(hours, &resumed, &[first, second, third]);
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "unchanged messages again: {report}");

    write(hours - 1, &resumed, &["narwhalcolophon", second, third]);
    let (code, report) = index_json(home, &["--full", "--reconcile-sources"]);
    assert_eq!(code, Some(0), "reconcile: {report}");
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "after reconcile: {report}");
    assert_eq!(claude_rows(home, &path), (1, 3));
    assert_eq!(hits(), [0, 1, 1]);
    assert_eq!(message_hits(home, "narwhalcolophon"), 1);
}

/// GH #616, Codex side: a rollout whose already indexed `session_meta` line was
/// rewritten in place is accepted too. One whose message was edited is refused,
/// and the named recovery clears that.
#[test]
fn gh616_codex_head_rewrite_needs_no_reconciliation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    fs::create_dir_all(home.join("data")).unwrap();
    let path = home.join(".codex/sessions/2026/08/01/rollout-head-616.jsonl");
    let source = path.display().to_string();
    write_codex(&path, "codex-head-616", &["ocelotbramblequasar"]);

    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "initial index: {report}");
    let hits_before = search_hits(home, "ocelotbramblequasar");
    assert!(hits_before >= 1);

    let original = fs::read_to_string(&path).unwrap();
    let rewritten = original.replacen(
        "\"cwd\":\"/work/migrated-codex\"",
        "\"cli_version\":\"resumed\",\"cwd\":\"/work/migrated-codex\"",
        1,
    );
    assert_ne!(rewritten, original);
    fs::write(&path, &rewritten).unwrap();
    age_hours(&path, 2);
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "a rewritten head: {report}");
    assert_eq!(search_hits(home, "ocelotbramblequasar"), hits_before);

    let edited = rewritten.replace("ocelotbramblequasar", "ocelotbramblequasar amended");
    fs::write(&path, edited).unwrap();
    age_hours(&path, 1);
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(9), "an edited message stays refused: {report}");
    let advice = advice_for(&report, &source);
    assert!(
        !advice.is_empty() && advice.iter().all(|a| a.contains("--reconcile-sources")),
        "the refusal must name the recovery: {advice:?} in {report}"
    );

    let (code, report) = index_json(home, &["--full", "--reconcile-sources"]);
    assert_eq!(code, Some(0), "reconcile: {report}");
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "after reconcile: {report}");
    assert_eq!(search_hits(home, "ocelotbramblequasar"), hits_before);
}

/// GH #616: `--watch-once <path>` takes a rewritten header like an ordinary run
/// does. For an edited message, `--watch-once <path> --reconcile-sources` must
/// synchronize stale sibling `source_ingest_v1:*` receipts so the very next
/// ordinary `cass index` exits 0, while still refusing un-authorized
/// `--watch-once <path>` runs and catching subsequent edits.
#[test]
fn gh616_watch_once_reconcile_sources_clears_ordinary_index_refusal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    fs::create_dir_all(home.join("data")).unwrap();

    // Part 1: Claude Code header rewrites and edited replies across rounds.
    let claude_path = home.join(".claude/projects/work/gh616-watch-once.jsonl");
    let claude_source = claude_path.display().to_string();
    let write_claude = |age_h: u64, header: &[(&str, Value)], reply: &str| {
        fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
        let body = claude_with_header(
            "claude-watch-once-616",
            header,
            &["zephyrcobaltparadox", reply],
        );
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&claude_path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, body.as_bytes()))
            .unwrap();
        age_hours(&claude_path, age_h);
    };

    write_claude(
        6,
        &[
            ("last-prompt", json!({"lastPrompt": "initial"})),
            ("mode", json!({"mode": "default"})),
        ],
        "quartzlanternalbatross",
    );

    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "initial index: {report}");
    assert_eq!(claude_rows(home, &claude_path), (1, 2));
    let claude_hits_before = search_hits(home, "zephyrcobaltparadox");
    assert!(claude_hits_before >= 1);

    // Round 0: a rewritten header needs no flag, whichever kind of run sees it
    // first.
    write_claude(
        5,
        &[("last-prompt", json!({"lastPrompt": "resumed"}))],
        "quartzlanternalbatross",
    );
    for args in [&["--watch-once", claude_source.as_str()][..], &[]] {
        let (code, report) = index_json(home, args);
        assert_eq!(code, Some(0), "rewritten header, {args:?}: {report}");
        assert_eq!(claude_rows(home, &claude_path), (1, 2));
        assert_eq!(search_hits(home, "zephyrcobaltparadox"), claude_hits_before);
    }

    // Round 1: edit a reply; ordinary index exits 9; watch-once WITHOUT
    // --reconcile-sources must also refuse; watch-once WITH --reconcile-sources
    // exits 0 AND clears the refusal for the next ordinary index.
    write_claude(
        3,
        &[
            ("last-prompt", json!({"lastPrompt": "resumed once"})),
            ("permission-mode", json!({"permissionMode": "acceptEdits"})),
        ],
        "quartzlanternalbatross once",
    );
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(9), "round 1 ordinary refusal: {report}");

    let (code, report) = index_json(home, &["--watch-once", &claude_source]);
    assert_ne!(
        code,
        Some(0),
        "watch-once without --reconcile-sources must refuse an edited reply: {report}"
    );

    let (code, report) = index_json(
        home,
        &["--watch-once", &claude_source, "--reconcile-sources"],
    );
    assert_eq!(code, Some(0), "round 1 watch-once reconcile: {report}");

    let (code, report) = index_json(home, &[]);
    assert_eq!(
        code,
        Some(0),
        "round 1 ordinary index after watch-once reconcile must exit 0: {report}"
    );
    assert_eq!(claude_rows(home, &claude_path), (1, 2));
    assert_eq!(search_hits(home, "zephyrcobaltparadox"), claude_hits_before);

    // Round 2: watch-once reconcile, then IMMEDIATELY edit again before any
    // ordinary index runs. The synchronized invalidated sibling receipt must
    // still detect the subsequent edit on the next ordinary index.
    write_claude(
        2,
        &[
            ("last-prompt", json!({"lastPrompt": "resumed twice"})),
            ("session-owner", json!({"owner": "pane-2"})),
        ],
        "quartzlanternalbatross twice",
    );
    let (code, report) = index_json(
        home,
        &["--watch-once", &claude_source, "--reconcile-sources"],
    );
    assert_eq!(code, Some(0), "round 2 watch-once reconcile: {report}");

    write_claude(
        1,
        &[
            ("last-prompt", json!({"lastPrompt": "resumed thrice"})),
            ("session-owner", json!({"owner": "pane-3"})),
        ],
        "quartzlanternalbatross thrice",
    );
    let (code, report) = index_json(home, &[]);
    assert_eq!(
        code,
        Some(9),
        "an edit after watch-once reconcile must still be refused by ordinary index: {report}"
    );

    let (code, report) = index_json(
        home,
        &["--watch-once", &claude_source, "--reconcile-sources"],
    );
    assert_eq!(code, Some(0), "round 3 watch-once reconcile: {report}");
    let (code, report) = index_json(home, &[]);
    assert_eq!(
        code,
        Some(0),
        "round 3 ordinary index after watch-once reconcile must exit 0: {report}"
    );
    assert_eq!(claude_rows(home, &claude_path), (1, 2));
    assert_eq!(search_hits(home, "zephyrcobaltparadox"), claude_hits_before);

    // Part 2: an edited Codex message cleared by --watch-once --reconcile-sources.
    let codex_path = home.join(".codex/sessions/2026/08/01/rollout-watch-once-616.jsonl");
    let codex_source = codex_path.display().to_string();
    write_codex(
        &codex_path,
        "codex-watch-once-616",
        &["basaltkestrelnebula"],
    );
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "codex initial index: {report}");
    let codex_hits_before = search_hits(home, "basaltkestrelnebula");
    assert!(codex_hits_before >= 1);

    let original = fs::read_to_string(&codex_path).unwrap();
    let rewritten = original.replace("basaltkestrelnebula", "basaltkestrelnebula amended");
    assert_ne!(rewritten, original);
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&codex_path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, rewritten.as_bytes()))
        .unwrap();
    age_hours(&codex_path, 2);

    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(9), "codex ordinary refusal: {report}");
    let (code, report) = index_json(
        home,
        &["--watch-once", &codex_source, "--reconcile-sources"],
    );
    assert_eq!(code, Some(0), "codex watch-once reconcile: {report}");
    let (code, report) = index_json(home, &[]);
    assert_eq!(
        code,
        Some(0),
        "codex ordinary index after watch-once reconcile must exit 0: {report}"
    );
    assert_eq!(search_hits(home, "basaltkestrelnebula"), codex_hits_before);
}

/// GH #616: When multiple sources have edited messages in one index run, all
/// affected paths must surface in `deferred_reconciliation_source_sample` and
/// `connector_diagnostics` (not only the last failure).
#[test]
fn gh616_multiple_rewritten_sources_all_reported_in_diagnostics_and_sample() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    fs::create_dir_all(home.join("data")).unwrap();

    let paths: Vec<PathBuf> = ["alpha", "beta", "gamma"]
        .into_iter()
        .map(|name| home.join(format!(".claude/projects/work/gh616-multi-{name}.jsonl")))
        .collect();
    let write_all = |age_h: u64, prompt_label: &str| {
        for (idx, path) in paths.iter().enumerate() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let body = claude_with_header(
                &format!("claude-multi-616-{idx}"),
                &[
                    (
                        "last-prompt",
                        json!({"lastPrompt": format!("{prompt_label}-{idx}")}),
                    ),
                    ("mode", json!({"mode": "default"})),
                ],
                &[
                    &format!("multirewriteprobe{idx}"),
                    &format!("secondaryreply {prompt_label}"),
                ],
            );
            fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, body.as_bytes()))
                .unwrap();
            age_hours(path, age_h);
        }
    };

    write_all(4, "initial");
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(0), "initial multi index: {report}");

    write_all(2, "resumed-header");
    let (code, report) = index_json(home, &[]);
    assert_eq!(code, Some(9), "multi refusal must exit 9: {report}");

    let stats = &report["indexing_stats"];
    assert_eq!(
        stats["deferred_reconciliation_sources"].as_u64(),
        Some(3),
        "all 3 rewritten sources must be counted: {report}"
    );
    let sample: Vec<&str> = stats["deferred_reconciliation_source_sample"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let diag_paths: Vec<&str> = stats["connector_diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["safe_next_action"]
                .as_str()
                .is_some_and(|action| action.contains("--reconcile-sources"))
        })
        .filter_map(|entry| entry["source_path"].as_str())
        .collect();
    for path in &paths {
        let rendered = path.display().to_string();
        assert!(
            sample.contains(&rendered.as_str()),
            "missing {rendered} from deferred_reconciliation_source_sample: {sample:?}"
        );
        assert!(
            diag_paths.contains(&rendered.as_str()),
            "missing {rendered} from connector_diagnostics with --reconcile-sources advice: {diag_paths:?}"
        );
    }

    let (code, report) = index_json(home, &["--full", "--reconcile-sources"]);
    assert_eq!(code, Some(0), "multi reconcile: {report}");
    let (code, report) = index_json(home, &[]);
    assert_eq!(
        code,
        Some(0),
        "ordinary index after multi reconcile: {report}"
    );
}

/// Exit code and JSON report of `cass index` with extra arguments.
fn index_json(home: &Path, extra: &[&str]) -> (Option<i32>, Value) {
    let output = cass(home)
        .arg("index")
        .args(extra)
        .args(["--json", "--no-progress-events"])
        .output()
        .expect("cass index");
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        json!({
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        })
    });
    (output.status.code(), report)
}

/// (conversations, messages) stored for one source file.
fn claude_rows(home: &Path, path: &Path) -> (i64, i64) {
    let storage = SqliteStorage::open(&home.join("data/agent_search.db")).expect("open db");
    let path = path.display().to_string();
    storage
        .raw()
        .query_row_map(
            "SELECT COUNT(DISTINCT c.id), COUNT(m.id)
             FROM conversations c LEFT JOIN messages m ON m.conversation_id = c.id
             WHERE c.source_path = ?1",
            &[ParamValue::from(path.as_str())],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .expect("count rows")
}
