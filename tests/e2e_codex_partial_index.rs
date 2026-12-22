//! GH #484 / #533: a failed middle source must not suppress valid neighbors or
//! become a successful CLI/idempotency receipt. Uses the real archive and CLI.
use assert_cmd::Command;
use coding_agent_search::storage::sqlite::SqliteStorage;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const LIMIT: u64 = 100 * 1024 * 1024;

fn cass(home: &Path, streaming: &str) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_STREAMING_INDEX", streaming)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1")
        .env_remove("CLAUDE_CONFIG_DIR")
        .timeout(Duration::from_secs(240));
    command
}

fn index(home: &Path, streaming: &str) -> std::process::Output {
    cass(home, streaming)
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(home.join("archive"))
        .args(["--idempotency-key", "partial-must-not-cache"])
        .output()
        .expect("run index command")
}

fn assert_searchable(home: &Path, streaming: &str, marker: &str, source: &Path) {
    let output = cass(home, streaming)
        .args([
            "search",
            marker,
            "--json",
            "--mode",
            "lexical",
            "--no-maintenance",
            "--no-daemon",
            "--limit",
            "10",
            "--data-dir",
        ])
        .arg(home.join("archive"))
        .output()
        .expect("run search command");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).expect("search JSON");
    let hits = result["hits"].as_array().expect("search hits");
    assert_eq!(hits.len(), 1, "{result}");
    assert_eq!(hits[0]["source_path"], source.to_string_lossy().as_ref());
}

/// GH #602: Codex compresses a closed rollout without advancing its mtime.
/// Verify the first transition before a full scan can mask stale search hits.
#[cfg(unix)]
fn compressed_after_admission(
    streaming: &str,
    append: bool,
    passes: &[bool],
) -> anyhow::Result<()> {
    use std::fs::{self, File};
    use std::time::SystemTime;

    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let data = home.join("archive");
    let sessions = home.join(".codex/sessions/2026/12/01");
    fs::create_dir_all(&sessions)?;
    let plain =
        sessions.join("rollout-2026-12-01T10-00-00-01a00000-0000-7000-8000-000000000001.jsonl");
    let packed = plain.with_extension("jsonl.zst");
    let mut text = r#"{"timestamp":"2026-12-01T10:00:00Z","type":"session_meta","payload":{"id":"01a00000-0000-7000-8000-000000000001","cwd":"/tmp/demo"}}
{"timestamp":"2026-12-01T10:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"hello repro"}}
{"timestamp":"2026-12-01T10:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"compressionoriginalsentinel"}}
"#.to_owned();
    fs::write(&plain, &text)?;
    File::open(&plain)?.set_modified(SystemTime::now() - Duration::from_secs(3600))?;
    let mtime = fs::metadata(&plain)?.modified()?;

    let mut run_number = 0;
    let mut run = |full: bool, expect_reuse: bool| -> anyhow::Result<_> {
        let trace = home.join(format!("compression-{run_number}.trace.jsonl"));
        run_number += 1;
        let mut command = cass(home, streaming);
        command
            .env("CASS_RAW_MIRROR", "0")
            .env(
                "CASS_TRACE_FILTER",
                "warn,coding_agent_search::indexer=debug",
            )
            .arg("--trace-file")
            .arg(&trace)
            .args(["index", "--json", "--no-progress-events", "--data-dir"])
            .arg(&data);
        if full {
            command.arg("--full");
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "streaming={streaming} full={full}: {output:?}"
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            report["indexing_stats"]["scan_had_errors"], false,
            "{report}"
        );
        let storage = SqliteStorage::open_readonly(&data.join("agent_search.db"))?;
        let mut rows = storage.list_conversations(2, 0)?;
        assert_eq!(rows.len(), 1);
        let conversation = rows.pop().unwrap();
        let messages = storage.fetch_messages(conversation.id.unwrap())?;
        if streaming == "1" && env!("CASS_SOURCE_INGEST_REUSE") == "true" {
            // A current receipt must actually prevent the next unchanged
            // source from being parsed. A retained row alone cannot prove reuse.
            if !full {
                assert_eq!(source_skips(&trace), [expect_reuse]);
            }
            let ledger = storage.source_ingest_ledger_entries()?;
            let receipt = ledger
                .values()
                .map(|entry| serde_json::from_str::<Value>(entry).unwrap())
                .find(|entry| {
                    entry["primary"]["path"] == conversation.source_path.to_str().unwrap()
                })
                .expect("completion for the current physical source");
            assert_eq!(
                receipt.get("codex_prefix").is_some(),
                conversation.source_path == plain
            );
        }
        Ok((conversation, messages))
    };
    let (original, before) = run(false, false)?;
    assert_eq!(original.source_path, plain);
    assert_eq!(
        original.metadata_json["cass"]["codex_stable_prefix"]["partial"],
        false
    );
    assert_eq!(before.len(), 2);
    if append {
        text.push_str(r#"{"timestamp":"2026-12-01T10:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"compressiontailsentinel"}}
"#);
    }
    fs::write(&packed, zstd::bulk::compress(text.as_bytes(), 3)?)?;
    File::open(&packed)?.set_modified(mtime)?;
    fs::rename(&plain, home.join("retained-original"))?;

    let mut reconciled_messages = None;
    for (pass, &full) in passes.iter().enumerate() {
        let (current, after) = run(full, pass > 0 && !full)?;
        assert_eq!(current.id, original.id);
        assert_eq!(current.source_path, packed);
        assert!(
            current
                .metadata_json
                .pointer("/cass/codex_stable_prefix")
                .is_none()
        );
        assert_eq!(after.len(), before.len() + usize::from(append));
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.id, new.id);
            assert_eq!(old.content, new.content);
        }
        let saved = serde_json::to_value(&after)?;
        if let Some(expected) = &reconciled_messages {
            assert_eq!(&saved, expected, "replay changed canonical rows");
        } else {
            reconciled_messages = Some(saved);
        }
        assert_searchable(home, streaming, "compressionoriginalsentinel", &packed);
        if append {
            assert_searchable(home, streaming, "compressiontailsentinel", &packed);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn gh602_streaming_incremental_accepts_compressed_extension() -> anyhow::Result<()> {
    compressed_after_admission("1", true, &[false, false, true, false])
}

#[cfg(unix)]
#[test]
fn gh602_streaming_incremental_accepts_identical_compression() -> anyhow::Result<()> {
    compressed_after_admission("1", false, &[false, false, true, false])
}

#[cfg(unix)]
#[test]
fn gh602_batch_full_accepts_identical_compression() -> anyhow::Result<()> {
    compressed_after_admission("0", false, &[true, false])
}

#[cfg(unix)]
#[test]
fn gh602_batch_incremental_detects_preserved_mtime() -> anyhow::Result<()> {
    compressed_after_admission("0", true, &[false, false])
}

/// GH #593: a permanent, unchanged canonical conflict must remain partial
/// without revoking and rebuilding the completed lexical generation each run.
fn repeated_canonical_refusal_preserves_generation(streaming: &str) {
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::search::tantivy::expected_index_dir;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let data_dir = home.join("archive");
    std::fs::create_dir_all(&data_dir).unwrap();
    let source = home.join(".codex/sessions/rollout-canonical-refusal.jsonl");
    let db_path = data_dir.join("agent_search.db");
    let storage = SqliteStorage::open(&db_path).unwrap();
    let agent = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let canonical = Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: None,
        // The Codex parser names a session after its path below sessions/.
        external_id: Some("rollout-canonical-refusal".into()),
        title: Some("retained canonical history".into()),
        source_path: source.clone(),
        started_at: Some(1_704_067_200_000),
        ended_at: Some(1_704_067_200_000),
        approx_tokens: None,
        metadata_json: json!({"source":"codex"}),
        messages: vec![Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: None,
            created_at: Some(1_704_067_200_000),
            content: "canonicalrefusalretainedsentinel".into(),
            extra_json: json!({}),
            snippets: vec![],
        }],
        source_id: "local".into(),
        origin_host: None,
    };
    storage
        .insert_conversations_batched(&[(agent, None, &canonical)])
        .unwrap();
    storage.close().unwrap();

    let baseline = cass(home, streaming)
        .args(["index", "--full", "--force-rebuild", "--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .unwrap();
    assert!(baseline.status.success(), "{baseline:?}");
    let index_dir = expected_index_dir(&data_dir);
    let manifest_path = index_dir.join("MANIFEST");
    let checkpoint_path = index_dir.join(".lexical-rebuild-state.json");
    let manifest = std::fs::read(&manifest_path).unwrap();
    // Every run touches the database, so the state of its files that a certified
    // index is bound to is recorded again. All other fields must stay.
    let checkpoint = || {
        let bytes = std::fs::read(&checkpoint_path).unwrap();
        let mut state: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state["completed"], true, "{state}");
        assert!(state["completed_source_epoch"].is_object(), "{state}");
        for volatile in ["updated_at_ms", "completed_source_epoch"] {
            state.as_object_mut().unwrap().remove(volatile).unwrap();
        }
        state
    };
    let completed = checkpoint();
    let canonical_snapshot = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let conversations = storage.list_conversations(10, 0).unwrap();
        assert_eq!(conversations.len(), 1);
        let messages = storage
            .fetch_messages(conversations[0].id.unwrap())
            .unwrap();
        (
            serde_json::to_value(conversations).unwrap(),
            serde_json::to_value(messages).unwrap(),
        )
    };
    let retained = canonical_snapshot();

    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let source_bytes = format!(
        "{}\n{}\n",
        json!({"timestamp":"2024-01-01T00:00:00Z","type":"session_meta","payload":{"id":"permanent-canonical-refusal"}}),
        json!({"timestamp":"2024-01-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"canonicalrefusaldivergentsentinel"}]}})
    );
    std::fs::write(&source, &source_bytes).unwrap();
    // A finished rollout: the last record of one written in the past two
    // minutes stays pending, so its conflicting message would not be read.
    std::fs::File::open(&source)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
        .unwrap();
    for full in [false, true] {
        for pass in 0..2 {
            let mut command = cass(home, streaming);
            command
                .args(["index", "--json", "--data-dir"])
                .arg(&data_dir);
            if full {
                command.arg("--full");
            }
            let output = command.output().unwrap();
            let result: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|_| panic!("full={full} pass={pass}: {output:?}"));
            assert_eq!(output.status.code(), Some(9), "{result}");
            assert_eq!(result["partial"], true, "{result}");
            assert_eq!(result["coverage_status"], "incomplete", "{result}");
            assert_eq!(
                result["indexing_stats"]["lexical_update_deferred"], false,
                "{result}"
            );
            let codex = result["indexing_stats"]["connectors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|connector| connector["name"] == "codex")
                .unwrap();
            assert!(
                codex["error"]
                    .as_str()
                    .unwrap()
                    .contains("canonical source deferred"),
                "{codex}"
            );
            assert_eq!(
                std::fs::read(&manifest_path).unwrap(),
                manifest,
                "lexical generation changed on full={full} pass={pass}"
            );
            assert_eq!(
                checkpoint(),
                completed,
                "completed checkpoint changed on full={full} pass={pass}"
            );
            let storage = SqliteStorage::open_readonly(&db_path).unwrap();
            let conversations = storage.list_conversations(10, 0).unwrap();
            assert_eq!(conversations.len(), 1);
            let messages = storage
                .fetch_messages(conversations[0].id.unwrap())
                .unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].content, "canonicalrefusalretainedsentinel");
            assert_eq!(storage.get_connector_last_scan_ts("codex").unwrap(), None);
            drop(storage);
            assert_eq!(canonical_snapshot(), retained);
            assert_eq!(std::fs::read_to_string(&source).unwrap(), source_bytes);
        }
    }
    assert_searchable(home, streaming, "canonicalrefusalretainedsentinel", &source);
}

#[test]
fn streaming_repeated_canonical_refusal_preserves_generation() {
    repeated_canonical_refusal_preserves_generation("1");
}

#[test]
fn batch_repeated_canonical_refusal_preserves_generation() {
    repeated_canonical_refusal_preserves_generation("0");
}

fn exercise(streaming: &str) {
    let dir = tempfile::tempdir().expect("isolated archive");
    let home = dir.path();
    let sessions = home.join(".codex/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let markers = [
        "partialfirstsentinel",
        "partialrejectedsentinel",
        "partiallastsentinel",
    ];
    let paths = ["a", "b", "c"].map(|name| sessions.join(format!("rollout-{name}.jsonl")));
    let originals: Vec<_> = paths.iter().zip(markers).enumerate().map(|(i,(path,marker))| {
        let rows = [
            json!({"type":"session_meta","payload":{"id":format!("partial-{i}"),"cwd":home.join("project")}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":marker}]}}),
        ];
        let bytes = format!("{}\n{}\n", rows[0], rows[1]).into_bytes();
        std::fs::write(path, &bytes).unwrap();
        bytes
    }).collect();
    // Valid JSONL throughout, not a corruption failure dressed as oversize.
    let mut middle = std::fs::OpenOptions::new()
        .append(true)
        .open(&paths[1])
        .unwrap();
    let padding = format!(
        "{{\"type\":\"fixture_padding\",\"padding\":\"{}\"}}\n",
        "x".repeat(65536)
    );
    while middle.metadata().unwrap().len() <= LIMIT {
        middle.write_all(padding.as_bytes()).unwrap();
    }
    drop(middle);
    let oversized_hash = blake3::hash(&std::fs::read(&paths[1]).unwrap());
    for _ in 0..2 {
        let output = index(home, streaming);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(output.status.code(), Some(9), "{result}");
        assert_eq!(result["success"], false, "{result}");
        assert_eq!(result["partial"], true, "{result}");
        assert_eq!(result["coverage_status"], "incomplete");
        assert_eq!(result["indexing_stats"]["scan_had_errors"], true);
        assert_ne!(result["cached"], true);
        assert!(
            result["failed_connectors"]
                .as_array()
                .unwrap()
                .contains(&json!("codex"))
        );
        let stats = result["indexing_stats"]["connectors"].as_array().unwrap();
        let codex = stats.iter().find(|c| c["name"] == "codex").unwrap();
        let detail = codex["error"].as_str().expect("explicit rejected source");
        assert!(
            detail.contains("enrichment_read_budget_exceeded"),
            "{detail}"
        );
        assert!(detail.contains("rollout-b.jsonl"), "{detail}");
        assert_searchable(home, streaming, markers[0], &paths[0]);
        assert_searchable(home, streaming, markers[2], &paths[2]);
    }
    assert_eq!(
        blake3::hash(&std::fs::read(&paths[1]).unwrap()),
        oversized_hash
    );
    assert_eq!(std::fs::read(&paths[0]).unwrap(), originals[0]);
    assert_eq!(std::fs::read(&paths[2]).unwrap(), originals[2]);
    // Repair only the synthetic test fixture. Reusing the identical request key
    // must execute again rather than replaying the earlier partial invocation.
    std::fs::write(&paths[1], &originals[1]).unwrap();
    let output = index(home, streaming);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let clean: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(clean["success"], true, "{clean}");
    assert_eq!(clean["cached"], false, "{clean}");
    assert_eq!(clean["indexing_stats"]["scan_had_errors"], false);
    assert_searchable(home, streaming, markers[1], &paths[1]);
    let output = index(home, streaming);
    assert!(output.status.success());
    let cached: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cached["cached"], true, "{cached}");
}

/// Per-source skip decisions from the production trace sink.
fn source_skips(trace: &Path) -> Vec<bool> {
    std::fs::read_to_string(trace)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let event: Value = serde_json::from_str(line).expect("trace JSONL");
            (event["fields"]["message"] == "source_ingest_observation")
                .then(|| event["fields"]["skipped"].as_bool().expect("skip flag"))
        })
        .collect()
}

/// GH #489: a rejected rollout keeps every incremental run partial (exit 9),
/// but it must not make each run re-parse the healthy rollouts beside it.
fn incremental_runs_stay_partial_without_reparsing(streaming: &str) {
    let dir = tempfile::tempdir().expect("isolated archive");
    let home = dir.path();
    let sessions = home.join(".codex/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let paths = ["a", "b", "c"].map(|name| sessions.join(format!("rollout-{name}.jsonl")));
    for (i, path) in paths.iter().enumerate() {
        let rows = [
            json!({"type":"session_meta","payload":{"id":format!("incremental-{i}"),"cwd":home.join("project")}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("incrementalsentinel{i}z")}]}}),
        ];
        std::fs::write(path, format!("{}\n{}\n", rows[0], rows[1])).unwrap();
    }
    let mut middle = std::fs::OpenOptions::new()
        .append(true)
        .open(&paths[1])
        .unwrap();
    let padding = format!(
        "{{\"type\":\"fixture_padding\",\"padding\":\"{}\"}}\n",
        "x".repeat(65536)
    );
    while middle.metadata().unwrap().len() <= LIMIT {
        middle.write_all(padding.as_bytes()).unwrap();
    }
    drop(middle);
    // These are finished rollouts. Since stable-prefix admission (f9d7a0a80),
    // a rollout written within the active-session recent-write window (120 s
    // by default) keeps its trailing record pending, so the neighbors would
    // be re-examined as still being written instead of reusing their ledger
    // entries.
    for path in &paths {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
            .unwrap();
    }
    for run in 0..3 {
        let trace = home.join(format!("trace-{run}.jsonl"));
        let output = cass(home, streaming)
            .env(
                "CASS_TRACE_FILTER",
                "warn,coding_agent_search::indexer=debug",
            )
            .arg("--trace-file")
            .arg(&trace)
            .args(["index", "--json", "--data-dir"])
            .arg(home.join("archive"))
            .output()
            .expect("run index command");
        let result: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("stderr={}", String::from_utf8_lossy(&output.stderr)));
        assert_eq!(output.status.code(), Some(9), "run {run}: {result}");
        let codex = result["indexing_stats"]["connectors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "codex")
            .unwrap()
            .clone();
        let detail = codex["error"].as_str().expect("explicit rejected source");
        assert!(detail.contains("rollout-b.jsonl"), "run {run}: {detail}");
        // The first run parses all three; later runs re-examine only the
        // rejected rollout (a size check, no parse) and both neighbors reuse
        // their committed ledger entries.
        let mut skips = source_skips(&trace);
        skips.sort_unstable();
        let expected = if run == 0 {
            [false, false, false]
        } else {
            [false, true, true]
        };
        assert_eq!(skips, expected, "run {run}");
        assert_searchable(home, streaming, "incrementalsentinel0z", &paths[0]);
        assert_searchable(home, streaming, "incrementalsentinel2z", &paths[2]);
    }
}

#[test]
fn streaming_incremental_runs_stay_partial_without_reparsing_neighbors() {
    incremental_runs_stay_partial_without_reparsing("1");
}

#[test]
fn batch_incremental_runs_stay_partial_without_reparsing_neighbors() {
    incremental_runs_stay_partial_without_reparsing("0");
}

#[test]
fn streaming_keeps_neighbors_and_reports_partial_without_caching() {
    exercise("1");
}

#[test]
fn batch_mode_keeps_neighbors_and_reports_partial_without_caching() {
    exercise("0");
}

/// The GH #533 synthetic reproduction, plus damaged-input and repair controls.
/// Ordinary incremental indexing must certify metadata-only compressed history
/// without inserting a conversation, and must keep failures visible on retry.
fn compressed_empty_rollout_cli(streaming: &str) {
    let dir = tempfile::tempdir().expect("isolated archive");
    let home = dir.path();
    let sessions = home.join(".codex/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let paths = [
        sessions.join("rollout-a.jsonl"),
        sessions.join("rollout-b-empty.jsonl.zst"),
        sessions.join("rollout-c.jsonl"),
    ];
    let originals = ["compressedfirstsentinel", "compressedlastsentinel"].map(|text| {
        format!(
            "{}\n",
            json!({"type":"response_item","payload":{"role":"user","content":text}})
        )
    });
    std::fs::write(&paths[0], &originals[0]).unwrap();
    std::fs::write(&paths[2], &originals[1]).unwrap();
    let metadata = b"{\"type\":\"session_meta\",\"payload\":{}}\n";
    let encoded = zstd::stream::encode_all(metadata.as_slice(), 0).unwrap();
    let cases = [
        (encoded.clone(), None),
        (
            encoded[..encoded.len() - 1].to_vec(),
            Some("unfinished_source"),
        ),
        (
            zstd::stream::encode_all(b"\xff\n".as_slice(), 0).unwrap(),
            Some("invalid_source_data"),
        ),
        (
            zstd::stream::encode_all(b"{\"private_marker\":".as_slice(), 0).unwrap(),
            Some("unfinished_source"),
        ),
        (
            zstd::stream::encode_all(" \n".repeat(2049).as_bytes(), 0).unwrap(),
            Some("read_budget_exceeded"),
        ),
        (encoded, None),
    ];
    for (bytes, failure) in cases {
        std::fs::write(&paths[1], &bytes).unwrap();
        // Every case runs twice: a failed source must never be certified by
        // the durable source ledger, while successful neighbors remain intact.
        for _ in 0..2 {
            let mut command = cass(home, streaming);
            command.env_clear();
            for key in ["PATH", "SystemRoot", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let output = command
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("CODEX_HOME", home.join(".codex"))
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("XDG_CACHE_HOME", home.join(".cache"))
                .env("APPDATA", home.join("AppData/Roaming"))
                .env("LOCALAPPDATA", home.join("AppData/Local"))
                .env("CASS_IGNORE_SOURCES_CONFIG", "1")
                .env("CASS_STREAMING_INDEX", streaming)
                .env("CASS_RAW_MIRROR", "0")
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_CODEX_MAX_SOURCE_BYTES", "4096")
                .env("RUST_MIN_STACK", "134217728")
                .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
                .env("NO_COLOR", "1")
                .args(["index", "--json", "--data-dir"])
                .arg(home.join("archive"))
                .output()
                .expect("run ordinary index");
            let result: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
                panic!(
                    "stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            assert_eq!(
                output.status.code(),
                Some(if failure.is_some() { 9 } else { 0 }),
                "{result}"
            );
            assert_eq!(result["success"], failure.is_none(), "{result}");
            assert_eq!(
                result["indexing_stats"]["scan_had_errors"],
                failure.is_some(),
                "{result}"
            );
            if let Some(reason) = failure {
                assert_eq!(result["coverage_status"], "incomplete", "{result}");
                let codex = result["indexing_stats"]["connectors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|connector| connector["name"] == "codex")
                    .unwrap();
                let detail = codex["error"].as_str().expect("actionable source failure");
                assert!(detail.contains(reason), "{detail}");
                assert!(detail.contains("rollout-b-empty.jsonl.zst"), "{detail}");
                assert!(!detail.contains("private_marker"), "{detail}");
            }
            let storage =
                SqliteStorage::open_readonly(&home.join("archive/agent_search.db")).unwrap();
            let conversations = storage.list_conversations(10, 0).unwrap();
            let mut sources: Vec<_> = conversations
                .iter()
                .map(|row| row.source_path.clone())
                .collect();
            sources.sort();
            assert_eq!(sources, [paths[0].clone(), paths[2].clone()]);
            for conversation in conversations {
                assert_eq!(
                    storage
                        .fetch_messages(conversation.id.unwrap())
                        .unwrap()
                        .len(),
                    1
                );
            }
            assert_eq!(std::fs::read(&paths[1]).unwrap(), bytes);
            assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), originals[0]);
            assert_eq!(std::fs::read_to_string(&paths[2]).unwrap(), originals[1]);
        }
    }
    assert_searchable(home, streaming, "compressedfirstsentinel", &paths[0]);
    assert_searchable(home, streaming, "compressedlastsentinel", &paths[2]);
}

#[test]
fn streaming_compressed_empty_rollout_preserves_coverage_and_neighbors() {
    compressed_empty_rollout_cli("1");
}

#[test]
fn batch_compressed_empty_rollout_preserves_coverage_and_neighbors() {
    compressed_empty_rollout_cli("0");
}

/// GH #560: ordinary index runs must converge without editing crashed writers'
/// sources, including one with no complete messages, then ingest completed tails once.
fn inactive_cut_tail_indexes_complete_history(streaming: &str) {
    let dir = tempfile::tempdir().expect("isolated archive");
    let home = dir.path();
    let sessions = home.join(".codex/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join("rollout-inactive-tail.jsonl");
    let rows = [
        json!({"type":"session_meta","payload":{"id":"inactive-tail","cwd":home.join("project")}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"staletailcompleteusersentinel"}]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"staletailcompleteassistantsentinel"}]}}),
    ];
    let tail = json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"staletailfinishsentinel"}]}}).to_string();
    let split = tail.len() / 2;
    let bytes = format!("{}\n{}\n{}\n{}", rows[0], rows[1], rows[2], &tail[..split]);
    std::fs::write(&path, &bytes).unwrap();
    let age_source = || {
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
            .unwrap();
    };
    age_source();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let empty_path = sessions.join("rollout-inactive-empty.jsonl");
    let empty_meta =
        json!({"type":"session_meta","payload":{"id":"inactive-empty","cwd":home.join("project")}});
    let empty_tail = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"staletailfirstmessagesentinel"}]}}).to_string();
    let empty_split = empty_tail.len() / 2;
    let empty_bytes = format!("{empty_meta}\n{}", &empty_tail[..empty_split]);
    std::fs::write(&empty_path, &empty_bytes).unwrap();
    std::fs::File::open(&empty_path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let assert_empty_unchanged = || {
        assert_eq!(std::fs::read_to_string(&empty_path).unwrap(), empty_bytes);
        assert_eq!(
            std::fs::metadata(&empty_path).unwrap().modified().unwrap(),
            modified
        );
    };
    let run_index = || {
        cass(home, streaming)
            .args(["index", "--json", "--data-dir"])
            .arg(home.join("archive"))
            .output()
            .expect("index inactive Codex history")
    };
    let assert_history = |expected_count: usize| {
        let storage = SqliteStorage::open_readonly(&home.join("archive/agent_search.db")).unwrap();
        let conversations = storage.list_conversations(10, 0).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, path);
        let messages = storage
            .fetch_messages(conversations[0].id.unwrap())
            .unwrap();
        assert_eq!(messages.len(), expected_count);
        assert_eq!(messages[0].content, "staletailcompleteusersentinel");
        assert_eq!(messages[1].content, "staletailcompleteassistantsentinel");
        if expected_count == 3 {
            assert_eq!(messages[2].content, "staletailfinishsentinel");
        }
    };
    for pass in 0..2 {
        let output = run_index();
        let result: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert!(output.status.success(), "pass {pass}: {result}");
        assert_eq!(result["success"], true);
        assert_eq!(result["indexing_stats"]["scan_had_errors"], false);
        assert_history(2);
        assert_searchable(home, streaming, "staletailcompleteassistantsentinel", &path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        assert_empty_unchanged();
    }
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writer.write_all(&tail.as_bytes()[split..]).unwrap();
    writer.write_all(b"\n").unwrap();
    drop(writer);
    age_source();
    let completed = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let output = run_index();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_history(3);
        assert_searchable(home, streaming, "staletailfinishsentinel", &path);
        assert_eq!(std::fs::read(&path).unwrap(), completed);
        assert_empty_unchanged();
    }

    // A source that yielded zero conversations must still be revisited when
    // its first message becomes complete, without duplicating either history.
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&empty_path)
        .unwrap();
    writer
        .write_all(&empty_tail.as_bytes()[empty_split..])
        .unwrap();
    writer.write_all(b"\n").unwrap();
    drop(writer);
    let empty_completed = std::fs::read(&empty_path).unwrap();
    let empty_modified = std::fs::metadata(&empty_path).unwrap().modified().unwrap();
    for _ in 0..2 {
        let output = run_index();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let storage = SqliteStorage::open_readonly(&home.join("archive/agent_search.db")).unwrap();
        let conversations = storage.list_conversations(10, 0).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(
            conversations
                .iter()
                .any(|conversation| conversation.source_path == path)
        );
        assert!(
            conversations
                .iter()
                .any(|conversation| conversation.source_path == empty_path)
        );
        for conversation in &conversations {
            let messages = storage.fetch_messages(conversation.id.unwrap()).unwrap();
            if conversation.source_path == empty_path {
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].content, "staletailfirstmessagesentinel");
            } else {
                assert_eq!(conversation.source_path, path);
                assert_eq!(messages.len(), 3);
            }
        }
        assert_searchable(
            home,
            streaming,
            "staletailfirstmessagesentinel",
            &empty_path,
        );
        assert_eq!(std::fs::read(&empty_path).unwrap(), empty_completed);
        assert_eq!(
            std::fs::metadata(&empty_path).unwrap().modified().unwrap(),
            empty_modified
        );
        assert_eq!(std::fs::read(&path).unwrap(), completed);
    }
}

#[test]
fn streaming_inactive_cut_tail_indexes_complete_history() {
    inactive_cut_tail_indexes_complete_history("1");
}

#[test]
fn batch_inactive_cut_tail_indexes_complete_history() {
    inactive_cut_tail_indexes_complete_history("0");
}
