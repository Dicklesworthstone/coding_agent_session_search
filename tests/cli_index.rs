use assert_cmd::Command;
use clap::Parser;
use coding_agent_search::storage::sqlite::SqliteStorage;
use coding_agent_search::{Cli, Commands};
use fs2::FileExt;
use predicates::str::contains;
use serial_test::serial;
use std::fs;
use std::fs::OpenOptions;
use tempfile::TempDir;

mod util;

fn run_on_large_stack<T, F>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("cass-cli-index-parse-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn large-stack test thread");
    match handle.join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

fn parse_cli_ok<const N: usize>(args: [&'static str; N], context: &'static str) -> Cli {
    run_on_large_stack(move || <Cli as Parser>::try_parse_from(args).expect(context))
}

fn base_cmd(temp_home: &std::path::Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1");
    // Isolate connectors by pointing HOME and XDG vars to temp dir
    cmd.env("HOME", temp_home);
    cmd.env("XDG_DATA_HOME", temp_home.join(".local/share"));
    cmd.env("XDG_CONFIG_HOME", temp_home.join(".config"));
    // Specific overrides if needed (some might fallback to other paths, but HOME usually covers it)
    cmd.env("CODEX_HOME", temp_home.join(".codex"));
    // HOME does not isolate Claude Code on Windows (its home comes from the
    // profile known folder) or under an inherited CLAUDE_CONFIG_DIR; either
    // way the host's real sessions would be indexed into the test archive.
    cmd.env("CLAUDE_CONFIG_DIR", temp_home.join(".claude"));
    // Once the data dir holds agent_search.db, the Aider connector's default
    // roots are the working directory (depth 5) and HOME. Inheriting the test
    // runner's cwd, the checkout root, indexed its Aider histories
    // (tests/fixtures/aider, plus a git-ignored one a checkout may hold) into
    // every archive here, so exact conversation counts failed. A test that
    // needs a different working directory still sets its own.
    cmd.current_dir(temp_home);
    cmd
}

#[test]
fn gh608_swarm_context_reopens_one_scoped_message_without_refresh() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use serde_json::{Value, json};

    let root = TempDir::new()?;
    let home = root.path();
    let data = home.join("archive");
    let trace = home.join("unexpected-trace");
    let command = || {
        let mut cmd = Command::new(util::cass_bin());
        cmd.env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("share"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .timeout(std::time::Duration::from_secs(90));
        cmd
    };
    let pack = |bead: &str, extra: &[&str]| -> anyhow::Result<Value> {
        let output = command()
            .env("CASS_TRACE_FILE", &trace)
            .args(["swarm", "context-pack", "--json", "--bead", bead])
            .args(["--workspace", "/work/scoped"])
            .args(extra)
            .output()?;
        ensure!(output.status.success(), "context failed: {}", output.status);
        for bytes in [&output.stdout, &output.stderr] {
            let rendered = String::from_utf8_lossy(bytes);
            for forbidden in [
                "other-space",
                "unrelated-child",
                "private-control",
                "something-unpublishable",
                home.to_str().context("test path")?,
            ] {
                ensure!(!rendered.contains(forbidden), "leaked private evidence");
            }
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let missing = pack("bd-608", &[])?;
    ensure!(missing["status"] == "partial");
    ensure!(missing["summary"]["candidate_count"].is_null());
    ensure!(!data.exists());
    for (i, text) in [
        "For bd-608 the journal decision was atomic.",
        "bd-608.1 unrelated-child",
        "bd-608 private-control DB_PASSWORD=something-unpublishable",
        "bd-608 other-space",
    ]
    .iter()
    .enumerate()
    {
        let workspace = if i == 3 {
            "/work/unrelated"
        } else {
            "/work/scoped"
        };
        let project = home
            .join(".claude/projects")
            .join(workspace.replace('/', "-"));
        fs::create_dir_all(&project)?;
        let path = project.join(format!("scope{i}.jsonl"));
        let record = json!({
            "type":"user", "sessionId":format!("scope{i}"),
            "timestamp":"2026-10-30T12:00:00Z", "cwd":workspace,
            "message":{"role":"user","content":text}
        });
        fs::write(&path, format!("{record}\n"))?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))?;
    }
    let indexed = command().args(["index", "--full", "--json"]).output()?;
    ensure!(indexed.status.success(), "isolated index failed");
    let fingerprint = || -> anyhow::Result<_> {
        let mut files = std::collections::BTreeMap::new();
        for file in walkdir::WalkDir::new(&data) {
            let file = file?;
            if file.file_type().is_file() {
                files.insert(
                    file.path().to_owned(),
                    blake3::hash(&fs::read(file.path())?),
                );
            }
        }
        Ok(files)
    };
    let before = fingerprint()?;
    ensure!(!before.is_empty());
    let value = pack("bd-608", &["--timeout", "30000"])?;
    ensure!(value["degradation"]["mode"] == "lexical-only");
    ensure!(value["summary"]["candidate_count"] == 2);
    ensure!(value["summary"]["excluded_high_risk_count"] == 1);
    ensure!(value["summary"]["selected_count"] == 1);
    ensure!(value["summary"]["citation_complete"] == true);
    ensure!(value["safe_to_claim"] == false);
    let selected = &value["selected"][0];
    ensure!(selected["excerpt"] == "For bd-608 the journal decision was atomic.");
    let citation = &selected["citation"];
    ensure!(citation["source_id"] == "local");
    ensure!(citation["message_index"] == 1);
    let repeated = pack("bd-608", &["--timeout", "30000", "--source", "local"])?;
    ensure!(value["selected"] == repeated["selected"]);
    let tiny = pack("bd-608", &["--timeout", "30000", "--max-tokens", "64"])?;
    ensure!(tiny["summary"]["selected_count"] == 0);
    ensure!(tiny["summary"]["omitted_count"] == 1);
    let empty = pack("bd-999", &["--timeout", "30000"])?;
    ensure!(empty["summary"]["candidate_count"] == 0);
    ensure!(empty["status"] == "ok");
    let timed = pack("bd-608", &["--timeout", "0"])?;
    ensure!(timed["degradation"]["reason"] == "deadline-exceeded");
    ensure!(timed["summary"]["candidate_count"].is_null());
    ensure!(!trace.exists());
    ensure!(
        fingerprint()? == before,
        "passive reads changed the archive"
    );

    // Resolve the public tuple through an independent local search, then
    // read that exact message from canonical storage without sharing its path.
    let search = command()
        .args([
            "search",
            "\"bd-608\"",
            "--json",
            "--no-maintenance",
            "--mode",
            "lexical",
        ])
        .args(["--workspace", "/work/scoped", "--source", "local"])
        .output()?;
    ensure!(search.status.success());
    let search: Value = serde_json::from_slice(&search.stdout)?;
    let hit = search["hits"]
        .as_array()
        .context("hits")?
        .iter()
        .find(|hit| {
            hit["conversation_id"] == citation["conversation_id"]
                && hit["line_number"] == citation["message_index"]
                && hit["source_id"] == citation["source_id"]
        })
        .context("citation missing from local search")?;
    let view = command()
        .arg("view")
        .arg(hit["source_path"].as_str().context("local source path")?)
        .args(["--source", "local", "--conversation-id"])
        .arg(citation["conversation_id"].to_string())
        .args(["--message-index", "1", "-C", "0", "--json"])
        .output()?;
    ensure!(view.status.success());
    ensure!(String::from_utf8_lossy(&view.stdout).contains("journal decision was atomic"));
    Ok(())
}

#[test]
fn index_help_prints_usage() {
    let tmp = TempDir::new().unwrap();
    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--help"]);
    cmd.assert()
        .success()
        .stdout(contains("Run indexer"))
        .stdout(contains("--full"))
        .stdout(contains("--watch"))
        .stdout(contains("--semantic"))
        .stdout(contains("--embedder"));
}

/// GH #450: a background run (stale-on-read refresh, scheduled job) must not
/// start the engine's one-time migration repair of a large archive. It exits
/// 7 with kind migration-repair-pending and leaves the archive untouched; once
/// the migration marker is complete it no longer defers. The size guard is
/// lowered for the child process only, so an 8 KiB file counts as large.
#[test]
fn background_index_defers_migration_repair_of_a_large_unmigrated_archive() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");
    fs::File::create(&db_path).unwrap().set_len(8192).unwrap();
    let run = || {
        base_cmd(tmp.path())
            .args(["index", "--background", "--json", "--data-dir"])
            .arg(&data_dir)
            .env("CASS_INDEX_INTEGRITY_PREFLIGHT_MAX_BYTES", "4096")
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .unwrap()
    };
    let error_kind = |output: &std::process::Output| {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
            .map(|payload| payload["error"].clone())
    };

    let deferred = run();
    assert_eq!(deferred.status.code(), Some(7), "{deferred:?}");
    let error = error_kind(&deferred).expect("a JSON error envelope");
    assert_eq!(error["kind"], "migration-repair-pending", "{error}");
    assert_eq!(error["retryable"], false, "{error}");
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .contains("cass index --full"),
        "{error}"
    );
    assert_eq!(fs::metadata(&db_path).unwrap().len(), 8192);
    for suffix in [
        "-wal",
        "-fsqlite-ns-gate",
        ".pre-migration-bak",
        ".fsqlite-migration-state",
    ] {
        let mut sidecar = db_path.clone().into_os_string();
        sidecar.push(suffix);
        assert!(
            !std::path::Path::new(&sidecar).exists(),
            "a deferred run must not open the archive: {suffix} exists"
        );
    }

    // Negative control: a completed migration marker lets the run proceed
    // (this 8 KiB file is not a database, so it then fails differently).
    let mut marker = db_path.clone().into_os_string();
    marker.push(".fsqlite-migration-state");
    fs::write(
        &marker,
        br#"{"last_upgrade_version":1,"last_run_at":0,"repairs_applied":[]}"#,
    )
    .unwrap();
    let proceeded = run();
    assert_ne!(
        error_kind(&proceeded).map(|error| error["kind"].clone()),
        Some(serde_json::Value::from("migration-repair-pending")),
        "{proceeded:?}"
    );
}

#[test]
fn index_parses_semantic_flags() -> Result<(), String> {
    let cli = parse_cli_ok(
        ["cass", "index", "--semantic", "--embedder", "fastembed"],
        "parse index flags",
    );

    match cli.command {
        Some(Commands::Index {
            semantic, embedder, ..
        }) => {
            assert!(semantic, "semantic flag should be true");
            assert_eq!(embedder.as_deref(), Some("fastembed"));
            Ok(())
        }
        other => Err(format!("expected index command, got {other:?}")),
    }
}

#[test]
fn index_default_embedder_defers_to_semantic_policy() -> Result<(), String> {
    let cli = parse_cli_ok(["cass", "index", "--semantic"], "parse index flags");

    match cli.command {
        Some(Commands::Index { embedder, .. }) => {
            assert!(embedder.is_none());
            Ok(())
        }
        other => Err(format!("expected index command, got {other:?}")),
    }
}

#[test]
fn index_creates_db_and_index() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);

    let output = cmd.assert().success().get_output().stdout.clone();
    let payload: serde_json::Value = serde_json::from_slice(&output).unwrap();
    #[cfg(target_os = "linux")]
    assert!(
        payload["indexing_stats"]["bytes_written"]
            .as_u64()
            .is_some(),
        "Linux index summary must report its measured write counter"
    );
    #[cfg(not(target_os = "linux"))]
    assert!(payload["indexing_stats"].get("bytes_written").is_none());

    assert!(data_dir.join("agent_search.db").exists(), "DB created");
    // Index dir should exist
    let index_path = data_dir.join("index");
    assert!(index_path.exists(), "index dir created");
}

#[cfg(unix)]
#[test]
fn claude_prefix_redaction_change_revisits_an_unchanged_source() -> anyhow::Result<()> {
    use anyhow::Context;
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::search::privacy::{PrivacyError, PrivacySnapshot};
    use frankensqlite::compat::RowExt;
    use serde_json::{Value, json};

    let root = TempDir::new()?;
    let home = root.path();
    let data = home.join("data");
    let project = home.join(".claude/projects/-work-cass");
    fs::create_dir_all(&project)?;
    fs::create_dir_all(&data)?;
    let path = project.join("claude123.jsonl");
    let literal = "IbisSyntheticControl781346";
    // The first line becomes the shared title on both lexical documents.
    // Give the body its own control to detect duplicate message postings.
    let prompt = format!("titlecontrol\nprivacycontrol\nDB_PASSWORD={literal}\nsibling: ordinary");
    let mut input = String::new();
    for (second, (role, content)) in [("user", prompt.as_str()), ("assistant", "Normal response")]
        .into_iter()
        .enumerate()
    {
        let record = json!({
            "type": role,
            "sessionId": "claude123",
            "timestamp": format!("2026-10-30T12:00:0{second}Z"),
            "cwd": "/work/cass",
            "message": {"role": role, "content": content},
        });
        input.push_str(&record.to_string());
        input.push('\n');
    }
    fs::write(&path, &input)?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))?;
    let command = |policy: &str| {
        let mut cmd = Command::new(util::cass_bin());
        cmd.env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("share"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_SKIP_UPDATE", "1")
            .env("CASS_INDEX_REDACTION", policy)
            .env("RUST_MIN_STACK", "134217728");
        cmd
    };
    let mut original = None;
    let mut pinned = None;
    let mut published = None;
    for (policy, full) in [
        ("off", true),
        ("full", false),
        ("full", false),
        ("full", true),
    ] {
        let mut index = command(policy);
        index.args(["index", "--json"]);
        if full {
            index.arg("--full");
        }
        let result = index.output()?;
        assert!(
            result.status.success(),
            "{policy} full={full}: {}",
            result.status
        );
        let report: Value = serde_json::from_slice(&result.stdout)?;
        assert_eq!(report["indexing_stats"]["scan_had_errors"], false);
        let index_dir = coding_agent_search::search::tantivy::expected_index_dir(&data);
        let snapshot = PrivacySnapshot::for_index(&index_dir)?;
        if policy == "off" {
            pinned = Some(snapshot);
        } else {
            let old = pinned.as_ref().context("old reader")?;
            let error = old.validate().unwrap_err();
            assert!(matches!(
                error.downcast_ref::<PrivacyError>(),
                Some(PrivacyError::SnapshotInvalidated { .. })
            ));
            published.get_or_insert(snapshot).validate()?;
        }
        let storage = SqliteStorage::open(&data.join("agent_search.db"))?;
        let id: i64 = storage.raw().query_row_map(
            "SELECT id FROM conversations WHERE source_path = ?1",
            coding_agent_search::franken_sync::params![path.to_str().context("source path")?],
            |row| row.get_typed(0),
        )?;
        let rows = storage.fetch_messages(id)?;
        assert_eq!(rows.len(), 2);
        let identity = (id, rows[0].id, rows[1].id);
        assert_eq!(*original.get_or_insert(identity), identity);
        assert_eq!(rows[1].content, "Normal response");
        assert!(rows[0].content.contains("sibling: ordinary"));
        assert_eq!(rows[0].content.contains(literal), policy == "off");
        assert_eq!(rows[0].content.contains("[REDACTED]"), policy == "full");
        assert_eq!(fs::read_to_string(&path)?, input);
    }
    let original_id = original.context("original ID")?.0;
    for (query, expected_lines) in [
        ("privacycontrol", vec![1]),
        ("titlecontrol", vec![1, 2]),
        (literal, vec![]),
    ] {
        let search = command("full")
            .args([
                "search",
                query,
                "--mode",
                "lexical",
                "--no-maintenance",
                "--json",
            ])
            .output()?;
        assert!(search.status.success());
        if query != literal {
            assert!(!String::from_utf8_lossy(&search.stdout).contains(literal));
            assert!(!String::from_utf8_lossy(&search.stderr).contains(literal));
        }
        let results: Value = serde_json::from_slice(&search.stdout)?;
        let hits = results["hits"].as_array().context("lexical controls")?;
        let mut lines = Vec::new();
        for hit in hits {
            assert_eq!(hit["conversation_id"], original_id);
            lines.push(hit["line_number"].as_u64().context("hit line")?);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected_lines);
    }
    Ok(())
}

/// GH #622: the released policy replaced a whole message by its mask when it
/// held JSON that was cut off. Such a session was refused as rewritten from
/// then on. It is stored again when it grows, the text comes back in the same
/// row and can be found, and no rebuild of the search index is left to do.
#[test]
fn text_hidden_by_an_older_policy_returns_when_its_session_grows() -> anyhow::Result<()> {
    use anyhow::Context;
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use frankensqlite::compat::RowExt;
    use serde_json::{Value, json};

    let root = TempDir::new()?;
    let home = root.path();
    let data = home.join("data");
    let folder = home.join(".codex/sessions/2026/10/30");
    fs::create_dir_all(&folder)?;
    fs::create_dir_all(&data)?;
    let path =
        folder.join("rollout-2026-10-30T12-00-00-0a1b2c3d-0000-4000-8000-000000000622.jsonl");
    let cut_off = r#"returncontrol: {"status": "ok", "items": ["alpha", "be"#;
    let record = |second: usize, role: &str, text: &str| {
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        json!({
            "timestamp": format!("2026-10-30T12:00:{second:02}.000Z"),
            "type": "response_item",
            "payload": {
                "type": "message", "role": role,
                "content": [{"type": kind, "text": text}],
            },
        })
    };
    let mut lines = vec![
        json!({
            "timestamp": "2026-10-30T12:00:00.000Z", "type": "session_meta",
            "payload": {
                "id": "0a1b2c3d-0000-4000-8000-000000000622", "cwd": "/work/cass",
                "timestamp": "2026-10-30T12:00:00.000Z",
            },
        }),
        record(1, "user", "A plain question"),
        record(2, "assistant", cut_off),
    ];
    let write = |lines: &[Value], age: u64| -> anyhow::Result<()> {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&path, text)?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age))?;
        Ok(())
    };
    let run = |args: &[&str]| -> anyhow::Result<Value> {
        let output = Command::new(util::cass_bin())
            .env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("share"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_SKIP_UPDATE", "1")
            .env("RUST_MIN_STACK", "134217728")
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{args:?}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let stored = || -> anyhow::Result<Vec<(i64, String)>> {
        let storage = SqliteStorage::open(&data.join("agent_search.db"))?;
        Ok(storage.raw().query_map_collect(
            "SELECT id, content FROM messages ORDER BY idx",
            &[],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )?)
    };

    write(&lines, 7200)?;
    run(&["index", "--full", "--json"])?;
    let first = stored()?;
    assert_eq!(first.len(), 2);
    assert_eq!(first[1].1, cut_off);
    let storage = SqliteStorage::open(&data.join("agent_search.db"))?;
    storage.raw().execute_compat(
        "UPDATE messages SET content = '[REDACTED]' WHERE id = ?1",
        coding_agent_search::franken_sync::params![first[1].0],
    )?;
    drop(storage);

    lines.push(record(3, "user", "growthcontrol"));
    write(&lines, 3600)?;
    for round in ["grown", "unchanged"] {
        run(&["index", "--json"]).context(round)?;
        let rows = stored()?;
        assert_eq!(rows.len(), 3, "{round}");
        assert_eq!(rows[..2], first[..], "{round}");
        assert_eq!(rows[2].1, "growthcontrol", "{round}");
        let state = coding_agent_search::search::tantivy::expected_index_dir(&data)
            .join(".lexical-rebuild-state.json");
        if state.exists() {
            let state: Value = serde_json::from_slice(&fs::read(&state)?)?;
            assert_eq!(state["completed"], true, "{round}: a rebuild is left to do");
        }
        for (query, line) in [("returncontrol", 2), ("growthcontrol", 3)] {
            let found = run(&[
                "search",
                query,
                "--mode",
                "lexical",
                "--no-maintenance",
                "--json",
            ])?;
            let hits = found["hits"].as_array().context("hits")?;
            assert_eq!(hits.len(), 1, "{round}: {query}");
            assert!(
                hits[0]["snippet"].to_string().contains(query)
                    || hits[0]["content"].to_string().contains(query),
                "{round}: message {line}"
            );
        }
    }
    Ok(())
}

#[test]
fn cdzcl_index_idempotency_rejects_invalid_cached_payloads() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use frankensqlite::compat::RowExt;
    use serde_json::{Value, json};
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let db_path = data_dir.join("agent_search.db");
    let project = home.join(".claude/projects/-cache-shape");
    fs::create_dir_all(&project).unwrap();
    let session = project.join("cache-shape.jsonl");
    let append_message = |ordinal: usize| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&session)
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type": "user", "sessionId": "cache-shape",
                "uuid": format!("cache-shape-{ordinal}"),
                "timestamp": "2025-11-12T18:31:18.697Z",
                "cwd": home.to_string_lossy(),
                "message": {"role": "user", "content": format!("cache shape evidence {ordinal}")}
            })
        )
        .unwrap();
    };
    let command = |robot: bool, full: bool| {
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
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .args(["--db"])
            .arg(&db_path)
            .args([
                "index",
                "--no-progress-events",
                "--idempotency-key",
                "cache-shape",
            ])
            .arg("--data-dir")
            .arg(&data_dir);
        if robot {
            cmd.arg("--json");
        }
        if full {
            cmd.arg("--full");
        }
        cmd
    };
    let read_cache = || {
        let storage = FrankenStorage::open_readonly(&db_path).unwrap();
        let rows = storage
            .raw()
            .query(
                "SELECT params_hash, result_json FROM idempotency_keys WHERE key = 'cache-shape'",
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        let result = (
            rows[0].get_typed::<String>(0).unwrap(),
            rows[0].get_typed::<String>(1).unwrap(),
        );
        storage.close_without_checkpoint().unwrap();
        result
    };

    append_message(0);
    let seed = command(true, true).output().unwrap();
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let seed_payload: Value = serde_json::from_slice(&seed.stdout).unwrap();
    assert_eq!(seed_payload["success"], true);
    assert_eq!(seed_payload["messages"], 1);
    assert_eq!(seed_payload["cached"], false);
    let (params_hash, seed_json) = read_cache();
    assert_eq!(
        serde_json::from_str::<Value>(&seed_json).unwrap(),
        seed_payload
    );

    let replay = command(true, true).output().unwrap();
    assert!(replay.status.success());
    let mut expected = seed_payload.clone();
    expected["cached"] = json!(true);
    assert_eq!(
        serde_json::from_slice::<Value>(&replay.stdout).unwrap(),
        expected
    );
    let human_replay = command(false, true).output().unwrap();
    assert!(human_replay.status.success());
    assert!(human_replay.stdout.is_empty());
    assert!(String::from_utf8_lossy(&human_replay.stderr).contains("Using cached result"));
    let mismatch = command(true, false).output().unwrap();
    assert_eq!(mismatch.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("different parameters"));
    assert_eq!(read_cache(), (params_hash.clone(), seed_json));

    // Four representative shapes in both output modes; the pure unit test
    // covers the complete shape table. Only nine tiny full indexes run here.
    for (case, invalid) in ["{", "7", "[]", "null"].into_iter().enumerate() {
        append_message(case + 1);

        for robot in [false, true] {
            let storage = FrankenStorage::open(&db_path).unwrap();
            let updated = storage
                .raw()
                .execute_compat(
                    "UPDATE idempotency_keys SET result_json = ?1 WHERE key = ?2",
                    coding_agent_search::franken_sync::params![invalid, "cache-shape"],
                )
                .unwrap();
            assert_eq!(updated, 1);
            storage.close_without_checkpoint().unwrap();
            let output = command(robot, true).output().unwrap();
            assert!(
                output.status.success(),
                "invalid={invalid} robot={robot}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("Using cached result"));
            if robot {
                let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(payload["success"], true);
                assert_eq!(payload["cached"], false);
                assert_eq!(payload["messages"], case + 2);
                assert_eq!(payload["idempotency_key"], "cache-shape");
            } else {
                assert!(output.stdout.is_empty());
            }
            let storage = FrankenStorage::open_readonly(&db_path).unwrap();
            assert_eq!(storage.total_conversation_count().unwrap(), 1);
            assert_eq!(storage.total_message_count().unwrap(), case + 2);
            storage.close_without_checkpoint().unwrap();

            let (stored_hash, repaired) = read_cache();
            assert_eq!(stored_hash, params_hash);
            let repaired: Value = serde_json::from_str(&repaired).unwrap();
            assert_eq!(repaired["success"], true);
            assert_eq!(repaired["cached"], false);
            assert_eq!(repaired["messages"], case + 2);
            // A human-mode repair must persist just like a robot-mode repair.
            let replay = command(true, true).output().unwrap();
            assert!(replay.status.success());
            let mut expected = repaired;
            expected["cached"] = json!(true);
            assert_eq!(
                serde_json::from_slice::<Value>(&replay.stdout).unwrap(),
                expected
            );
        }
    }
}

/// Requires the GH459 FAD parser revision. A registry-0.2.3 run must fail this
/// acceptance check; an unpublished dependency overlay is not release proof.
#[test]
fn gh459_full_scan_repairs_cursor_workspace_without_reinserting_messages() {
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::search::model_manager::load_hash_semantic_context_strict;
    use frankensqlite::compat::RowExt;
    use serde_json::{Value, json};
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .expect("stop dotenv discovery at this isolated fixture home");
    let isolated_cmd = || {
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
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            // On Windows the default ~/.cursor/projects is the profile known
            // folder, which ignores HOME and USERPROFILE.
            .env("CASS_CURSOR_PROJECTS_ROOT", home.join(".cursor/projects"))
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728");
        cmd
    };
    let data_dir = home.join("cass-data");
    fs::create_dir_all(&data_dir).unwrap();
    let correct = home.join("parent-project/my-app");
    let wrong = home.join("parent/project/my/app");
    // Existence cannot resolve this ambiguity: both candidates exist.
    fs::create_dir_all(&correct).unwrap();
    fs::create_dir_all(&wrong).unwrap();
    let encoded_project = correct
        .to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    assert_eq!(
        encoded_project,
        wrong
            .to_string_lossy()
            .trim_start_matches(['/', '\\'])
            .replace(['/', '\\', ':'], "-")
    );
    let project = home.join(".cursor/projects").join(&encoded_project);
    let transcript_dir = project.join("agent-transcripts/gh459-session");
    fs::create_dir_all(&transcript_dir).unwrap();
    let transcript = transcript_dir.join("gh459-session.jsonl");
    fs::write(&transcript, "{\"role\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"gh459needle retained chat\"}]}}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&transcript)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let source_bytes = fs::read(&transcript).unwrap();
    let source_mtime = fs::metadata(&transcript).unwrap().modified().unwrap();
    let db_path = data_dir.join("agent_search.db");
    let storage = SqliteStorage::open(&db_path).unwrap();
    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "cursor".into(),
            name: "Cursor".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let workspace_id = storage.ensure_workspace(&wrong, None).unwrap();
    let correct_workspace_id = storage.ensure_workspace(&correct, None).unwrap();
    let canonical = Conversation {
        id: None,
        agent_slug: "cursor".into(),
        workspace: Some(wrong.clone()),
        external_id: Some("gh459-session".into()),
        title: Some("retained title".into()),
        source_path: transcript.clone(),
        started_at: Some(100_000),
        ended_at: Some(100_000),
        approx_tokens: None,
        metadata_json: json!({"source":"cursor", "cursor_format":"agent", "retained":{"canonical":true}}),
        messages: vec![Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: None,
            created_at: None,
            content: "gh459needle retained chat".into(),
            extra_json: json!({"retained":true}),
            snippets: vec![],
        }],
        source_id: "local".into(),
        origin_host: None,
    };
    let seeded = storage
        .insert_conversations_batched(&[(agent_id, Some(workspace_id), &canonical)])
        .unwrap();
    assert_eq!(seeded.len(), 1);
    let original = &seeded[0];
    let messages =
        serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap()).unwrap();
    storage.close().unwrap();

    // Observe stored measurements after the real CLI repair. Comparing every
    // non-workspace column catches accidental re-extraction or token/cost loss.
    let analytics_snapshot = |expected_workspace: Option<i64>| {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let measurements =
            [("message_metrics", 5), ("token_usage", 4)].map(|(table, workspace_column)| {
                let rows = storage
                    .raw()
                    .query(&format!("SELECT * FROM {table}"))
                    .unwrap();
                assert_eq!(rows.len(), 1, "the seeded {table} row must survive");
                let workspace: Option<i64> = rows[0].get_typed(workspace_column).unwrap();
                assert_eq!(
                    workspace,
                    if table == "message_metrics" {
                        Some(expected_workspace.unwrap_or(0))
                    } else {
                        expected_workspace
                    },
                    "{table} attribution after CLI indexing"
                );
                rows[0]
                    .values()
                    .iter()
                    .enumerate()
                    .filter(|(column, _)| *column != workspace_column)
                    .map(|(_, value)| value.clone())
                    .collect::<Vec<_>>()
            });
        let rollups = ["usage_hourly", "usage_daily", "usage_models_daily"].map(|table| {
            let rows = storage.raw().query(&format!(
                "SELECT workspace_id, message_count, content_tokens_est_total, api_tokens_total FROM {table}"
            )).unwrap();
            let mut total = [0_i64; 3];
            for row in rows {
                let amounts = [1, 2, 3].map(|column| row.get_typed::<i64>(column).unwrap());
                assert!(
                    amounts.iter().all(|amount| *amount >= 0),
                    "{table} must not contain negative measurements"
                );
                if amounts.iter().any(|amount| *amount > 0) {
                    assert_eq!(
                        row.get_typed::<i64>(0).unwrap(),
                        expected_workspace.unwrap_or(0),
                        "{table} must attribute activity to the current workspace"
                    );
                }
                for (sum, amount) in total.iter_mut().zip(amounts) {
                    *sum += amount;
                }
            }
            assert_eq!(total[0], 1, "{table} must preserve the one actual message");
            total
        });
        storage.close().unwrap();
        (measurements, rollups)
    };
    let original_analytics = analytics_snapshot(Some(workspace_id));

    let run_index = |canonical_only: bool, semantic: bool| {
        let mut cmd = isolated_cmd();
        cmd.env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .args(["index", "--full", "--json", "--data-dir"])
            .arg(&data_dir)
            .timeout(Duration::from_secs(180));
        if canonical_only {
            cmd.arg("--force-rebuild");
        }
        if semantic {
            cmd.args(["--semantic", "--embedder", "hash"]);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "index failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let search_payload = |mode: &str, workspace: Option<&std::path::Path>| {
        let mut cmd = isolated_cmd();
        cmd.env("CASS_AUTO_REFRESH", "0")
            .env("CASS_SEMANTIC_EMBEDDER", "hash")
            .args([
                "search",
                "gh459needle",
                "--agent",
                "cursor",
                "--mode",
                mode,
                "--no-maintenance",
                "--json",
                "--robot-meta",
                "--data-dir",
            ])
            .arg(&data_dir)
            .timeout(Duration::from_secs(30));
        if let Some(workspace) = workspace {
            cmd.arg("--workspace").arg(workspace);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "search failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let search_count = |workspace: Option<&std::path::Path>| {
        search_payload("lexical", workspace)["hits"]
            .as_array()
            .expect("search hits")
            .len()
    };
    let semantic_debts = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.raw().query("SELECT value FROM meta WHERE key IN ('semantic_fast_identity_rebuild_v1', 'semantic_quality_identity_rebuild_v1') ORDER BY key").unwrap();
        let debts: Vec<String> = rows.iter().map(|row| row.get_typed(0).unwrap()).collect();
        storage.close().unwrap();
        debts
    };
    let assert_hash_ready = || {
        let setup = load_hash_semantic_context_strict(&data_dir, &db_path);
        assert!(
            setup.availability.can_search(),
            "hash vector admission: {:?}",
            setup.availability
        );
        let context = setup.context.expect("actual hash vector context");
        assert_eq!(
            context
                .artifacts
                .iter()
                .map(|artifact| artifact.index().record_count())
                .sum::<usize>(),
            1
        );
    };
    // A certified generation stays admitted while it catches up (c72b890f), and
    // each candidate is checked against its canonical row. This session has
    // moved to another workspace, so no search may return its old vector.
    let assert_old_vector_withheld = || {
        for workspace in [None, Some(correct.as_path()), Some(wrong.as_path())] {
            let payload = search_payload("semantic", workspace);
            assert_eq!(payload["hits"], json!([]), "{workspace:?}: {payload}");
            assert_eq!(
                payload["_meta"]["semantic_coverage"]["status"], "partial",
                "{workspace:?}: {payload}"
            );
        }
    };
    run_index(true, true);
    assert_eq!(analytics_snapshot(Some(workspace_id)), original_analytics);
    assert_hash_ready();
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search_count(Some(&wrong)),
        1,
        "legacy association must really be published"
    );
    assert_eq!(search_count(Some(&correct)), 0);
    let sidecar = project.join(".workspace-trusted");
    fs::write(&sidecar, json!({"workspacePath":correct}).to_string()).unwrap();
    fs::File::options()
        .write(true)
        .open(&sidecar)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let mut trusted_debts = Vec::new();
    for replay in 0..2 {
        run_index(false, false);
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.list_conversations(10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(original.conversation_id));
        assert_eq!(rows[0].workspace.as_ref(), Some(&correct));
        let current_workspace: i64 = storage
            .raw()
            .query("SELECT workspace_id FROM conversations")
            .unwrap()[0]
            .get_typed(0)
            .unwrap();
        assert_eq!(current_workspace, correct_workspace_id);
        assert_eq!(rows[0].metadata_json["retained"]["canonical"], true);
        assert_eq!(
            rows[0].metadata_json["cursor_workspace_attribution"],
            "workspace_trusted"
        );
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap())
                .unwrap(),
            messages
        );
        storage.close().unwrap();
        assert_eq!(
            analytics_snapshot(Some(current_workspace)),
            original_analytics
        );
        assert_eq!(search_count(Some(&correct)), 1);
        assert_eq!(search_count(Some(&wrong)), 0);
        assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
        assert_eq!(
            fs::metadata(&transcript).unwrap().modified().unwrap(),
            source_mtime
        );
        let debts = semantic_debts();
        assert_eq!(debts.len(), 2);
        assert_ne!(debts[0], "complete");
        assert_eq!(debts[0], debts[1]);
        if replay == 0 {
            trusted_debts = debts;
        } else {
            assert_eq!(debts, trusted_debts);
        }
        assert_old_vector_withheld();
        let hybrid = search_payload("hybrid", Some(&correct));
        assert_eq!(hybrid["hits"].as_array().unwrap().len(), 1, "{hybrid}");
        assert_eq!(
            hybrid["_meta"]["semantic_coverage"]["status"], "partial",
            "a lagging semantic half must be reported: {hybrid}"
        );
    }
    run_index(false, true);
    assert_hash_ready();
    assert_eq!(
        analytics_snapshot(Some(correct_workspace_id)),
        original_analytics
    );
    assert_eq!(
        semantic_debts(),
        vec!["complete".to_string(), trusted_debts[1].clone()],
        "fast publication must retain quality-tier debt"
    );
    assert_eq!(
        search_payload("semantic", Some(&correct))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    fs::write(&sidecar, "{malformed").unwrap();
    fs::File::options()
        .write(true)
        .open(&sidecar)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let mut unresolved_debts = Vec::new();
    for replay in 0..2 {
        run_index(false, false);
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.list_conversations(10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(original.conversation_id));
        assert_eq!(rows[0].workspace, None);
        assert_eq!(
            rows[0].metadata_json["cursor_workspace_attribution"],
            "unresolved"
        );
        assert_eq!(rows[0].metadata_json["retained"]["canonical"], true);
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap())
                .unwrap(),
            messages
        );
        storage.close().unwrap();
        assert_eq!(analytics_snapshot(None), original_analytics);
        assert_eq!(search_count(Some(&correct)), 0);
        assert_eq!(search_count(Some(&wrong)), 0);
        assert_eq!(search_count(None), 1);
        assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
        assert_eq!(
            fs::metadata(&transcript).unwrap().modified().unwrap(),
            source_mtime
        );
        let debts = semantic_debts();
        assert_eq!(debts.len(), 2);
        assert_eq!(debts[0], debts[1]);
        assert_ne!(debts[0], "complete");
        assert_ne!(debts, trusted_debts);
        if replay == 0 {
            unresolved_debts = debts;
        } else {
            assert_eq!(debts, unresolved_debts);
        }
        assert_old_vector_withheld();
    }
    run_index(false, true);
    assert_hash_ready();
    assert_eq!(
        semantic_debts(),
        vec!["complete".to_string(), unresolved_debts[1].clone()]
    );
    assert_eq!(
        search_payload("semantic", Some(&correct))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        search_payload("semantic", None)["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let storage = SqliteStorage::open_readonly(&db_path).unwrap();
    assert_eq!(
        storage.list_conversations(10, 0).unwrap()[0].id,
        Some(original.conversation_id)
    );
    assert_eq!(
        serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap()).unwrap(),
        messages
    );
    storage.close().unwrap();
    assert_eq!(analytics_snapshot(None), original_analytics);
    assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
    assert_eq!(
        fs::metadata(&transcript).unwrap().modified().unwrap(),
        source_mtime
    );
}

#[test]
fn full_index_worker_overrides_the_linux_default_stack_for_franken_open()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir)?;

    // The ordinary integration harness uses a 16 MiB RUST_MIN_STACK. Pin the
    // production Linux default here so this child reproduces the debug-build
    // FrankenStorage::open overflow unless cass explicitly sizes its index
    // worker thread.
    let mut cmd = base_cmd(tmp.path());
    cmd.env("RUST_MIN_STACK", (2 * 1024 * 1024).to_string())
        .arg("index")
        .arg("--full")
        .arg("--json")
        .arg("--no-progress-events")
        .arg("--data-dir")
        .arg(&data_dir);
    let output = cmd.output()?;

    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "full index should survive FrankenStorage::open on its explicitly sized worker: status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ))
        .into());
    }

    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    if payload.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(
            std::io::Error::other(format!("full index did not report success: {payload}")).into(),
        );
    }
    if !data_dir.join("agent_search.db").is_file() {
        return Err(
            std::io::Error::other("full index did not create the canonical archive").into(),
        );
    }

    Ok(())
}

#[test]
#[serial]
fn index_watch_once_skips_advisory_locked_active_source_without_quarantine() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let source_dir = tmp.path().join("amp");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&source_dir).unwrap();
    let source_path = source_dir.join("thread-active-source.json");
    fs::write(
        &source_path,
        r#"{"id":"thread-active-source","messages":[{"role":"user","text":"still being written","createdAt":1700000000100}]}"#,
    )
    .unwrap();
    let locked_source = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&source_path)
        .unwrap();
    locked_source.lock_exclusive().unwrap();

    let output = base_cmd(tmp.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--watch-once",
            source_path.to_str().unwrap(),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --watch-once");
    assert!(
        output.status.success(),
        "watch-once should skip active source successfully: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("watch-once JSON payload");
    assert_eq!(
        payload.get("conversations").and_then(|v| v.as_i64()),
        Some(0)
    );
    assert!(
        !data_dir
            .join("quarantine/watch_ingest_poison.jsonl")
            .exists(),
        "active source skip must not create watch poison quarantine"
    );

    locked_source.unlock().unwrap();
}

#[test]
#[serial]
fn index_json_warns_for_disabled_sources_agents() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join(".config").join("cass");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("sources.toml"),
        "disabled_agents = [\"claude-code\", \"codex\"]\n",
    )?;

    let mut cmd = base_cmd(tmp.path());
    cmd.arg("index")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--json")
        .arg("--no-progress-events");

    let output = cmd.output()?;
    if !output.status.success() {
        return Err(format!(
            "cass index should still succeed when connectors are excluded\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        format!(
            "index stdout is not JSON: {err}\nstdout: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })?;
    if stdout.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(format!("index stdout should report success=true: {stdout}").into());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let exclusion_event = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| {
            event.get("event").and_then(serde_json::Value::as_str) == Some("indexing_exclusions")
        })
        .ok_or_else(|| format!("missing indexing_exclusions event in stderr:\n{stderr}"))?;

    let expected_disabled_agents = serde_json::json!(["claude", "codex"]);
    if exclusion_event.get("disabled_agents") != Some(&expected_disabled_agents) {
        return Err(format!(
            "disabled_agents should be {expected_disabled_agents}: {exclusion_event}"
        )
        .into());
    }
    let disabled_connectors = exclusion_event
        .get("disabled_connectors")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing disabled_connectors array: {exclusion_event}"))?;
    if !disabled_connectors
        .iter()
        .any(|value| value.as_str() == Some("claude"))
    {
        return Err(format!(
            "claude-code alias should surface the disabled claude connector factory: {exclusion_event}"
        )
        .into());
    }
    if !disabled_connectors
        .iter()
        .any(|value| value.as_str() == Some("codex"))
    {
        return Err(
            format!("codex connector should be listed as disabled: {exclusion_event}").into(),
        );
    }
    let disabled_index_agents = exclusion_event
        .get("disabled_index_agents")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing disabled_index_agents array: {exclusion_event}"))?;
    if !disabled_index_agents
        .iter()
        .any(|value| value.as_str() == Some("claude_code"))
    {
        return Err(format!(
            "diagnostic should also surface the indexed claude_code agent slug: {exclusion_event}"
        )
        .into());
    }
    let expected_commands = serde_json::json!([
        "cass sources agents include claude",
        "cass sources agents include codex"
    ]);
    if exclusion_event.get("reenable_commands") != Some(&expected_commands) {
        return Err(
            format!("reenable_commands should be {expected_commands}: {exclusion_event}").into(),
        );
    }

    Ok(())
}

#[test]
fn index_full_rebuilds() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // First run
    let mut cmd1 = base_cmd(tmp.path());
    cmd1.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);
    cmd1.assert().success();

    // Second run with --full
    let mut cmd2 = base_cmd(tmp.path());
    cmd2.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd2.assert().success();
}

/// zp0fp (GH #374): `index --full` over an archive whose SQLite header is
/// destroyed refuses as data corruption (exit 5, kind `storage`, not
/// retryable), routes to the doctor recovery that can rebuild from a verified
/// raw mirror instead of an external `sqlite3 '.recover'`, and leaves the
/// archive's bytes untouched. Before: exit 9, kind `index`, retryable, and a
/// suggestion to bypass the guard.
#[test]
fn index_refuses_a_malformed_archive_with_the_doctor_recovery_route() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    base_cmd(tmp.path())
        .args(["index", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    let db_path = data_dir.join("agent_search.db");
    let mut damaged = fs::read(&db_path).unwrap();
    damaged[..100].fill(0);
    fs::write(&db_path, &damaged).unwrap();

    let output = base_cmd(tmp.path())
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    // A failed `index --json` run reports through its own result payload
    // (`success: false` with top-level `kind`/`retryable` and the message in
    // `error`); failures before the run use the `{"error": {...}}` envelope.
    let error = String::from_utf8_lossy(&output.stderr)
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find_map(|payload| match &payload["error"] {
            serde_json::Value::Object(_) => Some(payload["error"].clone()),
            serde_json::Value::String(message) if payload["kind"].is_string() => {
                Some(serde_json::json!({
                    "kind": payload["kind"],
                    "retryable": payload["retryable"],
                    "message": message,
                }))
            }
            _ => None,
        })
        .expect("a JSON error report");
    assert_eq!(error["kind"], "storage", "{error}");
    assert_eq!(error["retryable"], false, "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("malformed"), "{message}");
    assert!(message.contains("cass doctor --fix --json"), "{message}");
    assert!(
        message.contains("cass doctor repair --dry-run --json"),
        "{message}"
    );
    assert!(!message.contains(".recover'"), "{message}");
    assert_eq!(
        fs::read(&db_path).unwrap(),
        damaged,
        "the refusal must leave the archive untouched"
    );
}

#[test]
fn index_watch_once_triggers() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let dummy_path = data_dir.join("dummy.txt");
    fs::write(&dummy_path, "dummy content").unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args([
        "index",
        "--watch-once",
        dummy_path.to_str().unwrap(),
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd.assert().success();
}

#[test]
fn index_refresh_data_dir_scopes_rebuild_semantic_and_watch_once_controls() -> Result<(), String> {
    let cli = parse_cli_ok(
        [
            "cass",
            "index",
            "--data-dir",
            "/cass/custom-data",
            "--full",
            "--force-rebuild",
            "--semantic",
            "--build-hnsw",
            "--watch-once",
            "/sessions/one.jsonl,/sessions/two.jsonl",
            "--json",
        ],
        "parse scoped refresh controls",
    );

    match cli.command {
        Some(Commands::Index {
            data_dir: Some(data_dir),
            full: true,
            force_rebuild: true,
            semantic: true,
            build_hnsw: true,
            watch_once: Some(paths),
            json: true,
            ..
        }) => {
            assert_eq!(data_dir, std::path::PathBuf::from("/cass/custom-data"));
            assert_eq!(
                paths,
                vec![
                    std::path::PathBuf::from("/sessions/one.jsonl"),
                    std::path::PathBuf::from("/sessions/two.jsonl"),
                ]
            );
            Ok(())
        }
        other => Err(format!(
            "expected data-dir scoped index refresh controls, got {other:?}"
        )),
    }
}

#[test]
fn index_refresh_progress_controls_remain_scoped_to_data_dir() -> Result<(), String> {
    let cli = parse_cli_ok(
        [
            "cass",
            "index",
            "--data-dir",
            "/cass/refresh-data",
            "--full",
            "--idempotency-key",
            "refresh-window-42",
            "--progress-interval-ms",
            "125",
            "--no-progress-events",
            "--json",
        ],
        "parse data-dir scoped refresh progress controls",
    );

    match cli.command {
        Some(Commands::Index {
            data_dir: Some(data_dir),
            full: true,
            idempotency_key: Some(idempotency_key),
            progress_interval_ms: 125,
            no_progress_events: true,
            json: true,
            ..
        }) => {
            assert_eq!(data_dir, std::path::PathBuf::from("/cass/refresh-data"));
            assert_eq!(idempotency_key, "refresh-window-42");
            Ok(())
        }
        other => Err(format!(
            "expected data-dir scoped refresh progress controls, got {other:?}"
        )),
    }
}

#[test]
fn index_robot_trace_ingest_flag_parses_for_perf_bisection() -> Result<(), String> {
    let cli = parse_cli_ok(
        ["cass", "index", "--json", "--robot-trace-ingest"],
        "parse ingest trace control",
    );

    match cli.command {
        Some(Commands::Index {
            json: true,
            robot_trace_ingest: true,
            ..
        }) => Ok(()),
        other => Err(format!(
            "expected index --robot-trace-ingest to parse, got {other:?}"
        )),
    }
}

#[test]
#[serial]
fn index_robot_trace_ingest_emits_batch_ndjson_with_lookup_counters()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write as _;

    let tmp = TempDir::new()?;
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir)?;
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    let session = make_codex_session(
        &codex_home,
        "2026/05/13",
        "rollout-trace-ingest.jsonl",
        "trace_ingest_probe",
    );
    age_closed_session(&session);

    let mut seed = base_cmd(home);
    seed.args([
        "index",
        "--full",
        "--json",
        "--no-progress-events",
        "--data-dir",
    ])
    .arg(&data_dir);
    let seed_output = seed.output()?;
    assert!(
        seed_output.status.success(),
        "seed index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&seed_output.stdout),
        String::from_utf8_lossy(&seed_output.stderr)
    );

    let mut traced = base_cmd(home);
    traced
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--robot-trace-ingest",
            "--data-dir",
        ])
        .arg(&data_dir);
    // The scheduler's nightly census reuses an unchanged completed file
    // (GH #472) and must not invent an ingestion trace. An explicit --full,
    // used below, rereads every source.
    let mut census = base_cmd(home);
    census
        .env("CASS_NIGHTLY_RECONCILIATION", "1")
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--robot-trace-ingest",
            "--data-dir",
        ])
        .arg(&data_dir);
    let unchanged_output = census.output()?;
    assert!(
        unchanged_output.status.success(),
        "unchanged index should succeed: {}",
        String::from_utf8_lossy(&unchanged_output.stderr)
    );
    let unchanged_payload: serde_json::Value = serde_json::from_slice(&unchanged_output.stdout)?;
    assert_eq!(unchanged_payload["messages"], 2);
    assert!(
        !String::from_utf8_lossy(&unchanged_output.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|line| line["event"] == "ingest_batch"),
        "unchanged source must not fabricate an ingest batch: {}",
        String::from_utf8_lossy(&unchanged_output.stderr)
    );
    let mut session_file = OpenOptions::new().append(true).open(&session)?;
    writeln!(
        session_file,
        "{}",
        serde_json::json!({
            "timestamp": (chrono::Utc::now() + chrono::Duration::seconds(3)).to_rfc3339(),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "trace_ingest_appended_message" }]
            }
        })
    )?;
    drop(session_file);
    age_closed_session(&session);
    let traced_output = traced.output()?;
    let stdout = String::from_utf8_lossy(&traced_output.stdout);
    let stderr = String::from_utf8_lossy(&traced_output.stderr);
    assert!(
        traced_output.status.success(),
        "traced index should succeed. stdout: {stdout}, stderr: {stderr}"
    );

    let payload: serde_json::Value = serde_json::from_slice(&traced_output.stdout)?;
    assert_eq!(
        payload.get("success").and_then(|value| value.as_bool()),
        Some(true)
    );
    assert_eq!(payload["messages"], 3);

    let trace = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|line| line.get("event").and_then(|value| value.as_str()) == Some("ingest_batch"))
        .ok_or_else(|| format!("stderr should contain ingest_batch trace JSON; got: {stderr}"))?;
    assert_eq!(trace["status"], "ok");
    assert_eq!(trace["inserted_messages"], 1);
    assert_eq!(
        trace["lexical_strategy"],
        "deferred_authoritative_db_rebuild"
    );
    assert!(
        trace["batch_n"].as_u64().unwrap_or_default() >= 1,
        "trace must include a stable batch number: {trace}"
    );
    assert!(
        trace["batch_conversations"].as_u64().unwrap_or_default() >= 1,
        "trace must include at least one normalized conversation: {trace}"
    );
    assert!(
        trace["batch_msgs"].as_u64().unwrap_or_default() >= 2,
        "trace must include normalized message count: {trace}"
    );
    assert!(
        trace["wall_ms"].as_u64().is_some(),
        "trace must include elapsed wall time: {trace}"
    );
    assert!(
        trace["lookups_against_global"].as_u64().is_some(),
        "trace must include global lookup work proxy: {trace}"
    );
    let lookup_trace = trace
        .get("lookup_trace")
        .and_then(|value| value.as_object())
        .ok_or_else(|| format!("lookup_trace object missing from trace: {trace}"))?;
    for field in [
        "exact_idx_probes",
        "bounded_lookup_queries",
        "full_scan_queries",
        "rows_materialized",
    ] {
        assert!(
            lookup_trace
                .get(field)
                .and_then(|value| value.as_u64())
                .is_some(),
            "lookup_trace.{field} must be numeric: {trace}"
        );
    }

    Ok(())
}

#[test]
fn index_json_reports_entrypoint_contract_for_incremental_and_watch_once()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir)?;

    let mut incremental = base_cmd(tmp.path());
    incremental.args([
        "index",
        "--data-dir",
        data_dir.to_string_lossy().as_ref(),
        "--json",
    ]);
    let incremental_output = incremental.output()?;
    let incremental_stdout = String::from_utf8_lossy(&incremental_output.stdout);
    let incremental_stderr = String::from_utf8_lossy(&incremental_output.stderr);
    assert!(
        incremental_output.status.success(),
        "incremental index should succeed. stdout: {incremental_stdout}, stderr: {incremental_stderr}"
    );
    let incremental_payload: serde_json::Value =
        serde_json::from_slice(&incremental_output.stdout)?;
    assert_eq!(incremental_payload["entrypoint"]["kind"], "incremental");
    assert_eq!(
        incremental_payload["entrypoint"]["migration_state"],
        "tin8o_entrypoint_observed"
    );
    assert_eq!(
        incremental_payload["entrypoint"]["watch_once_path_count"],
        0
    );

    let dummy_path = data_dir.join("entrypoint-watch-once.txt");
    fs::write(&dummy_path, "watch once entrypoint")?;
    let mut watch_once = base_cmd(tmp.path());
    watch_once.args([
        "index",
        "--watch-once",
        dummy_path.to_string_lossy().as_ref(),
        "--data-dir",
        data_dir.to_string_lossy().as_ref(),
        "--json",
    ]);
    let watch_once_output = watch_once.output()?;
    let watch_stdout = String::from_utf8_lossy(&watch_once_output.stdout);
    let watch_stderr = String::from_utf8_lossy(&watch_once_output.stderr);
    assert!(
        watch_once_output.status.success(),
        "watch-once index should succeed. stdout: {watch_stdout}, stderr: {watch_stderr}"
    );
    let watch_once_payload: serde_json::Value = serde_json::from_slice(&watch_once_output.stdout)?;
    assert_eq!(watch_once_payload["entrypoint"]["kind"], "watch_once");
    assert_eq!(watch_once_payload["entrypoint"]["watch_once_path_count"], 1);
    assert_eq!(watch_once_payload["entrypoint"]["watch"], false);

    Ok(())
}

#[test]
fn index_force_rebuild_flag() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args([
        "index",
        "--force-rebuild",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd.assert().success();
    assert!(data_dir.join("agent_search.db").exists());
}

#[test]
fn index_handles_existing_schema_13_db() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    // Seed an existing DB and force schema_version=13 to guard against
    // regressions where v13 is treated as unsupported.
    let storage = SqliteStorage::open(&db_path).expect("seed sqlite db");
    storage
        .raw()
        .execute("UPDATE meta SET value = '13' WHERE key = 'schema_version'")
        .expect("set schema_version to 13");
    drop(storage);

    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);

    let output = cmd.output().expect("run index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "index should succeed for existing schema v13 db. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stderr.contains("unsupported schema version 13"),
        "stderr should not contain schema-v13 rejection. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("index --json should emit valid JSON");
    assert_eq!(payload.get("success").and_then(|v| v.as_bool()), Some(true));
}

/// Gives a finished fixture session the mtime of a closed one.
///
/// A transcript written within the active-session window (120 s by default)
/// counts as still being written (f9d7a0a80, 90e68ceac): its source is read
/// again on every run and the scan watermark is held back.
fn age_closed_session(path: &std::path::Path) {
    fs::File::open(path)
        .and_then(|file| {
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))
        })
        .unwrap();
}

/// Creates a Codex session file with the modern envelope format.
fn codex_iso_timestamp(ts_ms: u64) -> String {
    let ts_ms_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp_millis(ts_ms_i64)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339()
}

fn make_codex_session(
    root: &std::path::Path,
    date_path: &str,
    filename: &str,
    content: &str,
) -> std::path::PathBuf {
    let sessions = root.join(format!("sessions/{date_path}"));
    fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join(filename);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let workspace = root.to_string_lossy();
    let lines = [
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts),
            "type": "session_meta",
            "payload": {
                "id": filename,
                "cwd": workspace,
                "cli_version": "0.42.0"
            }
        }),
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts + 1_000),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": content }]
            }
        }),
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts + 2_000),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "text", "text": format!("{content}_response") }]
            }
        }),
    ];
    let mut sample = String::new();
    for line in lines {
        sample.push_str(&serde_json::to_string(&line).unwrap());
        sample.push('\n');
    }
    fs::write(&file, sample).unwrap();
    file
}

#[test]
fn gh596_schema_preflight_and_refusals_preserve_the_selected_archive() -> anyhow::Result<()> {
    use anyhow::Context;
    use coding_agent_search::franken_sync::compat::{ConnectionExt, ParamValue};
    use coding_agent_search::storage::sqlite::CURRENT_SCHEMA_VERSION;
    use serde_json::Value;

    let tmp = TempDir::new()?;
    let home = tmp.path();
    fs::write(home.join(".env"), "")?;
    let data_dir = home.join("private data");
    fs::create_dir(&data_dir)?;
    let db_path = home.join("external archive.db");
    let run = |args: &[&str]| {
        base_cmd(home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .arg("--db")
            .arg(&db_path)
            .args(args)
            .args(["--json", "--data-dir"])
            .arg(&data_dir)
            .output()
    };
    let bundle = || -> std::io::Result<_> {
        let mut files = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let mut path = db_path.as_os_str().to_owned();
            path.push(suffix);
            files.push(match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            });
        }
        Ok(files)
    };
    let storage = SqliteStorage::open(&db_path)?;
    storage.raw().execute_compat(
        "INSERT INTO _schema_migrations(version, name) VALUES (?1, 'future_step')",
        &[ParamValue::from(CURRENT_SCHEMA_VERSION + 1)],
    )?;
    storage.close()?;
    let before = bundle()?;
    assert!(before.first().is_some_and(Option::is_some));
    for (surface, field) in [("status", "database"), ("health", "db")] {
        let output = run(&[surface])?;
        let payload: Value = serde_json::from_slice(&output.stdout)?;
        let schema = &payload[field]["schema"];
        assert_eq!(schema["meta_version"], CURRENT_SCHEMA_VERSION);
        assert_eq!(schema["migration_version"], CURRENT_SCHEMA_VERSION + 1);
        assert_eq!(schema["status"], "newer_than_supported");
        let commands = payload["recommended_commands"]
            .as_array()
            .context("expected recommendations")?;
        assert_eq!(commands.len(), 1);
        let recommendation = commands.first().context("missing schema check")?;
        assert_eq!(recommendation["safety"], "read-only");
        let command = recommendation["command"]
            .as_str()
            .context("missing command")?;
        assert!(command.contains("external archive.db"));
        assert!(command.contains("private data"));
        assert_eq!(bundle()?, before);
    }
    let refused = run(&["index", "--no-progress-events"])?;
    assert_eq!(refused.status.code(), Some(5), "{refused:?}");
    // A started index run writes one result to stdout. With progress events
    // disabled there is no second structured error on stderr.
    let result: Value = serde_json::from_slice(&refused.stdout)?;
    assert_eq!(result["success"], false);
    assert_eq!(result["kind"], "archive-schema-too-new");
    assert_eq!(result["retryable"], false);
    let hint = result["hint"].as_str().context("missing version hint")?;
    assert!(hint.contains("external archive.db"));
    assert!(hint.contains("private data"));
    assert_eq!(bundle()?, before);
    assert!(!data_dir.join("agent_search.db").exists());
    Ok(())
}

/// GH #586: a targeted watch must preserve the complete older generation and
/// canonical archive until an authoritative schema repair is requested.
#[test]
fn gh586_targeted_watch_refuses_stale_schema_before_mutating_archive_or_generation() {
    use coding_agent_search::search::tantivy::{
        expected_index_dir, validated_searchable_index_summary,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let db_path = data_dir.join("agent_search.db");
    let codex_home = home.join(".codex");
    let selected = make_codex_session(
        &codex_home,
        "2026/11/05",
        "rollout-unicode-selected.jsonl",
        "selected сервер before update",
    );
    let unrelated = make_codex_session(
        &codex_home,
        "2026/11/05",
        "rollout-unicode-unselected.jsonl",
        "unselected привет retained",
    );
    base_cmd(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .assert()
        .success();
    let index_path = expected_index_dir(&data_dir);
    assert_eq!(
        validated_searchable_index_summary(&index_path)
            .unwrap()
            .docs,
        4
    );

    let archive_snapshot = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        assert_eq!(storage.total_conversation_count().unwrap(), 2);
        assert_eq!(storage.total_message_count().unwrap(), 4);
        let conversations: Vec<_> = storage
            .list_conversations(10, 0)
            .unwrap()
            .into_iter()
            .map(|conversation| {
                let id = conversation.id.unwrap();
                (
                    id,
                    conversation.source_path,
                    serde_json::to_value(storage.fetch_messages(id).unwrap()).unwrap(),
                )
            })
            .collect();
        storage.close().unwrap();
        conversations
    };
    let archive_before = archive_snapshot();
    fs::write(
        index_path.join("schema_hash.json"),
        br#"{"schema_hash":"quill-fslx-schema-v9-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}"#,
    )
    .unwrap();
    let lexical_snapshot = || {
        walkdir::WalkDir::new(data_dir.join("index"))
            .into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path().strip_prefix(&data_dir).unwrap().to_path_buf();
                let bytes = entry
                    .file_type()
                    .is_file()
                    .then(|| fs::read(entry.path()).unwrap());
                (path, bytes)
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let lexical_before = lexical_snapshot();
    // A real changed source would overwrite its canonical messages if startup
    // reached ingestion. The unrelated conversation must also remain indexed.
    make_codex_session(
        &codex_home,
        "2026/11/05",
        "rollout-unicode-selected.jsonl",
        "selected сервер changed after upgrade",
    );
    let selected_bytes = fs::read(&selected).unwrap();
    let unrelated_bytes = fs::read(&unrelated).unwrap();
    for watch in [false, true] {
        let mut command = base_cmd(home);
        command.arg("index");
        if watch {
            command.arg("--watch");
        }
        let output = command
            .arg("--watch-once")
            .arg(&selected)
            .args(["--json", "--no-progress-events", "--data-dir"])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "watch={watch}: {output:?}");
        assert!(stderr.contains("cass index --full --json"), "{stderr}");
        assert_eq!(lexical_snapshot(), lexical_before, "watch={watch}");
        assert_eq!(archive_snapshot(), archive_before, "watch={watch}");
        assert_eq!(fs::read(&selected).unwrap(), selected_bytes);
        assert_eq!(fs::read(&unrelated).unwrap(), unrelated_bytes);
    }
}

/// GH #586: an ASCII-only lexical derivative must rebuild from the canonical
/// archive after the Unicode sentinel changes, even without source files.
#[test]
fn unicode_lexical_schema_upgrade_rebuilds_from_canonical_archive() {
    use coding_agent_search::search::query::{FieldMask, SearchClient, SearchFilters};
    use coding_agent_search::search::tantivy::{
        SCHEMA_HASH, TantivyIndex, expected_index_dir, validated_searchable_index_summary,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let db_path = data_dir.join("agent_search.db");
    let source = make_codex_session(
        &home.join(".codex"),
        "2026/11/05",
        "rollout-unicode-rebuild.jsonl",
        "İİ 🌎 Проверь сервер и перезапусти nginx. Привет, как дела? Hello world",
    );
    let source_bytes = fs::read(&source).unwrap();
    let run_full_index = || {
        base_cmd(home)
            .args([
                "index",
                "--full",
                "--json",
                "--no-progress-events",
                "--data-dir",
            ])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .assert()
            .success();
    };
    run_full_index();

    let archive_snapshot = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let conversations = storage.list_conversations(10, 0).unwrap();
        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        let id = conversation.id.expect("archived conversation identity");
        let snapshot = (
            (
                storage.total_conversation_count().unwrap(),
                storage.total_message_count().unwrap(),
            ),
            id,
            conversation.source_path.clone(),
            serde_json::to_value(storage.fetch_messages(id).unwrap()).unwrap(),
        );
        storage.close().unwrap();
        snapshot
    };
    let before = archive_snapshot();
    assert_eq!(before.0, (1, 2));

    let index_path = expected_index_dir(&data_dir);
    assert_eq!(index_path.file_name().unwrap(), "v9-quill");
    fs::rename(&index_path, home.join("unicode-index-before-simulation")).unwrap();
    let mut stale_index = TantivyIndex::open_or_create(&index_path).unwrap();
    let ascii_only = util::ConversationFixtureBuilder::new("codex")
        .title("ASCII-only derivative")
        .source_path(&before.2)
        .messages(2)
        .with_content(0, "nginx Hello world")
        .with_content(1, "nginx Hello world response")
        .build_normalized();
    stale_index.add_conversation(&ascii_only).unwrap();
    stale_index.commit().unwrap();
    assert_eq!(stale_index.doc_count().unwrap(), 2);
    drop(stale_index);
    {
        let reader = SearchClient::open(&index_path, None)
            .expect("open simulated ASCII-only derivative")
            .expect("simulated derivative exists");
        assert!(
            reader
                .search("сервер", SearchFilters::default(), 10, 0, FieldMask::FULL)
                .unwrap()
                .is_empty(),
            "the old lexical derivative must reproduce the missing Cyrillic hits"
        );
        assert_eq!(
            reader
                .search("nginx", SearchFilters::default(), 10, 0, FieldMask::FULL)
                .unwrap()
                .len(),
            2,
            "the simulated derivative must still serve its ASCII postings"
        );
    }
    fs::write(
        index_path.join("schema_hash.json"),
        br#"{"schema_hash":"quill-fslx-schema-v9-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}"#,
    )
    .unwrap();
    let stale_schema = validated_searchable_index_summary(&index_path)
        .expect_err("the previous schema sentinel must require a rebuild");
    assert!(
        format!("{stale_schema:#}").contains("lexical artifact schema mismatch"),
        "expected rejection of the old tokenizer sentinel: {stale_schema:#}"
    );

    let before_refusal = fs::read(&db_path).unwrap();
    let refused = base_cmd(home)
        .args([
            "search",
            "nginx",
            "--mode",
            "lexical",
            "--no-maintenance",
            "--json",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(5), "{refused:?}");
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "maintenance-required");
    // GH #596: the tokenizer changed, not the database schema, so the hint
    // names the version change and the rebuild instead of `status --json`.
    let hint = error["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("different cass version"), "{hint}");
    assert!(hint.contains("index --full"), "{hint}");
    assert!(hint.contains(data_dir.to_str().unwrap()), "{hint}");
    assert_eq!(fs::read(&db_path).unwrap(), before_refusal);
    assert!(validated_searchable_index_summary(&index_path).is_err());

    // Keep the transcript intact outside every connector root. The second
    // index run can recover its Unicode words only from agent_search.db.
    let parked = TempDir::new().unwrap();
    let parked_source = parked.path().join("original-session.jsonl");
    fs::rename(&source, &parked_source).unwrap();
    assert!(!source.exists());
    run_full_index();

    assert_eq!(archive_snapshot(), before, "canonical archive must survive");
    assert_eq!(fs::read(&parked_source).unwrap(), source_bytes);
    let marker: serde_json::Value =
        serde_json::from_slice(&fs::read(index_path.join("schema_hash.json")).unwrap()).unwrap();
    assert_eq!(marker["schema_hash"], SCHEMA_HASH);
    assert_eq!(
        validated_searchable_index_summary(&index_path)
            .unwrap()
            .docs,
        2
    );
    let archived_source = before.2.to_string_lossy();
    for query in ["сервер", "СЕРВЕР", "серв*", "привет", "Hello", "nginx"] {
        let output = base_cmd(home)
            .args([
                "search",
                query,
                "--robot",
                "--mode",
                "lexical",
                "--data-dir",
            ])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{query:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let hits = result["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2, "{query:?}: {result}");
        assert!(
            hits.iter()
                .all(|hit| hit["source_path"].as_str() == Some(archived_source.as_ref()))
        );
    }

    // The leading dotted capitals each expand during lowercasing. The match
    // must still cover the source word in both full and preview-only output.
    for fields in ["content,snippet", "snippet"] {
        let output = base_cmd(home)
            .args([
                "search",
                "СЕРВЕР",
                "--mode",
                "lexical",
                "--no-maintenance",
                "--json",
                "--fields",
                fields,
                "--data-dir",
            ])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let hits = result["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        for hit in hits {
            assert!(
                hit["snippet"]
                    .as_str()
                    .is_some_and(|s| s.contains("**сервер**"))
            );
        }
    }
}

/// dnluu: the index command must publish freshness evidence after its final
/// canonical writes and WAL checkpoint. Search must not be needed to repair
/// the evidence before the health preflight can accept a successful index.
#[test]
fn index_publishes_fresh_lexical_authority_after_full_incremental_noop_and_force_runs() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    let command = || {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", &codex_home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .arg("--data-dir")
            .arg(&data_dir);
        cmd
    };

    make_codex_session(
        &codex_home,
        "2026/11/05",
        "rollout-freshness-initial.jsonl",
        "freshlexicalinitial",
    );
    for stage in ["full", "incremental", "noop", "force"] {
        if stage == "incremental" {
            make_codex_session(
                &codex_home,
                "2026/11/05",
                "rollout-freshness-appended.jsonl",
                "freshlexicalappended",
            );
        }
        let mut index = command();
        index.args(["index", "--json", "--no-progress-events"]);
        if stage == "full" {
            index.arg("--full");
        } else if stage == "force" {
            index.arg("--force-rebuild");
        }
        let output = index.output().expect("run index journey step");
        assert!(
            output.status.success(),
            "{stage}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["success"], true, "{stage}: {payload}");

        // Read both truth surfaces before any search can self-heal the index.
        for surface in ["status", "health"] {
            let output = command()
                .args([surface, "--json", "--stale-threshold", "3600"])
                .output()
                .expect("read index readiness");
            assert_eq!(
                output.status.code(),
                Some(0),
                "{stage} {surface}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(state["healthy"], true, "{stage} {surface}: {state}");
            let index = index_block(surface, &state);
            assert_eq!(index["status"], "ready", "{stage} {surface}: {state}");
            assert_eq!(index["fresh"], true, "{stage} {surface}: {state}");
        }
        let keyword = if stage == "full" {
            "freshlexicalinitial"
        } else {
            "freshlexicalappended"
        };
        let output = command()
            .args(["search", keyword, "--robot", "--mode", "lexical"])
            .output()
            .expect("search indexed session");
        assert!(output.status.success(), "{stage}: {output:?}");
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            payload["hits"].as_array().unwrap().len(),
            2,
            "{stage}: {payload}"
        );
    }

    // Apply the existing large-incremental policy to this small fixture. Its
    // metadata writes change the epoch, but a routine run with no audit budget
    // must not scan the corpus or turn counts into a fresh content proof.
    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let before: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    let output = command()
        .env(
            "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
            "0",
        )
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("run incremental index with deferred content audit");
    assert!(output.status.success(), "{output:?}");
    let deferred: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert_eq!(
        deferred["completed_source_epoch"], before["completed_source_epoch"],
        "a deferred content audit must not renew the source epoch"
    );
    let output = command()
        .args(["health", "--json", "--stale-threshold", "3600"])
        .output()
        .unwrap();
    // Search is as ready as after any other run (GH #603), but the index is
    // still not called fresh.
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        index_block("health", &state)["status"],
        "unverified",
        "{state}"
    );
    assert_eq!(index_block("health", &state)["fresh"], false, "{state}");

    // An explicit full index remains able to certify the same archive even
    // when automatic incremental auditing is disabled.
    let output = command()
        .env(
            "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
            "0",
        )
        .args(["index", "--full", "--json", "--no-progress-events"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let output = command()
        .args(["health", "--json", "--stale-threshold", "3600"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(index_block("health", &state)["status"], "ready", "{state}");
    assert_eq!(index_block("health", &state)["fresh"], true, "{state}");

    // A same-count canonical edit outside indexing must still invalidate the
    // published proof. Fixing the successful journey must not certify by counts
    // alone or stamp a new epoch onto content that Quill has never indexed.
    let storage = FrankenStorage::open(&data_dir.join("agent_search.db")).unwrap();
    assert_eq!(storage.total_message_count().unwrap(), 4);
    let changed = storage
        .raw()
        .execute_compat(
            "UPDATE messages SET content = ?1 WHERE idx = 0",
            coding_agent_search::franken_sync::params!["changedcanonicalmessage"],
        )
        .unwrap();
    assert_eq!(changed, 2);
    assert_eq!(storage.total_message_count().unwrap(), 4);
    storage.close_without_checkpoint().unwrap();
    for surface in ["status", "health"] {
        let output = command()
            .args([surface, "--json", "--stale-threshold", "3600"])
            .output()
            .expect("read readiness after canonical edit");
        assert_eq!(
            output.status.code(),
            Some(if surface == "health" { 1 } else { 0 }),
            "{surface}: {output:?}"
        );
        let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(state["healthy"], false, "{surface}: {state}");
        let index = index_block(surface, &state);
        assert_eq!(index["status"], "unverified", "{surface}: {state}");
        assert_eq!(index["fresh"], false, "{surface}: {state}");
    }
}

/// The index readiness block: `health` nests the blocks that `status` reports
/// at the top level.
fn index_block<'a>(surface: &str, state: &'a serde_json::Value) -> &'a serde_json::Value {
    match surface {
        "health" => &state["state"]["index"],
        _ => &state["index"],
    }
}

/// GH #603: plain `cass index` skips the content audit on an archive over the
/// automatic-audit limit, so a run that adds a session leaves status
/// `unverified`. That is by design; the run and status must say why, and how to
/// re-certify. It is no reason to call cass unhealthy, unless something else has
/// written to the archive since. A run that finds nothing new leaves the archive
/// and its certification alone (q0lcf). A limit of 0 stands in for a large
/// archive.
#[test]
fn gh603_unaudited_index_run_reports_why_status_is_unverified() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    let command = |audit_limit: Option<&str>| {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", &codex_home)
            .env("CASS_AUTO_REFRESH", "0")
            // Every session here is finished as soon as it is written.
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728");
        if let Some(limit) = audit_limit {
            cmd.env(
                "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
                limit,
            );
        }
        cmd.arg("--data-dir").arg(&data_dir);
        cmd
    };
    let index_json = |mut cmd: Command, extra: &[&str], stage: &str| -> serde_json::Value {
        let output = cmd
            .arg("index")
            .args(extra)
            .args(["--json", "--no-progress-events"])
            .output()
            .expect("run index");
        assert!(
            output.status.success(),
            "{stage}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["success"], true, "{stage}: {payload}");
        payload
    };
    let status = |audit_limit: Option<&str>| -> serde_json::Value {
        let output = command(audit_limit)
            .args(["status", "--json", "--stale-threshold", "3600"])
            .output()
            .expect("read status");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };

    make_codex_session(
        &codex_home,
        "2026/11/05",
        "rollout-gh603.jsonl",
        "gh603certifiedcontent",
    );
    index_json(command(None), &["--full"], "full");
    let state = status(Some("0"));
    assert_eq!(state["index"]["status"], "ready", "{state}");

    // An ordinary run with nothing new to read writes nothing to the archive,
    // which stays as certified as it was, whatever its size.
    let payload = index_json(command(Some("0")), &[], "unchanged");
    let certification = &payload["indexing_stats"]["lexical_certification"];
    assert_eq!(certification["status"], "current", "{payload}");
    assert_eq!(certification["content_audit"], "not_needed", "{payload}");
    let state = status(Some("0"));
    assert_eq!(state["index"]["status"], "ready", "{state}");

    // One that adds a session is unverified afterwards, and its JSON says the
    // audit was skipped for size, with what fixes it.
    let add_session = |name: &str| {
        make_codex_session(
            &codex_home,
            "2026/11/06",
            &format!("rollout-gh603-{name}.jsonl"),
            &format!("gh603 session {name}"),
        );
    };
    add_session("second");
    let payload = index_json(command(Some("0")), &[], "unaudited");
    let certification = &payload["indexing_stats"]["lexical_certification"];
    assert_eq!(certification["status"], "unverified", "{payload}");
    assert_eq!(
        certification["content_audit"], "skipped_size_limit",
        "{payload}"
    );
    assert_eq!(
        certification["max_automatic_audit_db_size_bytes"], 0,
        "{payload}"
    );
    assert!(
        certification["db_size_bytes"].as_u64().unwrap_or(0) > 0,
        "{payload}"
    );
    let next_action = certification["next_action"].as_str().unwrap_or_default();
    assert!(
        next_action.contains("cass index --full")
            && next_action.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1"),
        "{payload}"
    );

    // The first question after the run comes from `health`, which never opens
    // the archive. It and `status` agree: ready to search, with a warning.
    let readiness = |surface: &str| -> (Option<i32>, serde_json::Value) {
        let output = command(Some("0"))
            .args([surface, "--json", "--stale-threshold", "3600"])
            .output()
            .expect("read readiness");
        let state = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), state)
    };
    let warns = |state: &serde_json::Value| {
        state["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning.as_str().is_some_and(|text| {
                    text.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1")
                })
            })
        })
    };
    for surface in ["health", "status", "health"] {
        let (code, state) = readiness(surface);
        assert_eq!(code, Some(0), "{surface}: {state}");
        assert_eq!(state["healthy"], true, "{surface}: {state}");
        assert!(warns(&state), "{surface}: {state}");
        let index = index_block(surface, &state);
        assert_eq!(index["status"], "unverified", "{surface}: {state}");
        assert_eq!(index["fresh"], false, "{surface}: {state}");
    }
    let (_, state) = readiness("health");
    assert_eq!(state["errors"], serde_json::json!([]), "{state}");
    let (_, state) = readiness("triage");
    assert_eq!(state["healthy"], true, "{state}");
    assert_eq!(
        state["readiness"]["index"]["content_audit_deferred"], true,
        "{state}"
    );

    // Status names the size limit and the remedy while the archive is over
    // the limit, and keeps the generic reason for an archive under it.
    let state = status(Some("0"));
    assert_eq!(state["index"]["status"], "unverified", "{state}");
    let reason = state["index"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES")
            && reason.contains("cass index --full")
            && reason.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1"),
        "{state}"
    );
    let state = status(None);
    assert_eq!(state["index"]["status"], "unverified", "{state}");
    let reason = state["index"]["reason"].as_str().unwrap_or_default();
    assert!(
        !reason.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES"),
        "{state}"
    );

    // Plain output says so too, instead of a bare "index completed".
    let output = command(Some("0"))
        .arg("index")
        .output()
        .expect("run plain index");
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("lexical status is now unverified")
            && stderr.contains("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1"),
        "{stderr}"
    );

    // One ordinary run with the audit forced re-certifies the same archive.
    let mut forced = command(Some("0"));
    forced.env("CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR", "1");
    let payload = index_json(forced, &[], "forced audit");
    let certification = &payload["indexing_stats"]["lexical_certification"];
    assert!(
        matches!(
            certification["status"].as_str(),
            Some("renewed" | "current")
        ),
        "{payload}"
    );
    assert!(certification.get("next_action").is_none(), "{payload}");
    let state = status(Some("0"));
    assert_eq!(state["index"]["status"], "ready", "{state}");
    assert_eq!(state["index"]["fresh"], true, "{state}");

    // After another session it is the missing audit again, no more.
    add_session("third");
    index_json(command(Some("0")), &[], "unaudited again");
    let (code, state) = readiness("health");
    assert_eq!(code, Some(0), "{state}");
    assert!(warns(&state), "{state}");

    // Another program's edit that leaves every count as it was ends that, also
    // after `status` has read the archive again.
    let storage = FrankenStorage::open(&data_dir.join("agent_search.db")).unwrap();
    let changed = storage
        .raw()
        .execute_compat(
            "UPDATE messages SET content = ?1 WHERE content = ?2",
            coding_agent_search::franken_sync::params![
                "gh603certifiedcontent edited",
                "gh603certifiedcontent"
            ],
        )
        .unwrap();
    assert_eq!(changed, 1);
    storage.close_without_checkpoint().unwrap();
    for (surface, expected) in [("health", 1), ("status", 0), ("health", 1)] {
        let (code, state) = readiness(surface);
        assert_eq!(code, Some(expected), "{surface}: {state}");
        assert_eq!(state["healthy"], false, "{surface}: {state}");
        assert!(!warns(&state), "{surface}: {state}");
    }
}

/// GH #620: a first `cass index --full` that crashes leaves its sessions in the
/// archive but no search index. An ordinary run must bring search back and add
/// the rest, also on an archive over the automatic-repair size limit (0 here),
/// and status must recommend that run instead of one that starts over.
#[test]
fn gh620_ordinary_run_rebuilds_a_missing_index_on_a_large_archive() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    let output = |args: &[&str]| -> std::process::Output {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", &codex_home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .env("TUI_HEADLESS", "1") // a refused search starts nothing itself
            .env(
                "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
                "0",
            )
            .arg("--data-dir")
            .arg(&data_dir)
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| -> (Option<i32>, serde_json::Value) {
        let output = output(args);
        let report = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{args:?} printed no JSON: {output:?}"));
        (output.status.code(), report)
    };
    let hits = |word: &str| {
        let (code, report) = run(&["search", word, "--robot", "--mode", "lexical"]);
        assert_eq!(code, Some(0), "{report}");
        report["hits"].as_array().unwrap().len()
    };
    let refused_search = |word: &str| {
        let output = output(&["search", word, "--robot", "--mode", "lexical"]);
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let index = ["index", "--json", "--no-progress-events"];

    make_codex_session(&codex_home, "2026/11/05", "rollout-a.jsonl", "gh620stored");
    let (code, report) = run(&["index", "--full", "--json", "--no-progress-events"]);
    assert_eq!(code, Some(0), "{report}");
    let stored = hits("gh620stored");
    assert!(stored > 0);

    // What the crash leaves: this archive, no index, a session not read yet.
    fs::rename(data_dir.join("index"), home.join("index-set-aside")).unwrap();
    make_codex_session(&codex_home, "2026/11/06", "rollout-b.jsonl", "gh620unread");
    let (_, status) = run(&["status", "--json"]);
    assert_eq!(status["index"]["exists"], false, "{status}");
    let action = status["recommended_action"].as_str().unwrap();
    assert!(
        action.starts_with("Run 'cass index' to rebuild"),
        "{action}"
    );
    let command = &status["recommended_commands"][0];
    assert_eq!(command["id"], "rebuild-lexical-index", "{status}");
    let line = command["command"].as_str().unwrap();
    assert!(
        line.contains(" index ") && !line.contains("--full"),
        "{line}"
    );
    let (_, health) = run(&["health", "--json"]);
    assert_eq!(health["recommended_action"], action, "{health}");
    let error = refused_search("gh620stored");
    assert!(error.contains("run `cass index --json` with"), "{error}");
    assert!(!error.contains("index --full"), "{error}");

    let (code, report) = run(&index);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(hits("gh620stored"), stored);
    assert_eq!(hits("gh620unread"), stored);

    // With an index in place the size limit still puts off the heavy work.
    let (code, report) = run(&index);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(
        report["indexing_stats"]["lexical_certification"]["content_audit"], "skipped_size_limit",
        "{report}"
    );
}

/// A publish renames `MANIFEST` to `MANIFEST.prev` and then installs the new
/// `MANIFEST`. A crash in between leaves a complete index under the old name:
/// search and status must see it, and the next ordinary run must continue it,
/// also on an archive over the automatic-repair size limit (0 here).
#[test]
fn an_index_whose_publish_was_cut_off_between_renames_stays_in_use() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    let run = |args: &[&str]| -> serde_json::Value {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        let output = cmd
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", &codex_home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .env(
                "CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES",
                "0",
            )
            .arg("--data-dir")
            .arg(&data_dir)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{args:?} printed no JSON: {output:?}"))
    };
    let hits = |word: &str| {
        let report = run(&[
            "search",
            word,
            "--robot",
            "--mode",
            "lexical",
            "--no-maintenance",
        ]);
        report["hits"].as_array().unwrap().len()
    };

    make_codex_session(&codex_home, "2026/11/05", "rollout-a.jsonl", "cutofffirst");
    run(&["index", "--full", "--json", "--no-progress-events"]);
    make_codex_session(&codex_home, "2026/11/06", "rollout-b.jsonl", "cutoffsecond");
    run(&["index", "--json", "--no-progress-events"]);
    let stored = hits("cutofffirst");
    assert!(stored > 0);
    assert_eq!(hits("cutoffsecond"), stored);

    let manifest = walkdir::WalkDir::new(data_dir.join("index"))
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .find(|path| path.ends_with("MANIFEST"))
        .expect("a published index");
    fs::rename(&manifest, manifest.with_file_name("MANIFEST.prev")).unwrap();
    assert_eq!(hits("cutofffirst"), stored);
    assert_eq!(hits("cutoffsecond"), stored);
    let status = run(&["status", "--json"]);
    assert_eq!(status["index"]["exists"], true, "{status}");
    assert_ne!(status["index"]["status"], "missing", "{status}");

    make_codex_session(&codex_home, "2026/11/07", "rollout-c.jsonl", "cutoffthird");
    run(&["index", "--json", "--no-progress-events"]);
    assert!(manifest.is_file(), "the next publish installs MANIFEST");
    for word in ["cutofffirst", "cutoffsecond", "cutoffthird"] {
        assert_eq!(hits(word), stored, "{word}");
    }
}

#[test]
#[serial]
fn watch_once_indexes_real_aider_session_with_deferred_tantivy_open() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: redundant HOME guard removed — spawns pass env explicitly.
    let history_file = home.join(".aider.chat.history.md");
    fs::write(
        &history_file,
        "\n#### lazywatchprobe\n\nassistant says lazywatchprobe response\n",
    )
    .unwrap();

    let mut index = base_cmd(home);
    index.current_dir(home);
    index
        .args(["index", "--watch-once"])
        .arg(&history_file)
        .args(["--json", "--data-dir"])
        .arg(&data_dir);
    let output = index.output().expect("run watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "watch-once index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("index --json should emit valid JSON");
    assert_eq!(
        payload.get("success").and_then(|value| value.as_bool()),
        Some(true)
    );
    assert!(
        payload
            .get("messages")
            .and_then(|value| value.as_i64())
            .unwrap_or_default()
            >= 2,
        "watch-once should ingest the real session messages; payload: {payload}"
    );
    assert!(
        data_dir.join("index").exists(),
        "lazy Tantivy open should publish an index"
    );

    let mut search = base_cmd(home);
    search.current_dir(home);
    search
        .args(["search", "lazywatchprobe", "--json", "--data-dir"])
        .arg(&data_dir)
        .args(["--limit", "5", "--mode", "lexical", "--color=never"]);
    let output = search.output().expect("run search after watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "search should find the watch-once indexed session. stdout: {stdout}, stderr: {stderr}"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("search --json should emit valid JSON");
    let hits = payload["hits"]
        .as_array()
        .expect("search JSON should contain hits array");
    assert!(
        hits.iter().any(|hit| {
            hit.get("content")
                .and_then(|value| value.as_str())
                .is_some_and(|content| content.contains("lazywatchprobe"))
        }),
        "search results should include the watch-once session content; payload: {payload}"
    );
}

#[cfg(unix)]
#[test]
fn gh478_watch_once_retains_codex_hint_when_symlink_target_has_no_provider_marker() {
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use frankensqlite::compat::RowExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let filename = "rollout-2026-01-01T00-00-00-22222222-2222-4222-8222-222222222222.jsonl";
    let regular = make_codex_session(
        &home.join("regular/.codex"),
        "2026/01",
        filename,
        "heliotropesymlinkneedle",
    );
    let external = home.join("external-store");
    let real = make_codex_session(&external, "2026/01", filename, "heliotropesymlinkneedle");
    let neighbor = make_codex_session(
        &external,
        "2026/01",
        "rollout-neighbor.jsonl",
        "unrequestedneighborneedle",
    );
    for source in [&regular, &real, &neighbor] {
        fs::File::options()
            .write(true)
            .open(source)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100)),
            )
            .unwrap();
    }
    let source_bytes = fs::read(&real).unwrap();
    let source_mtime = fs::metadata(&real).unwrap().modified().unwrap();
    let linked_dir = home.join("linked/.codex/sessions/2026/01");
    fs::create_dir_all(linked_dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(real.parent().unwrap(), &linked_dir).unwrap();
    let linked = linked_dir.join(filename);
    let canonical_real = fs::canonicalize(&real).unwrap();
    let isolated_cmd = || {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        if let Some(value) = std::env::var_os("PATH") {
            cmd.env("PATH", value);
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728");
        cmd
    };

    for (label, paths, expected_source) in [
        (
            "regular",
            vec![regular.clone()],
            fs::canonicalize(&regular).unwrap(),
        ),
        ("linked", vec![linked.clone()], canonical_real.clone()),
        (
            "aliases",
            vec![linked, canonical_real.clone()],
            canonical_real,
        ),
    ] {
        let data_dir = home.join(format!("data-{label}"));
        let output = isolated_cmd()
            .args(["index", "--watch-once"])
            .args(&paths)
            .args(["--json", "--no-progress-events", "--data-dir"])
            .arg(&data_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["success"], true, "{label}: {payload}");

        let storage = FrankenStorage::open_readonly(&data_dir.join("agent_search.db")).unwrap();
        assert_eq!(storage.total_conversation_count().unwrap(), 1, "{label}");
        assert_eq!(storage.total_message_count().unwrap(), 2, "{label}");
        let rows = storage
            .raw()
            .query("SELECT source_path FROM conversations")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_typed::<String>(0).unwrap(),
            expected_source.to_string_lossy()
        );
        storage.close_without_checkpoint().unwrap();

        let output = isolated_cmd()
            .args([
                "search",
                "heliotropesymlinkneedle",
                "--json",
                "--mode",
                "lexical",
                "--data-dir",
            ])
            .arg(&data_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let hits = payload["hits"].as_array().unwrap();
        assert!(!hits.is_empty(), "{label}: {payload}");
        assert!(
            hits.iter()
                .all(|hit| hit["content"].as_str().is_some_and(|content| {
                    content.contains("heliotropesymlinkneedle")
                        && !content.contains("unrequestedneighborneedle")
                })),
            "{label}: {payload}"
        );
    }
    assert_eq!(fs::read(&real).unwrap(), source_bytes);
    assert_eq!(
        fs::metadata(&real).unwrap().modified().unwrap(),
        source_mtime
    );
}

#[test]
#[serial]
fn index_json_reports_full_refresh_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-full.jsonl",
        "full_strategy_content",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run full index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "full index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "full index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("deferred_authoritative_db_rebuild")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("full_refresh_defers_inline_lexical_writes_to_authoritative_db_rebuild")
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        stats.get("total_messages").and_then(|value| value.as_i64())
    );
}

#[test]
#[serial]
fn index_json_reports_repeat_full_refresh_strategy_on_populated_canonical_db() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-canonical.jsonl",
        "canonical_only_strategy_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run canonical-only full rebuild");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "canonical-only full rebuild should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "canonical-only full rebuild --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("deferred_authoritative_db_rebuild")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("full_refresh_defers_inline_lexical_writes_to_authoritative_db_rebuild")
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        stats.get("total_messages").and_then(|value| value.as_i64())
    );
}

#[test]
#[serial]
fn repeat_full_json_preserves_exact_totals_when_noop_scan_underreports() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-repeat-full-noop.jsonl",
        "repeat_full_noop_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let initial_output = initial_index.output().expect("run initial full index");
    assert!(
        initial_output.status.success(),
        "initial full index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&initial_output.stdout),
        String::from_utf8_lossy(&initial_output.stderr)
    );
    let initial_payload: serde_json::Value =
        serde_json::from_slice(&initial_output.stdout).expect("valid initial JSON output");
    let expected_conversations = initial_payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("initial conversation count");
    let expected_messages = initial_payload
        .get("messages")
        .and_then(|value| value.as_i64())
        .expect("initial message count");
    // Bead cxhqb: compare file CONTENT, never filesystem mtimes, which are
    // fragile on filesystems with coarse (≥2s) granularity. The read-only
    // content audit after each run renews two checkpoint fields (bb3b6568):
    // the archive epoch it checked and when. Everything else, including the
    // published generation's fingerprint, must survive a no-op run, and the
    // refresh ledger (written only by a rebuild, with its start and end times)
    // must keep its exact bytes.
    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir).unwrap();
    let preserved = || {
        let bytes = fs::read(index_path.join(".lexical-rebuild-state.json"))
            .expect("lexical checkpoint must be readable");
        let mut checkpoint: serde_json::Value =
            serde_json::from_slice(&bytes).expect("lexical checkpoint JSON");
        assert_eq!(checkpoint["completed"], true, "{checkpoint}");
        assert!(checkpoint["committed_meta_fingerprint"].is_string());
        let fields = checkpoint.as_object_mut().expect("checkpoint object");
        assert!(fields.remove("completed_source_epoch").is_some());
        assert!(fields.remove("updated_at_ms").is_some());
        let ledger = fs::read(index_path.join(".lexical-refresh-ledger.json"))
            .expect("lexical refresh ledger must be readable");
        (checkpoint, ledger)
    };
    let preserved_before = preserved();

    fs::rename(&codex_home, home.join(".codex_hidden")).unwrap();

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run repeat full index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "repeat full index should succeed. stdout: {stdout}, stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        payload
            .get("conversations")
            .and_then(|value| value.as_i64()),
        Some(expected_conversations),
        "repeat no-op full runs should preserve canonical conversation totals even when the scan phase temporarily sees no source files"
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        Some(expected_messages),
        "repeat no-op full runs should preserve canonical message totals even when the scan phase temporarily sees no source files"
    );
    assert_eq!(
        stats
            .get("total_conversations")
            .and_then(|value| value.as_i64()),
        Some(expected_conversations)
    );
    assert_eq!(
        stats.get("total_messages").and_then(|value| value.as_i64()),
        Some(expected_messages)
    );
    assert_eq!(
        preserved(),
        preserved_before,
        "repeat no-op full runs should keep the matching lexical checkpoint and must not \
         rebuild the index"
    );
}

#[test]
#[serial]
fn index_full_persists_lexical_rebuild_equivalence_ledger() {
    // Bead ibuuh.29 E2E acceptance: the authoritative serial rebuild must
    // persist an equivalence ledger (document count, manifest fingerprint,
    // golden-query digest) as a preserved artifact so operators and external
    // tooling can diff it across runs without replaying the corpus.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    // Seed a small mixed corpus so the rebuild touches multiple distinct
    // conversations and exercises the streaming accumulator beyond a trivial
    // single-conversation path.
    for (idx, content) in [
        "equivalenceledgeralpha",
        "equivalenceledgerbravo",
        "equivalenceledgercharlie",
        "equivalenceledgerdelta",
    ]
    .iter()
    .enumerate()
    {
        make_codex_session(
            &codex_home,
            "2026/04/22",
            &format!("rollout-equivalence-ledger-{idx:02}.jsonl"),
            content,
        );
    }

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run full index");
    assert!(
        output.status.success(),
        "full index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let reported_conversations = payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("conversation count in payload");
    assert!(
        reported_conversations >= 2,
        "expected at least 2 seeded conversations, got {reported_conversations}"
    );

    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve tantivy index dir");
    let ledger_path = index_path.join(".lexical-rebuild-equivalence.json");
    assert!(
        ledger_path.exists(),
        "authoritative rebuild must persist the equivalence ledger artifact at {}",
        ledger_path.display()
    );
    let raw = fs::read_to_string(&ledger_path).expect("read equivalence ledger artifact");
    let ledger: serde_json::Value =
        serde_json::from_str(&raw).expect("equivalence ledger must be valid JSON");
    let document_count = ledger
        .get("document_count")
        .and_then(|value| value.as_u64())
        .expect("ledger has integer document_count");
    assert!(
        document_count >= reported_conversations as u64,
        "ledger document_count ({document_count}) should be at least the conversation count \
         ({reported_conversations}); a single-message fixture still yields one indexed doc"
    );
    let manifest_fingerprint = ledger
        .get("manifest_fingerprint")
        .and_then(|value| value.as_str())
        .expect("ledger has string manifest_fingerprint");
    assert_eq!(
        manifest_fingerprint.len(),
        64,
        "manifest_fingerprint must be a 32-byte blake3 hex digest, got {}",
        manifest_fingerprint.len()
    );
    assert!(
        manifest_fingerprint.chars().all(|c| c.is_ascii_hexdigit()),
        "manifest_fingerprint must be hex, got {manifest_fingerprint}"
    );
    let golden_query_digest = ledger
        .get("golden_query_digest")
        .and_then(|value| value.as_str())
        .expect("ledger has string golden_query_digest");
    assert_eq!(
        golden_query_digest.len(),
        64,
        "golden_query_digest must be a 32-byte blake3 hex digest"
    );
    let probes: Vec<&str> = ledger
        .get("golden_query_hit_counts")
        .and_then(|value| value.as_array())
        .expect("ledger has golden_query_hit_counts array")
        .iter()
        .map(|entry| {
            entry
                .get("probe")
                .and_then(|value| value.as_str())
                .expect("hit entry has probe string")
        })
        .collect();
    assert_eq!(
        probes,
        vec!["error", "TODO", "function", "import", "test"],
        "ledger must record the default probe list in canonical order"
    );

    // Search readiness: a substring from the seeded content must be
    // discoverable via `cass search` after the authoritative rebuild, so the
    // evidence ledger is paired with a user-visible correctness signal.
    let mut search_cmd = base_cmd(home);
    search_cmd
        .args(["search", "equivalenceledgeralpha", "--data-dir"])
        .arg(&data_dir);
    let search_output = search_cmd.output().expect("run cass search");
    assert!(
        search_output.status.success(),
        "search after authoritative rebuild should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&search_output.stdout),
        String::from_utf8_lossy(&search_output.stderr)
    );
    let search_stdout = String::from_utf8_lossy(&search_output.stdout);
    assert!(
        search_stdout.contains("equivalenceledgeralpha"),
        "search should surface the seeded content; got stdout:\n{search_stdout}"
    );
}

#[test]
#[serial]
fn index_json_reports_incremental_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-incremental-1.jsonl",
        "incremental_strategy_content_alpha",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    std::thread::sleep(std::time::Duration::from_secs(2));
    make_codex_session(
        &codex_home,
        "2025/11/25",
        "rollout-strategy-incremental-2.jsonl",
        "incremental_strategy_content_beta",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--json", "--data-dir"]).arg(&data_dir);
    let output = cmd.output().expect("run incremental index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "incremental index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "incremental index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("incremental_inline")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("incremental_scan_applies_inline_lexical_updates_only_for_new_messages")
    );
}

#[test]
#[serial]
fn index_json_reports_watch_once_incremental_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-watch-once-1.jsonl",
        "watch_once_strategy_seed",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    std::thread::sleep(std::time::Duration::from_secs(2));
    let targeted_path = codex_home.join("sessions/2025/11/25/rollout-strategy-watch-once-2.jsonl");
    make_codex_session(
        &codex_home,
        "2025/11/25",
        "rollout-strategy-watch-once-2.jsonl",
        "watch_once_strategy_delta",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--watch-once"])
        .arg(&targeted_path)
        .args(["--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run targeted watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "watch-once incremental index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "watch-once incremental index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("incremental_inline")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("watch_once_targeted_reindex_applies_inline_lexical_updates_for_changed_paths")
    );
}

#[test]
#[serial]
fn plain_index_recreates_missing_lexical_checkpoint_from_live_assets() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-checkpoint-bootstrap.jsonl",
        "checkpoint_bootstrap_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve versioned tantivy index path");
    let state_path = index_path.join(".lexical-rebuild-state.json");
    let state_backup_path = index_path.join(".lexical-rebuild-state.backup.json");
    if state_path.exists() {
        fs::rename(&state_path, &state_backup_path).expect("hide lexical checkpoint");
    }
    assert!(
        !state_path.exists(),
        "test fixture should remove the visible lexical checkpoint"
    );

    let mut plain_index = base_cmd(home);
    plain_index
        .args(["index", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = plain_index.output().expect("run plain incremental index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "plain incremental index should repair the missing lexical checkpoint. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        state_path.exists(),
        "plain incremental index should recreate the lexical checkpoint"
    );

    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).expect("read recreated checkpoint"))
            .expect("parse recreated checkpoint");
    assert_eq!(checkpoint["completed"], serde_json::Value::Bool(true));

    let mut health = base_cmd(home);
    health
        .args(["health", "--json", "--data-dir"])
        .arg(&data_dir);
    let health_output = health
        .output()
        .expect("run health after checkpoint bootstrap");
    assert!(
        health_output.status.success(),
        "health should stay green after checkpoint bootstrap\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&health_output.stdout),
        String::from_utf8_lossy(&health_output.stderr)
    );
}

/// Test incremental indexing: creates sessions, indexes, adds more, re-indexes,
/// and verifies only new sessions are processed while all remain searchable.
#[test]
fn incremental_index_only_processes_new_sessions() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();

    // Phase 1: Create initial 5 sessions
    make_codex_session(
        &codex_home,
        "2025/11/20",
        "rollout-1.jsonl",
        "alpha_content",
    );
    make_codex_session(&codex_home, "2025/11/20", "rollout-2.jsonl", "beta_content");
    make_codex_session(
        &codex_home,
        "2025/11/21",
        "rollout-1.jsonl",
        "gamma_content",
    );
    make_codex_session(
        &codex_home,
        "2025/11/21",
        "rollout-2.jsonl",
        "delta_content",
    );
    make_codex_session(
        &codex_home,
        "2025/11/22",
        "rollout-1.jsonl",
        "epsilon_content",
    );

    // Full index
    let mut cmd1 = base_cmd(home);
    cmd1.env("CODEX_HOME", &codex_home);
    cmd1.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);
    cmd1.assert().success();

    // Verify all 5 sessions indexed - search for unique content
    for term in [
        "alpha_content",
        "beta_content",
        "gamma_content",
        "delta_content",
        "epsilon_content",
    ] {
        let mut search = base_cmd(home);
        search.env("CODEX_HOME", &codex_home);
        search.args([
            "search",
            term,
            "--robot",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        let output = search.output().expect("search command");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "search should succeed for {term}. stdout: {stdout}, stderr: {stderr}"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("valid json output");
        let hits = json
            .get("hits")
            .and_then(|h| h.as_array())
            .expect("hits array");
        assert!(
            !hits.is_empty(),
            "Should find hit for {term} after initial index. Full response: {stdout}"
        );
    }

    // Phase 2: Wait to ensure mtime difference, then add 2 new sessions
    std::thread::sleep(std::time::Duration::from_secs(2));

    make_codex_session(&codex_home, "2025/11/23", "rollout-1.jsonl", "zeta_content");
    make_codex_session(&codex_home, "2025/11/23", "rollout-2.jsonl", "eta_content");

    // Incremental index (no --full flag)
    let mut cmd2 = base_cmd(home);
    cmd2.env("CODEX_HOME", &codex_home);
    cmd2.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);
    cmd2.assert().success();

    // Verify all 7 sessions are now searchable
    for term in [
        "alpha_content",
        "beta_content",
        "gamma_content",
        "delta_content",
        "epsilon_content",
        "zeta_content",
        "eta_content",
    ] {
        let mut search = base_cmd(home);
        search.env("CODEX_HOME", &codex_home);
        search.args([
            "search",
            term,
            "--robot",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        let output = search.output().expect("search command");
        assert!(output.status.success(), "search should succeed");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
        let hits = json
            .get("hits")
            .and_then(|h| h.as_array())
            .expect("hits array");
        assert!(
            !hits.is_empty(),
            "Should find hit for {term} after incremental index"
        );
    }

    // Verify the new sessions specifically
    let mut search_zeta = base_cmd(home);
    search_zeta.env("CODEX_HOME", &codex_home);
    search_zeta.args([
        "search",
        "zeta_content",
        "--robot",
        "--data-dir",
        data_dir.to_str().unwrap(),
    ]);
    let output = search_zeta.output().expect("search command");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    let hits = json
        .get("hits")
        .and_then(|h| h.as_array())
        .expect("hits array");
    assert!(
        !hits.is_empty(),
        "Should find at least one hit for zeta_content"
    );
    assert_eq!(
        hits[0]["agent"], "codex",
        "Hit should be from codex connector"
    );
}

/// Bead ibuuh.10 slice (a): regression test that lexical self-heal
/// reindexes from the canonical DB when the ENTIRE lexical index
/// directory is gone, not just the `.lexical-rebuild-state.json`
/// checkpoint sidecar.
///
/// The existing sibling test
/// `plain_index_recreates_missing_lexical_checkpoint_from_live_assets`
/// covers only the "checkpoint sidecar missing, Tantivy files intact"
/// case. This test covers the stronger corruption scenario an operator
/// or upgrade-accident would produce: everything under
/// `<data_dir>/index/` is gone, but the canonical `agent_search.db` is
/// intact. A healthy cass MUST reindex from the canonical DB and
/// become searchable again via a plain `cass index` invocation — no
/// `--full` or `--force-rebuild` flag required.
///
/// What this pins for the self-heal + fail-open contract:
///   1. `cass index` (plain incremental, no flags) returns success
///      after the lexical tree is wiped.
///   2. The tantivy index directory re-materializes on disk with
///      content derived from the existing DB rows.
///   3. A subsequent `cass search` returns the expected hit, so the
///      user experience on the self-heal path is "run index once,
///      search works again" — no manual `--full` rebuild required.
#[test]
#[serial]
fn plain_index_self_heals_when_entire_lexical_index_directory_is_missing() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    // Seed three distinct sessions with a stable single-word keyword
    // each (avoid underscores — Tantivy's default tokenizer splits on
    // them and a phrase query wouldn't match after round-trip through
    // the rebuild path). The search step below probes one of these.
    for (idx, keyword) in ["alphaheal", "bravoheal", "charlieheal"].iter().enumerate() {
        make_codex_session(
            &codex_home,
            "2026/04/23",
            &format!("rollout-self-heal-fixture-{idx:02}.jsonl"),
            keyword,
        );
    }

    // Initial full index to populate the canonical DB AND the lexical
    // index.
    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let initial_output = initial_index.output().expect("run initial full index");
    assert!(
        initial_output.status.success(),
        "initial full index must succeed to seed canonical + lexical assets.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&initial_output.stdout),
        String::from_utf8_lossy(&initial_output.stderr)
    );

    // Confirm both the canonical DB and the versioned lexical index
    // directory exist.
    let db_path = data_dir.join("agent_search.db");
    assert!(
        db_path.exists(),
        "canonical DB must exist after initial index"
    );
    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve versioned tantivy index path");
    assert!(
        index_path.exists(),
        "versioned lexical index path must exist after initial index; got {}",
        index_path.display()
    );

    // Wipe the ENTIRE versioned lexical index directory. The canonical
    // DB stays intact — this is the corruption profile ibuuh.2 /
    // ibuuh.10 target: lexical assets vanished, canonical intact.
    // `index_dir` auto-creates its target path, so `remove_dir_all` is
    // a legitimate test operation on a TempDir subtree (not a source
    // file).
    fs::remove_dir_all(&index_path).expect("wipe lexical index directory");
    assert!(
        !index_path.exists(),
        "precondition: lexical index directory must be gone before self-heal run"
    );
    assert!(
        db_path.exists(),
        "precondition: canonical DB must still exist"
    );

    // `cass index --full --json` must re-materialize the lexical tree
    // from the canonical DB. `--full` is the load-bearing flag here:
    // plain incremental `cass index` looks at the source filesystem for
    // NEW sessions, finds none (all three fixtures are already in the
    // canonical DB from the initial run), and short-circuits. The
    // "self-heal from canonical" path is the one `--full` exercises,
    // and it must succeed without `--force-rebuild` — the rebuild
    // pipeline has to notice the missing lexical tree and build from
    // DB instead of rejecting with an error.
    let mut heal_index = base_cmd(home);
    heal_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let heal_output = heal_index.output().expect("run self-heal cass index");
    let heal_stdout = String::from_utf8_lossy(&heal_output.stdout);
    let heal_stderr = String::from_utf8_lossy(&heal_output.stderr);
    assert!(
        heal_output.status.success(),
        "cass index --full must self-heal a missing lexical index tree.\nstdout: {heal_stdout}\nstderr: {heal_stderr}"
    );
    assert!(
        index_path.exists(),
        "self-heal run must re-materialize the lexical index directory"
    );

    // The checkpoint sidecar must ALSO come back, so subsequent
    // incremental runs have a stable resume anchor.
    let checkpoint_path = index_path.join(".lexical-rebuild-state.json");
    assert!(
        checkpoint_path.exists(),
        "self-heal run must recreate the lexical checkpoint at {}",
        checkpoint_path.display()
    );

    // The JSON result must report a non-zero message count — i.e.,
    // the rebuild actually ingested the DB rows rather than short-
    // circuiting to an empty index.
    let heal_payload: serde_json::Value = serde_json::from_slice(&heal_output.stdout)
        .unwrap_or_else(|err| {
            panic!("cass index --full JSON failed to parse: {err}\nstdout: {heal_stdout}")
        });
    let reported_messages = heal_payload
        .get("messages")
        .and_then(|value| value.as_i64())
        .expect("cass index --full --json payload must expose `messages`");
    let reported_conversations = heal_payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("cass index --full --json payload must expose `conversations`");
    assert!(
        reported_messages > 0,
        "self-heal rebuild must report a non-zero message count; payload: {heal_payload}"
    );
    assert!(
        reported_conversations > 0,
        "self-heal rebuild must report a non-zero conversation count; payload: {heal_payload}"
    );

    // The rebuilt Tantivy index must have at least as many docs as the
    // rebuild reported messages — there's one Tantivy doc per canonical
    // message. This is the "self-heal produced a searchable index"
    // contract at the storage layer, independent of any CLI search
    // filter behavior. Proves the rebuild path actually populated
    // Tantivy rather than leaving an empty shell.
    let tantivy_summary =
        coding_agent_search::search::tantivy::searchable_index_summary(&index_path)
            .expect("searchable_index_summary must succeed after self-heal")
            .expect("rebuilt index must have a readable Tantivy summary");
    assert!(
        tantivy_summary.docs > 0,
        "self-heal rebuild must populate the Tantivy index with at least one doc; \
         got docs={}",
        tantivy_summary.docs
    );
    assert_eq!(
        tantivy_summary.docs as i64, reported_messages,
        "Tantivy doc count must match the rebuild's reported message count \
         (one lexical doc per canonical message)"
    );
}

/// GH#413 (bead cjugu) end-to-end receipt: a #413-shaped corpus — few
/// conversations, one far exceeding the in-flight byte budget — must complete
/// `cass index --full` instead of wedging at a batch boundary. Before the
/// sink starvation flush (424765b3), `pending_batch` retained byte
/// reservations with only count and shard-boundary flush triggers, so once
/// the oversized page was retained downstream the turn-holding page-prep
/// worker parked in `acquire_with_wait` forever (every later sequence in
/// `wait_for_turn`, producer in waiting_result, ~0 CPU). A tiny
/// `CASS_TANTIVY_REBUILD_PIPELINE_MAX_MESSAGE_BYTES_IN_FLIGHT` below the
/// oversized conversation's page bytes makes that wedge deterministic on a
/// pre-fix binary; the starvation flush must release the budget and let the
/// run drain.
///
/// The fixture serializes embedded newlines as JSON escapes so the connector
/// receives one valid oversized message. This regression passed with the
/// pinned FrankenSQLite 0.3.18 engine and stays in the default suite; the
/// separate archive-scale GH#413 acceptance remains tracked in bead cjugu.
#[test]
fn gh413_full_rebuild_drains_when_one_conversation_exceeds_the_inflight_budget() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let codex_root = data_dir.join(".codex").join("sessions");
    fs::create_dir_all(&codex_root).unwrap();

    let huge_marker = "gh413-huge-needle";
    let filler_line = "gh413 filler 0123456789012345678901234567890123456789\n";
    let mut huge_text = String::with_capacity(5 * 1024 * 1024);
    while huge_text.len() < 4 * 1024 * 1024 {
        huge_text.push_str(filler_line);
    }
    huge_text.push_str(huge_marker);

    let write_session = |name: &str, user_text: &str, session_id: &str| {
        // The oversized text contains newlines. Serialize them as JSON escapes
        // so the connector receives one valid message, not thousands of broken lines.
        let records = [
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:34.559Z",
                "type": "session_meta",
                "payload": {
                    "id": session_id,
                    "cwd": "/test/workspace",
                    "cli_version": "0.42.0"
                }
            }),
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:36.190Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": user_text}]
                }
            }),
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:43.000Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "acknowledged"}]
                }
            }),
        ];
        let mut sample = String::new();
        for record in records {
            sample.push_str(&serde_json::to_string(&record).unwrap());
            sample.push('\n');
        }
        fs::write(codex_root.join(name), sample).unwrap();
    };
    write_session("rollout-huge.jsonl", &huge_text, "gh413-huge");
    write_session(
        "rollout-small-a.jsonl",
        "gh413 small marker alpha",
        "gh413-a",
    );
    write_session(
        "rollout-small-b.jsonl",
        "gh413 small marker beta",
        "gh413-b",
    );

    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
        "--no-progress-events",
    ])
    .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
    .env("HOME", tmp.path())
    .env("XDG_DATA_HOME", tmp.path().join(".local/share"))
    .env("CODEX_HOME", data_dir.join(".codex"))
    // Far below the oversized conversation's ~4 MiB page: after the huge
    // page is retained by the sink, every later budget acquisition must
    // depend on the starvation flush releasing retained bytes, which is
    // exactly the pre-fix wedge site.
    .env(
        "CASS_TANTIVY_REBUILD_PIPELINE_MAX_MESSAGE_BYTES_IN_FLIGHT",
        "2097152",
    );
    let stdout_path = tmp.path().join("gh413-index-stdout.json");
    let stderr_path = tmp.path().join("gh413-index-stderr.log");
    let stdout_file = fs::File::create(&stdout_path).unwrap();
    let stderr_file = fs::File::create(&stderr_path).unwrap();
    cmd.stdout(stdout_file).stderr(stderr_file);
    let mut child = cmd.spawn().expect("spawn cass index --full");

    // Bounded wait: the pre-fix wedge was a permanent park with ~0 CPU, so a
    // generous wall-clock deadline turns a regression into a failed test
    // instead of a hung suite.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let status = loop {
        match child.try_wait().expect("poll cass index") {
            Some(status) => break status,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "GH#413 regression: index --full wedged past the 600s deadline on a \
                         #413-shaped corpus (one conversation exceeding the in-flight budget)"
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };
    assert!(
        status.success(),
        "index --full must succeed on the GH#413-shaped corpus (exit: {status:?}); \
         stderr tail: {}",
        fs::read_to_string(&stderr_path)
            .map(|log| {
                let tail: String = log.chars().rev().take(12000).collect();
                tail.chars().rev().collect()
            })
            .unwrap_or_else(|err| format!("<unreadable: {err}>"))
    );

    // Completeness: the huge and the small conversations must all be
    // searchable after the drain.
    for (query, needle) in [
        (huge_marker, huge_marker),
        ("gh413 small marker alpha", "gh413 small marker alpha"),
        ("gh413 small marker beta", "gh413 small marker beta"),
    ] {
        let output = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
            .args([
                "search",
                query,
                "--json",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ])
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path().join(".local/share"))
            .env("XDG_CONFIG_HOME", tmp.path().join(".config"))
            .env("CODEX_HOME", data_dir.join(".codex"))
            .output()
            .expect("run cass search");
        assert!(
            output.status.success(),
            "search for {query:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .expect("parse search json")["hits"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            hits.iter().any(|hit| {
                hit.get("content")
                    .and_then(|content| content.as_str())
                    .is_some_and(|content| content.contains(needle))
            }),
            "expected a search hit containing {needle:?} after the GH#413-shaped drain"
        );
    }
}

/// GH #483: `cass index --full --rebuild-profile bounded` runs the documented
/// single-core, low-memory rebuild on a skewed corpus (one long conversation
/// ahead of many small ones), indexes every message, reports the settings it
/// used and where each came from, and leaves both kinds of conversation
/// searchable. An explicit `CASS_TANTIVY_REBUILD_*` value still beats the
/// preset; the default run reports no preset values; an unknown preset is a
/// usage error.
///
/// No-claim: this proves the preset reaches the live rebuild on a tiny
/// corpus. It does not measure peak RSS or wall time on the reporter's 504K
/// message archive, and resume after SIGTERM is the source-ledger's contract.
#[test]
#[serial]
fn gh483_bounded_rebuild_profile_indexes_a_skewed_corpus_and_reports_its_settings() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let codex_root = data_dir.join(".codex").join("sessions");
    fs::create_dir_all(&codex_root).unwrap();

    let write_session = |name: &str, session_id: &str, turns: &[(String, String)]| {
        let mut sample = serde_json::to_string(&serde_json::json!({
            "timestamp": "2025-09-30T15:42:34.559Z",
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": "/test/workspace", "cli_version": "0.42.0"}
        }))
        .unwrap();
        sample.push('\n');
        for (user, assistant) in turns {
            for (role, kind, text) in [
                ("user", "input_text", user),
                ("assistant", "text", assistant),
            ] {
                sample.push_str(
                    &serde_json::to_string(&serde_json::json!({
                        "timestamp": "2025-09-30T15:42:36.190Z",
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": role,
                            "content": [{"type": kind, "text": text}]
                        }
                    }))
                    .unwrap(),
                );
                sample.push('\n');
            }
        }
        fs::write(codex_root.join(name), sample).unwrap();
    };
    let giant_turns: Vec<(String, String)> = (0..600)
        .map(|turn| {
            (
                format!("gh483 giant question {turn} about the wedged archive"),
                format!("gh483 giant answer {turn}"),
            )
        })
        .chain(std::iter::once((
            "gh483 giant late needle".to_string(),
            "gh483 giant closing answer".to_string(),
        )))
        .collect();
    write_session("rollout-giant.jsonl", "gh483-giant", &giant_turns);
    for small in 0..40 {
        write_session(
            &format!("rollout-small-{small:02}.jsonl"),
            &format!("gh483-small-{small:02}"),
            &[(
                format!("gh483 small marker {small:02}"),
                format!("gh483 small reply {small:02}"),
            )],
        );
    }
    let expected_messages = 2 * giant_turns.len() + 2 * 40;

    let index = |extra_env: &[(&str, &str)], profile: Option<&str>| {
        let mut cmd = base_cmd(tmp.path());
        cmd.env("CODEX_HOME", data_dir.join(".codex"));
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd.args([
            "index",
            "--full",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
            "--no-progress-events",
        ]);
        if let Some(profile) = profile {
            cmd.args(["--rebuild-profile", profile]);
        }
        let output = cmd
            .timeout(std::time::Duration::from_secs(600))
            .output()
            .expect("run cass index");
        assert!(
            output.status.success(),
            "index --full {profile:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("index json")
    };
    let settings_by_env = |report: &serde_json::Value| {
        report["rebuild_profile"]["settings"]
            .as_array()
            .expect("settings array")
            .iter()
            .map(|setting| {
                (
                    setting["env"].as_str().unwrap().to_string(),
                    (
                        setting["value"].as_u64().unwrap(),
                        setting["source"].clone(),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    let bounded = index(&[], Some("bounded"));
    assert_eq!(bounded["conversations"], 41, "{bounded}");
    assert_eq!(bounded["messages"], expected_messages, "{bounded}");
    let profile = &bounded["rebuild_profile"];
    assert_eq!(profile["name"], "bounded");
    let settings = settings_by_env(&bounded);
    assert_eq!(settings.len(), 5, "{profile}");
    for (env, expected) in [
        ("CASS_TANTIVY_REBUILD_WORKERS", 1),
        ("CASS_TANTIVY_REBUILD_PAGE_PREP_WORKERS", 1),
        ("CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE", 1),
        ("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", 64),
        ("CASS_TANTIVY_REBUILD_COMMIT_EVERY_MESSAGE_BYTES", 64 << 20),
    ] {
        assert_eq!(
            settings.get(env),
            Some(&(expected, serde_json::json!("profile"))),
            "{env}: {profile}"
        );
    }
    let effective = &profile["effective"];
    assert_eq!(effective["workers"], 1, "{profile}");
    assert_eq!(effective["page_prep_workers"], 1, "{profile}");
    assert_eq!(effective["staged_merge_workers"], 1, "{profile}");
    assert_eq!(effective["pipeline_channel_size"], 1, "{profile}");
    assert_eq!(
        effective["steady_batch_fetch_conversations"], 64,
        "{profile}"
    );
    assert_eq!(
        effective["steady_commit_every_message_bytes"],
        64 << 20,
        "{profile}"
    );

    for needle in ["gh483 giant late needle", "gh483 small marker 37"] {
        let output = base_cmd(tmp.path())
            .env("CODEX_HOME", data_dir.join(".codex"))
            .args([
                "search",
                needle,
                "--json",
                "--mode",
                "lexical",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ])
            .output()
            .expect("run cass search");
        assert!(
            output.status.success(),
            "search {needle:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .expect("search json")["hits"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            hits.iter().any(|hit| hit["content"]
                .as_str()
                .is_some_and(|content| content.contains(needle))),
            "no hit for {needle:?} after the bounded rebuild: {hits:?}"
        );
    }

    // An explicit operator value beats the preset, and says so.
    let overridden = index(&[("CASS_TANTIVY_REBUILD_WORKERS", "2")], Some("bounded"));
    assert_eq!(overridden["messages"], expected_messages);
    let settings = settings_by_env(&overridden);
    assert_eq!(
        settings.get("CASS_TANTIVY_REBUILD_WORKERS"),
        Some(&(2, serde_json::json!("env")))
    );
    assert_eq!(
        settings.get("CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE"),
        Some(&(1, serde_json::json!("profile")))
    );
    assert_eq!(overridden["rebuild_profile"]["effective"]["workers"], 2);

    // Without the flag nothing is preset.
    let default = index(&[], None);
    assert_eq!(default["messages"], expected_messages);
    assert_eq!(default["rebuild_profile"]["name"], "default");
    assert_eq!(
        default["rebuild_profile"]["settings"],
        serde_json::json!([])
    );
    assert_eq!(
        default["rebuild_profile"]["effective"]["pipeline_channel_size"],
        4
    );

    base_cmd(tmp.path())
        .args([
            "index",
            "--full",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
            "--rebuild-profile",
            "tiny",
        ])
        .assert()
        .code(2);
}

/// GH #439 / WS-B.2c: the post-publish fallback-FTS repair runs after the
/// lexical generation is published, in phase 0, and used to emit no liveness
/// signal — so the stall watchdog killed healthy `cass index --full` runs on
/// large archives with exit 70. The repair now ticks the indexer heartbeat per
/// page. This test pins the contract on both sides with the watchdog cranked
/// down to seconds:
///
/// - Positive observable: with `CASS_FTS_REBUILD_BATCH_SIZE=1` and a 4 s sleep
///   per page, a four-message archive spends about 20 s inside the repair
///   (five pages) under a 20 s abort threshold, and still exits 0, because
///   every page
///   ticks the heartbeat. The elapsed-time floor proves the repair actually
///   paged (a skipped repair would finish in well under 8 s and fail here).
/// - Planted negative: a repair that parks for 40 s before its first page
///   without ticking is the shape of a genuine wedge; the watchdog aborts it
///   with exit 70 and the `index-stalled` error envelope on stderr.
///
/// No-claim: this does not measure the reporter's 5,256-conversation corpus;
/// it proves the liveness mechanism, not its scale.
fn fts_repair_liveness_index_cmd(home: &std::path::Path, data_dir: &std::path::Path) -> Command {
    let mut cmd = base_cmd(home);
    cmd.current_dir(home);
    cmd.args([
        "index",
        "--full",
        "--json",
        "--no-progress-events",
        "--progress-interval-ms",
        "250",
        "--data-dir",
    ])
    .arg(data_dir)
    .env("CASS_AUTO_REFRESH", "0")
    .env("CASS_FTS_REBUILD_BATCH_SIZE", "1")
    // Loose enough for the pre-index phases on a loaded fleet worker (the
    // first attempt used 2 s / 6 s and was aborted during connector scanning),
    // tight enough that the repair's 20 s of injected work exceeds it.
    .env("CASS_INDEX_STALL_DETECT_SECS", "5")
    .env("CASS_INDEX_STALL_ABORT_SECS", "20")
    .env("CASS_INDEX_FINALIZE_ABORT_SECS", "20");
    cmd
}

/// GH #495 (bead 2l1b0.45): archives whose SQL-fallback FTS shadow is residue
/// must converge through both reported journeys, `cass doctor
/// --rebuild-canonical-fts --yes` (exit 13 on the reporter's archives) and
/// `cass index --full`, without changing canonical history. The shapes are the
/// reported ones: orphan shadow tables with no virtual table (a surviving
/// `_data` collided with the repair's CREATE), the legacy 7-column
/// internal-content DDL, and that DDL with a row missing from `_docsize`
/// (PRIMARY KEY failure). An already canonical contentless shadow is the control.
#[test]
fn gh495_residue_fts_shadows_converge_through_doctor_and_full_index() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use frankensqlite::compat::RowExt;

    const LEGACY_DDL: &str = "CREATE VIRTUAL TABLE fts_messages USING fts5(
        content, title, agent, workspace, source_path,
        created_at UNINDEXED, message_id UNINDEXED, tokenize='porter')";
    let reshape = |db_path: &std::path::Path, shape: &str| {
        let storage = SqliteStorage::open(db_path).unwrap();
        let raw = storage.raw();
        let mut statements: Vec<&str> = Vec::new();
        match shape {
            "orphan-shadow-tables" => statements.extend([
                "DROP TABLE fts_messages",
                "CREATE TABLE fts_messages_config(k PRIMARY KEY, v) WITHOUT ROWID",
                "CREATE TABLE fts_messages_content(id INTEGER PRIMARY KEY, c0, c1, c2, c3, c4, c5, c6)",
                "CREATE TABLE fts_messages_data(id INTEGER PRIMARY KEY, block BLOB)",
                "CREATE TABLE fts_messages_docsize(id INTEGER PRIMARY KEY, sz BLOB)",
                "CREATE TABLE fts_messages_idx(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
                "INSERT INTO fts_messages_data(id, block) VALUES (10, X'00')",
            ]),
            "legacy-ddl" | "legacy-ddl-missing-docsize" => {
                statements.extend(["DROP TABLE fts_messages", LEGACY_DDL]);
            }
            "canonical-control" => {}
            other => panic!("unknown shape {other}"),
        }
        for statement in statements {
            raw.execute(statement)
                .unwrap_or_else(|err| panic!("{shape}: {statement}: {err}"));
        }
        if shape.starts_with("legacy-ddl") {
            // Populate the legacy internal-content shadow one row per message,
            // as the pre-V14 writer did.
            let messages: Vec<(i64, String)> = raw
                .query("SELECT id, content FROM messages ORDER BY id")
                .unwrap()
                .into_iter()
                .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
                .collect();
            for (id, content) in &messages {
                raw.execute_compat(
                    "INSERT INTO fts_messages(
                        rowid, content, title, agent, workspace, source_path, created_at, message_id
                     ) VALUES (?1, ?2, '', '', '', '', 0, ?1)",
                    coding_agent_search::franken_sync::params![*id, content.as_str()],
                )
                .unwrap_or_else(|err| panic!("{shape}: legacy shadow row {id}: {err}"));
            }
            if shape == "legacy-ddl-missing-docsize" {
                raw.execute_compat(
                    "DELETE FROM fts_messages_docsize WHERE id = ?1",
                    coding_agent_search::franken_sync::params![messages[0].0],
                )
                .unwrap();
            }
        }
        storage.close().unwrap();
    };
    let inspect = |db_path: &std::path::Path| {
        let storage = SqliteStorage::open_readonly(db_path).unwrap();
        let raw = storage.raw();
        let count = |sql: &str| raw.query(sql).unwrap()[0].get_typed::<i64>(0).unwrap();
        let ddl = raw
            .query("SELECT sql FROM sqlite_master WHERE name = 'fts_messages'")
            .unwrap()
            .first()
            .map(|row| row.get_typed::<String>(0).unwrap())
            .unwrap_or_default();
        let canonical = ["conversations", "messages"].map(|table| {
            raw.query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        let messages = count("SELECT COUNT(*) FROM messages");
        let docsize = if ddl.is_empty() {
            -1
        } else {
            count("SELECT COUNT(*) FROM fts_messages_docsize")
        };
        storage.close_without_checkpoint().unwrap();
        (
            // Whitespace-free, so `content = ''` and `content=''` compare alike.
            ddl.split_whitespace().collect::<String>(),
            docsize,
            messages,
            canonical,
        )
    };

    for shape in [
        "orphan-shadow-tables",
        "legacy-ddl",
        "legacy-ddl-missing-docsize",
        "canonical-control",
    ] {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let data_dir = home.join("cass_data");
        fs::create_dir_all(&data_dir).unwrap();
        seed_fts_liveness_sessions(home);
        let cass = |args: &[&str]| {
            base_cmd(home)
                .current_dir(home)
                .args(args)
                .arg("--data-dir")
                .arg(&data_dir)
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
                .output()
                .unwrap()
        };
        let seeded = cass(&["index", "--full", "--json", "--no-progress-events"]);
        assert!(
            seeded.status.success(),
            "{shape}: seed failed: {}",
            String::from_utf8_lossy(&seeded.stderr)
        );
        let db_path = data_dir.join("agent_search.db");
        let (_, _, messages, canonical_before) = inspect(&db_path);
        assert!(messages > 1, "{shape}: the fixture must have messages");

        for journey in [
            &["doctor", "--rebuild-canonical-fts", "--yes", "--json"][..],
            &["index", "--full", "--json", "--no-progress-events"][..],
        ] {
            reshape(&db_path, shape);
            let output = cass(journey);
            assert!(
                output.status.success(),
                "{shape} {journey:?}: exit {:?}\nstdout: {}\nstderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let (ddl, docsize, messages_after, canonical_after) = inspect(&db_path);
            assert!(
                ddl.contains("content=''") && ddl.contains("contentless_delete=1"),
                "{shape} {journey:?}: the shadow must be the canonical contentless one: {ddl}"
            );
            assert_eq!(
                docsize, messages_after,
                "{shape} {journey:?}: every message must be in the shadow exactly once"
            );
            assert_eq!(
                canonical_after, canonical_before,
                "{shape} {journey:?}: canonical rows must not change"
            );
        }
    }
}

/// GH #497 follow-up (reporter validation on 2026-09-23): an archive whose
/// corpus is over `CASS_FTS_SHADOW_MAX_MESSAGES` and that still carries the
/// `content=''`-only `fts_messages` registration must settle through
/// `cass doctor --rebuild-canonical-fts`:
///
/// - the apply that retires the residue exits 0 and says so
///   (`repair_kind = retired_not_viable`), instead of the exit 13 storage
///   error that is indistinguishable from a failed repair;
/// - once retired, the dry-run plans nothing and does not claim a mutation,
///   and a repeat apply changes nothing;
/// - the durable marker describes a settled state, not a pending action;
/// - raising the bound recreates the canonical shadow from canonical rows.
#[test]
fn gh497_oversized_residue_retires_successfully_and_settles() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use frankensqlite::compat::RowExt;

    // The registration the reporter's archive carried (cass before 2026-08-04).
    const CONTENT_ONLY_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(\
        content, title, agent, workspace, source_path, created_at UNINDEXED, \
        content = '', tokenize = 'porter')";

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let cass = |args: &[&str], bound: &str| {
        base_cmd(home)
            .current_dir(home)
            .args(args)
            .arg("--data-dir")
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_FTS_SHADOW_MAX_MESSAGES", bound)
            .output()
            .unwrap()
    };
    let describe = |output: &std::process::Output| {
        format!(
            "exit {:?}\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let json = |output: &std::process::Output| -> serde_json::Value {
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "stdout is not one JSON document ({err}): {}",
                describe(output)
            )
        })
    };

    let seeded = cass(&["index", "--full", "--json", "--no-progress-events"], "0");
    assert!(seeded.status.success(), "seed: {}", describe(&seeded));
    let db_path = data_dir.join("agent_search.db");

    // Replace the canonical shadow with the legacy content=''-only one and
    // populate it through the virtual table, one row per message.
    {
        let storage = SqliteStorage::open(&db_path).unwrap();
        let raw = storage.raw();
        raw.execute("DROP TABLE fts_messages").unwrap();
        raw.execute(CONTENT_ONLY_DDL).unwrap();
        let messages: Vec<(i64, String)> = raw
            .query("SELECT id, content FROM messages ORDER BY id")
            .unwrap()
            .into_iter()
            .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
            .collect();
        for (id, content) in &messages {
            raw.execute_compat(
                "INSERT INTO fts_messages(
                    rowid, content, title, agent, workspace, source_path, created_at
                 ) VALUES (?1, ?2, '', '', '', '', 0)",
                coding_agent_search::franken_sync::params![*id, content.as_str()],
            )
            .unwrap_or_else(|err| panic!("legacy shadow row {id}: {err}"));
        }
        storage.close().unwrap();
    }

    // Everything a retirement or a repeat apply could touch.
    let snapshot = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let raw = storage.raw();
        let fts_objects: Vec<String> = raw
            .query("SELECT name FROM sqlite_master WHERE name LIKE 'fts_messages%' ORDER BY name")
            .unwrap()
            .into_iter()
            .map(|row| row.get_typed(0).unwrap())
            .collect();
        let markers: Vec<(String, String)> = raw
            .query(
                "SELECT key, value FROM meta
                 WHERE key IN ('fts_shadow_not_viable', 'fts_fallback_repair_pending')
                 ORDER BY key",
            )
            .unwrap()
            .into_iter()
            .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
            .collect();
        let canonical = ["conversations", "messages"].map(|table| {
            raw.query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        storage.close_without_checkpoint().unwrap();
        (fts_objects, markers, canonical)
    };
    let (objects_before, _, canonical_before) = snapshot();
    assert!(
        objects_before.iter().any(|name| name == "fts_messages"),
        "fixture must carry the legacy registration: {objects_before:?}"
    );
    let message_count = canonical_before[1].len();
    assert!(message_count > 1, "the fixture must have messages");
    // The corpus is over this bound, so the shadow is not viable.
    let bound = "1";

    let dry_run = cass(
        &["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"],
        bound,
    );
    assert!(
        dry_run.status.success(),
        "first dry-run: {}",
        describe(&dry_run)
    );
    let dry_run = json(&dry_run);
    assert_eq!(dry_run["parity"]["status"], "residue", "{dry_run}");
    assert_eq!(
        dry_run["planned_action"], "drop_residue_and_mark_not_viable",
        "{dry_run}"
    );
    assert_eq!(dry_run["would_mutate"], true, "{dry_run}");

    let applied = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        bound,
    );
    assert!(
        applied.status.success(),
        "retiring an oversized residue shadow is a completed repair: {}",
        describe(&applied)
    );
    let applied = json(&applied);
    assert_eq!(applied["repair_kind"], "retired_not_viable", "{applied}");
    assert_eq!(applied["shadow_retired"], true, "{applied}");
    assert_eq!(applied["shadow_mutated"], true, "{applied}");
    assert_eq!(applied["canonical_rows_modified"], false, "{applied}");
    assert_eq!(applied["parity_before"]["status"], "residue", "{applied}");
    assert_eq!(applied["parity_after"]["status"], "absent", "{applied}");
    let detail = applied["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("fallback FTS shadow not viable on this engine")
            && detail.contains("settled state")
            && !detail.contains("once the corpus fits the bound"),
        "the retirement detail must read as terminal: {detail}"
    );

    let (objects_retired, markers_retired, canonical_retired) = snapshot();
    assert!(
        objects_retired.is_empty(),
        "every derived FTS object must be gone: {objects_retired:?}"
    );
    assert_eq!(
        markers_retired.len(),
        2,
        "both durable markers must be recorded: {markers_retired:?}"
    );
    assert_eq!(
        canonical_retired, canonical_before,
        "canonical rows must not change"
    );

    let settled_dry_run = cass(
        &["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"],
        bound,
    );
    assert!(
        settled_dry_run.status.success(),
        "settled dry-run: {}",
        describe(&settled_dry_run)
    );
    let settled_dry_run = json(&settled_dry_run);
    assert_eq!(
        settled_dry_run["parity"]["status"], "absent",
        "{settled_dry_run}"
    );
    assert_eq!(
        settled_dry_run["planned_action"], "none_shadow_retired_not_viable",
        "{settled_dry_run}"
    );
    assert_eq!(settled_dry_run["would_mutate"], false, "{settled_dry_run}");
    assert_eq!(
        settled_dry_run["apply_command"],
        serde_json::Value::Null,
        "{settled_dry_run}"
    );

    let repeated = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        bound,
    );
    assert!(
        repeated.status.success(),
        "repeat apply: {}",
        describe(&repeated)
    );
    let repeated = json(&repeated);
    assert_eq!(repeated["repair_kind"], "retired_not_viable", "{repeated}");
    assert_eq!(repeated["shadow_mutated"], false, "{repeated}");
    let (objects_repeated, markers_repeated, canonical_repeated) = snapshot();
    assert!(objects_repeated.is_empty(), "{objects_repeated:?}");
    assert_eq!(
        markers_repeated, markers_retired,
        "a repeat apply on a settled retirement must not rewrite its markers"
    );
    assert_eq!(canonical_repeated, canonical_before);

    // Retirement is not a dead end: once the bound admits the corpus, the
    // same command recreates the canonical contentless shadow.
    let unbounded = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        "0",
    );
    assert!(
        unbounded.status.success(),
        "unbounded apply: {}",
        describe(&unbounded)
    );
    let unbounded = json(&unbounded);
    assert_eq!(
        unbounded["repair_kind"], "failure_atomic_recreate",
        "{unbounded}"
    );
    assert_eq!(
        unbounded["parity_after"]["status"], "healthy",
        "{unbounded}"
    );
    assert_eq!(
        unbounded["repair_pending_marker_cleared"], true,
        "{unbounded}"
    );
    let storage = SqliteStorage::open_readonly(&db_path).unwrap();
    let raw = storage.raw();
    let ddl: String = raw
        .query("SELECT sql FROM sqlite_master WHERE name = 'fts_messages'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    let ddl: String = ddl.split_whitespace().collect();
    assert!(
        ddl.contains("content=''") && ddl.contains("contentless_delete=1"),
        "the recreated shadow must be the canonical one: {ddl}"
    );
    let docsize: i64 = raw
        .query("SELECT COUNT(*) FROM fts_messages_docsize")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(usize::try_from(docsize).unwrap(), message_count);
    let not_viable_markers: i64 = raw
        .query("SELECT COUNT(*) FROM meta WHERE key = 'fts_shadow_not_viable'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(
        not_viable_markers, 0,
        "a viable rebuild clears the retirement marker"
    );
    // The retirement also recorded the repair-pending marker that `cass
    // status` reports as `index.fallback_fts_repair.pending`; a verified
    // healthy rebuild must clear it too, or status keeps reporting a pending
    // repair for a shadow doctor just rebuilt.
    let pending_markers: i64 = raw
        .query("SELECT COUNT(*) FROM meta WHERE key = 'fts_fallback_repair_pending'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(
        pending_markers, 0,
        "a verified healthy rebuild clears the repair-pending marker"
    );
    storage.close_without_checkpoint().unwrap();

    let status = cass(&["status", "--json"], "0");
    assert!(status.status.success(), "status: {}", describe(&status));
    let status = json(&status);
    assert!(
        status["index"].get("fallback_fts_repair").is_none(),
        "status must not report a pending FTS repair after doctor rebuilt the shadow: {status}"
    );
}

fn seed_fts_liveness_sessions(home: &std::path::Path) {
    let codex_root = home.join(".codex");
    make_codex_session(
        &codex_root,
        "2026/09/01",
        "rollout-liveness-a.jsonl",
        "fts liveness alpha",
    );
    make_codex_session(
        &codex_root,
        "2026/09/01",
        "rollout-liveness-b.jsonl",
        "fts liveness beta",
    );
}

/// GH #413 follow-up (iify0): once this run's inline `fts_messages` shadow
/// writes exceed their budget the run skips the shadow and still completes:
/// the new sessions are searchable through the Quill index, the run exits 0,
/// and the reason is persisted where `status` (and doctor's snapshot) read
/// it. Plants a 1 s budget and a 1.5 s park inside the first flush, so the
/// first new conversation's flush trips the budget and the second one's is
/// skipped. (`--json` pins the stderr log filter, so the warn line is not an
/// observable here.) The negative control is a fresh archive indexed within
/// budget: no marker.
#[test]
fn gh413_inline_fts_shadow_writes_past_their_budget_suspend_and_the_run_still_completes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let codex_root = home.join(".codex");

    let full = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("seed the archive with a full index");
    assert!(
        full.status.success(),
        "seed full index failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );

    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-liveness-gamma.jsonl",
        "fts liveness gamma budgetprobe",
    );
    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-liveness-delta.jsonl",
        "fts liveness delta budgetprobe",
    );
    let parked = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_TEST_FTS_INLINE_FLUSH_PARK_MS", "1500")
        .env("CASS_FTS_INLINE_BUDGET_SECS", "1")
        .output()
        .expect("run an incremental index whose first shadow flush blows the budget");
    let stderr = String::from_utf8_lossy(&parked.stderr);
    let stdout = String::from_utf8_lossy(&parked.stdout);
    assert!(
        parked.status.success(),
        "a run whose shadow writes blew their budget must still complete; status={:?}\n\
         stdout={stdout}\nstderr={stderr}",
        parked.status
    );

    // Both new conversations landed: Quill (the lexical engine search uses)
    // finds them although the shadow skipped at least one of them.
    let search = base_cmd(home)
        .current_dir(home)
        .args(["search", "budgetprobe", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search the sessions indexed by the suspended run");
    assert!(
        search.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search --json output is JSON");
    // Each fixture session carries the probe word in two messages, so count
    // sessions (distinct source paths), not hits.
    let hits = json["hits"].as_array().expect("hits array");
    let sessions: std::collections::BTreeSet<&str> = hits
        .iter()
        .filter_map(|hit| hit["source_path"].as_str())
        .collect();
    assert_eq!(
        sessions.len(),
        2,
        "both sessions from the suspended run must be searchable through Quill: {json}"
    );

    // The reason is persisted where status (and doctor's snapshot) read it.
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the suspended run");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(true),
        "status must carry the suspended-shadow marker: {status_json}"
    );
    assert!(
        pending["detail"].as_str().is_some_and(|detail| {
            detail.contains("shadow writes suspended") && detail.contains("1 s budget")
        }),
        "the persisted detail names the suspension and the budget: {pending}"
    );

    // Negative control: a fresh archive whose incremental run stays inside the
    // same 1 s budget (no park) carries no marker at all.
    let control_tmp = TempDir::new().unwrap();
    let control_home = control_tmp.path();
    let control_data_dir = control_home.join("cass_data");
    fs::create_dir_all(&control_data_dir).unwrap();
    seed_fts_liveness_sessions(control_home);
    let control_full = base_cmd(control_home)
        .current_dir(control_home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("seed the control archive");
    assert!(
        control_full.status.success(),
        "control seed failed: {}",
        String::from_utf8_lossy(&control_full.stderr)
    );
    make_codex_session(
        &control_home.join(".codex"),
        "2026/09/02",
        "rollout-liveness-epsilon.jsonl",
        "fts liveness epsilon controlprobe",
    );
    let control = base_cmd(control_home)
        .current_dir(control_home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_INLINE_BUDGET_SECS", "1")
        .output()
        .expect("run an incremental index within budget");
    assert!(
        control.status.success(),
        "control run failed: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    let control_status = base_cmd(control_home)
        .current_dir(control_home)
        .args(["status", "--json", "--data-dir"])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the control run");
    let control_json: serde_json::Value =
        serde_json::from_slice(&control_status.stdout).expect("control status is JSON");
    assert!(
        control_json["index"].get("fallback_fts_repair").is_none(),
        "a run inside the budget must leave no marker: {control_json}"
    );
}

/// GH #413 follow-up (iify0): the paged post-publish shadow repair stops at
/// its per-page budget instead of wedging, the `index --full` run still exits
/// 0, and the reason is persisted where `status` reads it. The #439 PAGE_SLEEP
/// hook stands in for a slow engine page (3 s against a 1 s budget), so the
/// repair stops after its first page.
#[test]
fn gh413_paged_fts_shadow_repair_stops_at_its_page_budget_without_failing_the_run() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);

    let started = std::time::Instant::now();
    // Not `fts_repair_liveness_index_cmd`: its 5 s / 20 s stall settings are
    // calibrated for the #439 tests and aborted this run's `preparing` phase
    // (exit 70) on a loaded debug worker before the repair began (verify35).
    // The stall watchdog is not under test here; the page budget is.
    let output = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_REBUILD_BATCH_SIZE", "1")
        .env("CASS_TEST_FTS_REPAIR_PAGE_SLEEP_MS", "3000")
        .env("CASS_FTS_REPAIR_PAGE_BUDGET_SECS", "1")
        .output()
        .expect("run cass index --full with a repair page over its budget");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a repair page over its budget must not fail the run; status={:?} elapsed={elapsed:?}\n\
         stdout={stdout}\nstderr={stderr}",
        output.status
    );

    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the budget-stopped repair");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(true),
        "status must carry the stopped-repair marker: {status_json}\nstderr={stderr}"
    );
    assert!(
        pending["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("per-page budget")),
        "the persisted detail names the page budget: {pending}"
    );
}

/// GH #413 follow-up (iify0): with the shadow bound set below this fixture's
/// corpus, `index --full` refuses to (re)create the SQL-fallback shadow, says
/// so where `status` and `doctor` read it, and search still answers through
/// Quill. Raising the bound lets the next full run recreate it and clears the
/// marker.
#[test]
fn gh413_fts_shadow_over_its_corpus_bound_is_dropped_and_recreated_once_it_fits() {
    assert_gh413_fts_shadow_bound(false);
}

#[test]
fn gh413_legacy_readonly_resume_drops_oversized_shadow_before_opening_readers() {
    assert_gh413_fts_shadow_bound(true);
}

/// Make a completed checkpoint look like one whose rebuild was interrupted
/// before its first commit.
fn interrupt_lexical_rebuild(checkpoint_path: &std::path::Path) {
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(checkpoint_path).unwrap()).unwrap();
    checkpoint["completed"] = false.into();
    checkpoint["committed_offset"] = 0.into();
    checkpoint["processed_conversations"] = 0.into();
    checkpoint["indexed_docs"] = 0.into();
    checkpoint["committed_conversation_id"] = serde_json::Value::Null;
    checkpoint["committed_meta_fingerprint"] = serde_json::Value::Null;
    checkpoint["pending"] = serde_json::Value::Null;
    checkpoint.as_object_mut().unwrap().remove("execution_mode");
    fs::write(checkpoint_path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
}

/// The run after an interrupted one only finishes its search index and reads
/// no session. It succeeds, but it must not look like a run that read them
/// all, and a retry with its idempotency key must not return it.
#[test]
fn index_says_when_it_only_finished_an_interrupted_rebuild() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let index = |arguments: &[&str]| {
        let output = base_cmd(home)
            .current_dir(home)
            .args(arguments)
            .arg("--data-dir")
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("run cass index");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        (output.stdout, stderr)
    };
    let report = |key: &str| -> serde_json::Value {
        let arguments = [
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--idempotency-key",
            key,
        ];
        serde_json::from_slice(&index(&arguments).0).expect("index report")
    };

    let ordinary = report("first");
    assert_eq!(ordinary["conversations"], 2, "{ordinary}");
    assert!(ordinary.get("sources_scanned").is_none(), "{ordinary}");
    assert!(ordinary.get("hint").is_none(), "{ordinary}");

    make_codex_session(
        &home.join(".codex"),
        "2026/09/02",
        "rollout-late.jsonl",
        "a session written after the interrupted run",
    );
    interrupt_lexical_rebuild(&checkpoint_path);
    let resumed = report("second");
    assert_eq!(resumed["success"], true, "{resumed}");
    assert_eq!(resumed["sources_scanned"], false, "{resumed}");
    assert_eq!(resumed["conversations"], 2, "{resumed}");
    let hint = resumed["hint"].as_str().expect("hint");
    assert!(hint.contains("`cass index --full` again"), "{hint}");

    let repeated = report("second");
    assert_eq!(repeated["cached"], false, "{repeated}");
    assert_eq!(repeated["conversations"], 3, "{repeated}");
    assert!(repeated.get("sources_scanned").is_none(), "{repeated}");

    interrupt_lexical_rebuild(&checkpoint_path);
    let notice = "read no session files";
    let (_, resumed) = index(&["--progress", "plain", "index"]);
    assert!(resumed.contains(notice), "{resumed}");
    let (_, ordinary) = index(&["--progress", "plain", "index"]);
    assert!(ordinary.contains("index completed"), "{ordinary}");
    assert!(!ordinary.contains(notice), "{ordinary}");
}

/// The whole command must leave an archive alone that it has nothing new for:
/// any write of its own, however small, makes it read every stored message
/// again to certify the search index (q0lcf). A configured source is part of
/// what each run compares with the archive.
#[test]
fn an_index_run_that_finds_nothing_new_needs_no_content_audit() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(home.join(".config/cass")).unwrap();
    fs::write(
        home.join(".config/cass/sources.toml"),
        "[[sources]]\nname = \"laptop\"\ntype = \"ssh\"\nhost = \"user@laptop.invalid\"\npaths = [\"~/.codex/sessions\"]\n",
    )
    .unwrap();
    seed_fts_liveness_sessions(home);
    let run = |arguments: &[&str]| -> serde_json::Value {
        let output = base_cmd(home)
            .args(arguments)
            .arg("--data-dir")
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            // Every session here is finished as soon as it is written.
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
            .output()
            .expect("run cass");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).expect("cass printed JSON")
    };
    let index = || run(&["index", "--json", "--no-progress-events"]);
    let last_indexed_at = || {
        let status = run(&["status", "--json"]);
        assert_eq!(status["index"]["status"], "ready", "{status}");
        let time = status["index"]["last_indexed_at"].as_str();
        chrono::DateTime::parse_from_rfc3339(time.expect("last_indexed_at")).unwrap()
    };

    index();
    let mut previous = last_indexed_at();
    for run in 0..2 {
        let report = index();
        let certification = &report["indexing_stats"]["lexical_certification"];
        assert_eq!(certification["status"], "current", "run {run}: {report}");
        assert_eq!(
            certification["content_audit"], "not_needed",
            "run {run}: {report}"
        );
        let latest = last_indexed_at();
        assert!(latest > previous, "run {run}: {previous} -> {latest}");
        previous = latest;
    }

    make_codex_session(
        &home.join(".codex"),
        "2026/09/02",
        "rollout-later.jsonl",
        "a session written between two runs",
    );
    let report = index();
    let certification = &report["indexing_stats"]["lexical_certification"];
    assert_eq!(certification["status"], "renewed", "{report}");
    assert_eq!(certification["content_audit"], "ran", "{report}");
    assert!(last_indexed_at() > previous);
}

fn assert_gh413_fts_shadow_bound(legacy_checkpoint: bool) {
    use frankensqlite::compat::RowExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);

    // Seed with an unbounded shadow first, so the bounded run below exercises
    // the preflight drop of an existing, populated shadow.
    let seed = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
        .output()
        .expect("seed the archive with a shadow");
    assert!(
        seed.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );

    let db_path = data_dir.join("agent_search.db");
    let canonical_rows = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = ["conversations", "messages"].map(|table| {
            storage
                .raw()
                .query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        storage.close_without_checkpoint().unwrap();
        rows
    };
    let canonical_before = canonical_rows();
    assert_eq!(canonical_before[0].len(), 2);
    assert!(canonical_before[1].len() > 1);
    {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let shadow_rows = storage
            .raw()
            .query("SELECT COUNT(*) FROM fts_messages")
            .unwrap();
        assert!(
            shadow_rows[0].get_typed::<i64>(0).unwrap() > 1,
            "the bounded run must start with a populated oversized shadow"
        );
        storage.close_without_checkpoint().unwrap();
    }

    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let initial_checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert_eq!(initial_checkpoint["completed"], true);
    if legacy_checkpoint {
        // The original GH #413 archive had a matching-path checkpoint of the
        // current version without execution_mode. A copied checkpoint with
        // the old path takes the ordinary writable route and cannot exercise
        // this regression.
        assert_eq!(initial_checkpoint["version"], 3);
        assert_eq!(
            initial_checkpoint["db"]["db_path"].as_str().unwrap(),
            fs::canonicalize(&db_path).unwrap().to_str().unwrap()
        );
        interrupt_lexical_rebuild(&checkpoint_path);
    }

    let bounded = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "1")
        .output()
        .expect("run an incremental index under a one-message shadow bound");
    assert!(
        bounded.status.success(),
        "dropping an oversized shadow must not fail the run: {}",
        String::from_utf8_lossy(&bounded.stderr)
    );

    let bounded_json: serde_json::Value =
        serde_json::from_slice(&bounded.stdout).expect("bounded index output is JSON");
    let strategy_reason = &bounded_json["indexing_stats"]["lexical_strategy_reason"];
    if legacy_checkpoint {
        assert_eq!(
            strategy_reason, "readonly_fast_resume_incomplete_nonresumable_lexical_rebuild",
            "the legacy fixture must exercise the readonly restart: {bounded_json}"
        );
    } else {
        assert_ne!(
            strategy_reason, "readonly_fast_resume_incomplete_nonresumable_lexical_rebuild",
            "the original test must retain ordinary-path coverage: {bounded_json}"
        );
    }
    // Inspect completion before search, which can repair a stale generation.
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert_eq!(checkpoint["completed"], true, "{checkpoint}");
    assert_eq!(
        checkpoint["execution_mode"], "shared_writer",
        "{checkpoint}"
    );
    for field in ["db_path", "total_conversations", "storage_fingerprint"] {
        assert_eq!(
            checkpoint["db"][field], initial_checkpoint["db"][field],
            "the completed checkpoint must preserve canonical {field}: {checkpoint}"
        );
    }
    assert_eq!(
        checkpoint["db"]["total_messages"].as_u64().unwrap(),
        canonical_before[1].len() as u64,
        "the completed checkpoint must retain the exact canonical message count"
    );
    assert_eq!(
        checkpoint["indexed_docs"],
        initial_checkpoint["indexed_docs"]
    );
    assert_eq!(
        canonical_rows(),
        canonical_before,
        "shadow preflight and lexical rebuild must preserve every canonical row and field"
    );

    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the drop");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    // GH #495: the drop over the bound is a settled retirement. Status keeps
    // the reason but does not report it as a pending repair.
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(false),
        "a retired shadow is not a pending repair: {status_json}"
    );
    assert_eq!(
        pending["retired_not_viable"],
        serde_json::json!(true),
        "status must carry the dropped-shadow marker: {status_json}"
    );
    assert!(
        pending["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("not viable on this engine")),
        "the persisted detail names the bound: {pending}"
    );

    let doctor = base_cmd(home)
        .current_dir(home)
        .args(["doctor", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("doctor after the drop");
    let doctor_json: serde_json::Value =
        serde_json::from_slice(&doctor.stdout).expect("doctor --json output is JSON");
    let fts_check = doctor_json["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == "fts_table"))
        .cloned()
        .unwrap_or_else(|| panic!("doctor must report an fts_table check: {doctor_json}"));
    assert_eq!(fts_check["status"], "pass", "{fts_check}");
    assert!(
        fts_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("dropped on purpose")),
        "doctor says the drop was deliberate: {fts_check}"
    );

    let search = base_cmd(home)
        .current_dir(home)
        .args(["search", "liveness", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search without a shadow");
    assert!(
        search.status.success(),
        "search failed without the shadow: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search --json output is JSON");
    let sessions: std::collections::BTreeSet<&str> = search_json["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit["source_path"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        sessions.len(),
        2,
        "Quill answers the search for both seeded sessions with the shadow gone: {search_json}"
    );

    // The corpus fits again (bound lifted): the next full run recreates the
    // shadow and clears the marker.
    let recreate = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
        .output()
        .expect("full index with the bound lifted");
    assert!(
        recreate.status.success(),
        "recreate run failed: {}",
        String::from_utf8_lossy(&recreate.stderr)
    );
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the recreate");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    assert!(
        status_json["index"].get("fallback_fts_repair").is_none(),
        "a recreated shadow leaves no marker: {status_json}"
    );
}

#[test]
fn gh439_slow_post_publish_fts_repair_is_not_aborted_while_it_heartbeats() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);

    let started = std::time::Instant::now();
    // Discrimination: four pages at 12 s each = 48 s of repair work under a
    // 40 s abort window. With the per-page heartbeat every silent stretch is
    // 12 s (< 40 s) and the run survives; without it the 48 s stretch would
    // exceed the window and abort. The window is deliberately wider than the
    // parked variant's 20 s so a slow `preparing` phase on a loaded fleet
    // worker (debug build) cannot trip the abort before the repair starts.
    let output = fts_repair_liveness_index_cmd(home, &data_dir)
        .env("CASS_TEST_FTS_REPAIR_PAGE_SLEEP_MS", "12000")
        .env("CASS_INDEX_STALL_DETECT_SECS", "10")
        .env("CASS_INDEX_STALL_ABORT_SECS", "40")
        .env("CASS_INDEX_FINALIZE_ABORT_SECS", "40")
        .output()
        .expect("run cass index --full with a slow FTS repair");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a slow-but-heartbeating post-publish FTS repair must not be aborted (GH #439); \
         status={:?} elapsed={elapsed:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(
        elapsed >= std::time::Duration::from_secs(48),
        "the repair must actually have paged with the injected sleep (four messages, one \
         per page, 12 s each); elapsed={elapsed:?}\nstderr={stderr}"
    );
    // `index --json` interleaves single-line liveness events with the run's
    // pretty-printed summary, so the summary is the last JSON *document* on
    // stdout, not the last line.
    let mut documents =
        serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>();
    let mut payload = None;
    while let Some(Ok(document)) = documents.next() {
        payload = Some(document);
    }
    let payload = payload.unwrap_or_else(|| {
        panic!("index --json wrote no JSON summary\nstdout={stdout}\nstderr={stderr}")
    });
    assert_eq!(payload["success"].as_bool(), Some(true), "{payload}");
    assert!(
        payload["messages"].as_i64().unwrap_or_default() >= 4,
        "both seeded sessions must be ingested: {payload}"
    );
}

/// GH #382 / #515: final checkpoint timeout must end the process that still
/// owns the writable operation. Returning success used to detach its thread
/// and release maintenance admission while that writer could continue. The
/// same 1 s budget now exits 70 with a checkpoint-timeout diagnostic; durable
/// messages remain intact and a separate unparked index can recover immediately.
/// This deliberately changes the old timeout-success contract. A successful
/// checkpoint still exits 0 and truncates the WAL as before.
#[test]
fn gh382_final_wal_checkpoint_is_bounded_and_leaves_the_wal_for_the_next_run() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let db_path = data_dir.join("agent_search.db");
    let wal_path = data_dir.join("agent_search.db-wal");

    let started = std::time::Instant::now();
    let output = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        // Discrimination by wall clock: a full run of this fixture has taken
        // 55 s on a loaded debug-build fleet worker, so the park is 300 s
        // against a 1 s budget — a run that waited for the parked checkpoint
        // cannot finish under 300 s; a bounded one finishes in the base time
        // plus one second, so the long park costs a passing run nothing.
        .env("CASS_TEST_WAL_CHECKPOINT_PARK_MS", "300000")
        .env("CASS_INDEX_FINAL_WAL_CHECKPOINT_TIMEOUT_SECS", "1")
        .output()
        .expect("run cass index --full with a parked final checkpoint");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(70),
        "a timed-out checkpoint must terminate its writer before releasing admission; \
         status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let timeout = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|value| value["kind"] == "wal-checkpoint-timeout")
        .unwrap_or_else(|| panic!("no checkpoint-timeout envelope on stderr:\n{stderr}"));
    assert_eq!(timeout["success"], false, "{timeout}");
    assert_eq!(timeout["code"], 70, "{timeout}");
    assert_eq!(timeout["retryable"], true, "{timeout}");
    assert_eq!(timeout["context"], "index run", "{timeout}");
    assert_eq!(timeout["deadline_ms"], 1_000, "{timeout}");
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .output()
        .expect("run cass status after the reaped checkpoint");
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap_or_else(|err| {
        panic!(
            "status --json must print JSON ({err}); stdout={} stderr={}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        )
    });
    assert_eq!(
        status["rebuild"]["active"], false,
        "a reaped checkpoint owner must not retain active indexing admission: {status}"
    );
    let archive_contents = || {
        use coding_agent_search::franken_sync::compat::{
            ConnectionExt, OpenFlags, RowExt, open_with_flags,
        };

        let connection =
            open_with_flags(&db_path.to_string_lossy(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("strictly read the durable archive after checkpoint process exit");
        let messages = connection
            .query_map_collect(
                "SELECT content FROM messages ORDER BY content",
                &[],
                |row| row.get_typed::<String>(0),
            )
            .expect("canonical messages");
        for row in connection.query("PRAGMA integrity_check").unwrap() {
            assert_eq!(row.get_typed::<String>(0).unwrap(), "ok");
        }
        assert!(
            connection
                .query("PRAGMA foreign_key_check")
                .unwrap()
                .is_empty()
        );
        connection.close_without_checkpoint().unwrap();
        messages
    };
    let expected_messages = [
        "fts liveness alpha",
        "fts liveness alpha_response",
        "fts liveness beta",
        "fts liveness beta_response",
    ];
    assert_eq!(archive_contents(), expected_messages);
    let parked_elapsed = elapsed;
    // A WAL that still carries frames is larger than its 32-byte header; a
    // truncated one (frankensqlite keeps the header on TRUNCATE) is exactly 32.
    const WAL_HEADER_BYTES: u64 = 32;
    let wal_bytes_after_parked_run = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        wal_bytes_after_parked_run > WAL_HEADER_BYTES,
        "the interrupted checkpoint must leave the WAL frames for the next opener; \
         wal_bytes={wal_bytes_after_parked_run}\nstderr={stderr}"
    );

    let started = std::time::Instant::now();
    let output = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .output()
        .expect("run a plain cass index without the park");
    let plain_elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "the next plain run must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(archive_contents(), expected_messages);
    assert!(
        fs::read(data_dir.join("index-run.lock"))
            .unwrap()
            .is_empty()
    );
    // The bound, measured against the same worker's load: a run that waited
    // for the 300 s park would take at least the plain run plus 300 s; a
    // bounded one takes the plain run plus about a second (the budget) plus
    // the full run's own base cost, which reached 55 s over the plain
    // incremental run on a loaded debug worker (hz3, 2026-12-26). 250 s keeps
    // the discrimination: the parked path is at least 300 s over the base.
    assert!(
        parked_elapsed < plain_elapsed + std::time::Duration::from_secs(250),
        "the parked run must return once the 1 s checkpoint budget passes, not wait for \
         the 300 s park; parked={parked_elapsed:?} plain={plain_elapsed:?}\nstderr={stderr}"
    );
    let wal_bytes_after_plain_run = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        wal_bytes_after_plain_run <= WAL_HEADER_BYTES
            && wal_bytes_after_plain_run < wal_bytes_after_parked_run,
        "the next unparked run must truncate the WAL the bounded run left behind \
         (header only, at most {WAL_HEADER_BYTES} bytes); before={wal_bytes_after_parked_run} \
         after={wal_bytes_after_plain_run}"
    );
}

#[test]
fn gh439_parked_post_publish_fts_repair_still_aborts_with_the_index_stalled_envelope() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);

    let output = fts_repair_liveness_index_cmd(home, &data_dir)
        .env("CASS_TEST_FTS_REPAIR_PARK_MS", "40000")
        .output()
        .expect("run cass index --full with a parked FTS repair");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(70),
        "a repair that parks without heartbeating is a wedge and must still abort; \
         status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let envelope = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|value| value["kind"].as_str() == Some("index-stalled"))
        .unwrap_or_else(|| panic!("no index-stalled envelope on stderr:\n{stderr}"));
    assert_eq!(envelope["success"].as_bool(), Some(false));
    assert_eq!(envelope["code"].as_i64(), Some(70));
    assert_eq!(envelope["retryable"].as_bool(), Some(true));
    assert!(
        envelope["stall_elapsed_ms"]
            .as_u64()
            .is_some_and(|ms| ms >= 20_000),
        "{envelope}"
    );
    assert!(envelope["phase"].is_string(), "{envelope}");
    assert!(
        envelope["hint"]
            .as_str()
            .is_some_and(|hint| !hint.is_empty()),
        "{envelope}"
    );
}

/// GH #440 / WS-B.3: a `--force-rebuild` interrupted after a staged engine
/// commit but before the checkpoint write leaves the staging MANIFEST ahead
/// of `.lexical-rebuild-state.json`. v0.7.1 then re-inserted already-live
/// identities on the next plain `cass index`, the engine refused the
/// duplicates, and the run exited 9. The resume path now reconciles the gap
/// through identity-idempotent upserts.
///
/// - Precondition, proven not assumed: the kill hook records the gap it
///   opened (`committed_indexed_docs > checkpoint_indexed_docs`) and the test
///   asserts it before killing, so a green run cannot come from an interrupt
///   that happened to land outside the window.
/// - Positive observable: the next plain `cass index` exits 0 and a lexical
///   search finds every seeded session exactly once (no duplicate identities,
///   nothing lost).
///
/// No-claim: this is a six-session fixture, not the reporter's archive; it
/// proves the resume contract, not its scale.
#[test]
fn gh440_plain_index_resumes_a_force_rebuild_killed_between_commit_and_checkpoint() {
    assert_plain_index_recovers_killed_lexical_commit(false);
}

/// GH #496: the final ingest tail must enter the durable pending-commit
/// protocol before segment folding, even when no periodic commit was due.
#[test]
fn gh496_plain_index_resumes_a_fresh_tail_killed_between_commit_and_checkpoint() {
    assert_plain_index_recovers_killed_lexical_commit(true);
}

fn assert_plain_index_recovers_killed_lexical_commit(final_tail: bool) {
    use std::io::Write;
    use std::process::{Command as StdCommand, Stdio};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");
    let sessions = 6_usize;
    for n in 0..sessions {
        let source = make_codex_session(
            &codex_root,
            "2026/09/02",
            &format!("rollout-resume-{n}.jsonl"),
            &format!("resumeprobe session {n}"),
        );
        // Canonical history also contains acknowledgements omitted from the
        // lexical index. Resume must not substitute indexed-doc counts for
        // these canonical rows (the September 4 GH #440 follow-up).
        let acknowledgement = serde_json::json!({
            "timestamp": "2026-09-02T12:00:00Z",
            "type": "response_item",
            "payload": {"type":"message", "role":"assistant",
                "content":[{"type":"output_text", "text":"OK"}]}
        });
        writeln!(
            OpenOptions::new().append(true).open(source).unwrap(),
            "{acknowledgement}"
        )
        .unwrap();
    }

    // A live generation first, so the force-rebuild builds into staging.
    let initial = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("initial full index");
    assert!(
        initial.status.success(),
        "initial index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&initial.stdout),
        String::from_utf8_lossy(&initial.stderr)
    );
    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let initial_checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert!(
        initial_checkpoint["db"]["total_messages"].as_u64().unwrap()
            > initial_checkpoint["indexed_docs"].as_u64().unwrap(),
        "fixture must contain canonical messages excluded from lexical search: {initial_checkpoint}"
    );

    // Keep the original middle-batch case at one commit per conversation,
    // parked after commit two. The tail case disables periodic commits and
    // parks at the first commit, after every canonical document was ingested.
    let kill_after_commits = if final_tail { "1" } else { "2" };
    let commit_conversations = if final_tail { "1000" } else { "1" };
    let sentinel = data_dir.join(if final_tail {
        "gh496-tail-kill-sentinel.json"
    } else {
        "gh440-kill-sentinel.json"
    });
    let mut rebuild = StdCommand::new(assert_cmd::cargo::cargo_bin!("cass"));
    rebuild
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--force-rebuild",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CODEX_HOME", &codex_root)
        .env(
            "CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMIT_SENTINEL",
            &sentinel,
        )
        .env(
            "CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMITS",
            kill_after_commits,
        )
        .env(
            "CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMIT_SLEEP_MS",
            "60000",
        )
        .env("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_BATCH_FETCH_CONVERSATIONS",
            "1",
        )
        .env(
            "CASS_TANTIVY_REBUILD_COMMIT_EVERY_CONVERSATIONS",
            commit_conversations,
        )
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_CONVERSATIONS",
            commit_conversations,
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if final_tail {
        // Child-local limits exceed this six-session corpus across every
        // periodic commit trigger; inherited small benchmark settings must
        // not turn the final-tail test into another middle-batch test.
        for name in [
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_MESSAGES",
            "CASS_TANTIVY_REBUILD_COMMIT_EVERY_MESSAGES",
        ] {
            rebuild.env(name, "1000000");
        }
        for name in [
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_MESSAGE_BYTES",
            "CASS_TANTIVY_REBUILD_COMMIT_EVERY_MESSAGE_BYTES",
        ] {
            rebuild.env(name, "16777216");
        }
    }
    let mut child = rebuild.spawn().expect("spawn force-rebuild");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    let payload: serde_json::Value = loop {
        if let Ok(raw) = fs::read(&sentinel)
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw)
        {
            break value;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("force-rebuild exited ({status:?}) before reaching the kill window");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "force-rebuild never reached staged commit {kill_after_commits}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let checkpoint_docs = payload["checkpoint_indexed_docs"].as_u64().unwrap_or(0);
    let committed_docs = payload["committed_indexed_docs"].as_u64().unwrap_or(0);
    assert!(
        committed_docs > checkpoint_docs,
        "the kill window must have the authority ahead of the checkpoint: {payload}"
    );
    if final_tail {
        assert_eq!(
            committed_docs,
            initial_checkpoint["indexed_docs"].as_u64().unwrap(),
            "the interrupted tail commit must contain the full native document set: {payload}"
        );
    }
    // 7qirz: mid-rebuild, the lock names the rebuild, not the last preflight
    // step (which is what #483/#497 operators saw for a whole 42-minute pass).
    // Windows refuses reads of a byte range another process holds locked
    // (os error 33), so cass mirrors the lock's metadata into
    // index-run.lock.meta and reads that on a lock conflict
    // (asset_state::index_run_lock_metadata_sidecar_path). Do the same.
    let lock = fs::read_to_string(data_dir.join("index-run.lock"))
        .or_else(|_| fs::read_to_string(data_dir.join("index-run.lock.meta")))
        .expect("index-run.lock (or its metadata sidecar) while the rebuild is parked");
    assert!(
        lock.lines().any(|line| line == "phase=lexical:rebuild"),
        "the lock must name the active rebuild: {lock}"
    );
    child.kill().expect("kill parked force-rebuild");
    let _ = child.wait();

    // The next plain index must resume through the gap, not exit 9.
    let resumed = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("plain index after kill");
    let stdout = String::from_utf8_lossy(&resumed.stdout);
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "plain index after an interrupted force-rebuild must exit 0 (GH #440); \
         stdout={stdout}\nstderr={stderr}"
    );

    // Search can heal a stale checkpoint. Check resume and the unchanged
    // incremental pass first, so that repair cannot hide incomplete work.
    for round in 0..2 {
        let checkpoint: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
        assert_eq!(checkpoint["completed"], true, "{checkpoint}");
        assert_eq!(
            checkpoint["db"], initial_checkpoint["db"],
            "resume must replace its pending fingerprint and retain canonical counts: {checkpoint}"
        );
        let status = base_cmd(home)
            .current_dir(home)
            .args([
                "status",
                "--json",
                "--stale-threshold",
                "3600",
                "--data-dir",
            ])
            .arg(&data_dir)
            .output()
            .expect("status after resume");
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["index"]["status"], "ready", "{status}");
        if round == 0 {
            base_cmd(home)
                .current_dir(home)
                .args(["index", "--json", "--no-progress-events", "--data-dir"])
                .arg(&data_dir)
                .env("CASS_AUTO_REFRESH", "0")
                .assert()
                .success();
        }
    }

    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "resumeprobe",
            "--json",
            "--limit",
            "50",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search after resume");
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).unwrap_or_else(|err| {
            panic!(
                "search json: {err}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&search.stdout),
                String::from_utf8_lossy(&search.stderr)
            )
        });
    let hits = search_json["hits"].as_array().expect("hits array");
    // Each hit is one message; every session has two messages carrying the
    // probe word. Identity = (source_path, line_number): a duplicate identity
    // surviving the resume shows up as the same pair twice.
    let mut identities: Vec<(String, i64)> = hits
        .iter()
        .map(|hit| {
            (
                hit["source_path"].as_str().unwrap_or_default().to_string(),
                hit["line_number"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    let total_hits = identities.len();
    identities.sort();
    identities.dedup();
    assert_eq!(
        identities.len(),
        total_hits,
        "no duplicate identities may survive the resume: {search_json}"
    );
    let mut sources: Vec<&str> = identities.iter().map(|(path, _)| path.as_str()).collect();
    sources.dedup();
    assert_eq!(
        sources.len(),
        sessions,
        "every seeded session must be found after resume: {search_json}"
    );
}

/// GH #441 / WS-B.1b: an archive that fragmented under v0.7.1 (one Quill
/// segment per session, hundreds of them) is repaired by an ordinary
/// `cass index`, and the observation surfaces tell the operator before and
/// after. The fragmented state is built deliberately with the
/// `CASS_TEST_SKIP_POST_RUN_LEXICAL_MAINTENANCE` hook (a full rebuild that
/// commits per conversation and skips the final merge), which is exactly the
/// on-disk shape of the reporter's and the owner's archives.
///
/// - Planted state, asserted not assumed: after the fragmenting build,
///   `status --json` reports `index.segment_files` above the pressure bound
///   and `doctor --json` reports `index_segments` as a warning that names
///   the incremental `cass index` remedy (#453: not the full rebuild the
///   fragmented footprint may block).
/// - Positive observable: after one more session is ingested by a plain
///   `cass index` (no flags, no hook), the post-run maintenance folds the
///   generation below the bound, doctor's `index_segments` passes, and a
///   lexical search finds every session.
///
/// No-claim: the query-fuel exhaustion the reporter hit needs an archive far
/// larger than this fixture; this proves consolidation and its reporting.
#[test]
fn gh441_plain_index_consolidates_a_fragmented_generation_and_doctor_reports_it() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");
    let fragmented_sessions = 40_usize;
    for n in 0..fragmented_sessions {
        make_codex_session(
            &codex_root,
            "2026/09/02",
            &format!("rollout-frag-{n}.jsonl"),
            &format!("fragmentprobe session {n}"),
        );
    }

    let status_segment_files = |data_dir: &std::path::Path| -> u64 {
        let out = base_cmd(home)
            .current_dir(home)
            .args(["status", "--json", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("cass status --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "status json: {err}\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        payload["index"]["segment_files"]
            .as_u64()
            .unwrap_or_else(|| panic!("index.segment_files must be an integer: {payload}"))
    };
    let doctor_index_segments = |data_dir: &std::path::Path| -> serde_json::Value {
        let out = base_cmd(home)
            .current_dir(home)
            .args(["doctor", "--json", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("cass doctor --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "doctor json: {err}\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"].as_str() == Some("index_segments"))
            .cloned()
            .unwrap_or_else(|| panic!("index_segments check missing: {payload}"))
    };

    // Fragmenting build: one commit per conversation, final merge skipped.
    let fragment = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_TEST_SKIP_POST_RUN_LEXICAL_MAINTENANCE", "1")
        .env("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_BATCH_FETCH_CONVERSATIONS",
            "1",
        )
        .env("CASS_TANTIVY_REBUILD_COMMIT_EVERY_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_CONVERSATIONS",
            "1",
        )
        .output()
        .expect("fragmenting full index");
    assert!(
        fragment.status.success(),
        "fragmenting build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fragment.stdout),
        String::from_utf8_lossy(&fragment.stderr)
    );
    let before = status_segment_files(&data_dir);
    assert!(
        before > 32,
        "the planted fragmentation must exceed the pressure bound (segment_files={before})"
    );
    let warn = doctor_index_segments(&data_dir);
    assert_eq!(warn["status"].as_str(), Some("warn"), "{warn}");
    assert_eq!(warn["fix_available"].as_bool(), Some(true), "{warn}");
    // #453: the remedy is the incremental run this test performs next (its
    // maintenance pass folds the generation), not a full rebuild, which the
    // fragmented index's own disk footprint may block.
    assert!(
        warn["message"]
            .as_str()
            .is_some_and(|m| m.contains("Run `cass index`")),
        "the warning must name the incremental remedy: {warn}"
    );

    // One more session, then an ordinary incremental run: the post-run
    // maintenance must fold the generation.
    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-frag-late.jsonl",
        "fragmentprobe late",
    );
    let consolidate = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("plain incremental index");
    assert!(
        consolidate.status.success(),
        "plain index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&consolidate.stdout),
        String::from_utf8_lossy(&consolidate.stderr)
    );
    // Files on disk are an upper bound: the engine keeps folded inputs around
    // for a while after a merge (observed: 40 files before, 42 after a fold
    // that left two live segments). The number a query pays for is the live
    // segment count from the engine's reader, so that is what consolidation
    // is judged on; `status.index.segment_files` stays the disk footprint.
    let index_dir = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
    let live_after = coding_agent_search::search::quill_bridge::live_segment_count(&index_dir)
        .expect("published Quill index after the incremental run");
    assert!(
        live_after <= 32,
        "post-run maintenance must consolidate the generation (files before={before}, live segments after={live_after})"
    );
    let pass = doctor_index_segments(&data_dir);
    assert_eq!(pass["status"].as_str(), Some("pass"), "{pass}");

    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "fragmentprobe",
            "--json",
            "--limit",
            "200",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search after consolidation");
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search json");
    let mut sources: Vec<&str> = search_json["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .filter_map(|hit| hit["source_path"].as_str())
        .collect();
    sources.sort_unstable();
    sources.dedup();
    assert_eq!(
        sources.len(),
        fragmented_sessions + 1,
        "every session must survive consolidation: {search_json}"
    );
}

/// GH #453: after the maintenance merge folds a generation, the folded
/// segment files stay on disk until the engine's grace-period sweep has seen
/// them unreferenced by both MANIFEST slots; back-to-back incremental runs
/// therefore leave a growing population of `seg-*.fslx` files behind one or
/// two live segments. cass must (a) size the full-rebuild headroom from the
/// LIVE bytes, not the recursive directory size, (b) report the retired
/// bytes and the path that reclaims them, and (c) offer `cass index --gc` as
/// that path.
///
/// The reclamation itself needs the engine's 300 s grace to elapse and is
/// proven with clock injection in the engine's own suite
/// (`later_publications_do_not_postpone_a_receipted_retirement`,
/// `retired_merge_inputs_are_reclaimed_while_an_older_reader_keeps_working`);
/// `gh453_gc_reclaims_folded_segments_after_the_grace_period` (ignored)
/// waits it out against the real binary.
#[test]
fn gh453_back_to_back_runs_report_retired_segments_and_size_headroom_from_live_bytes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");

    let snapshot = gh453_run_rounds(home, &data_dir, &codex_root, 3);
    assert!(
        snapshot.segment_files > snapshot.live_segments,
        "folded inputs must still be on disk after back-to-back runs: {snapshot:?}"
    );
    assert!(
        snapshot.retired_segment_bytes > 0,
        "doctor must report the retired bytes: {snapshot:?}"
    );
    assert_eq!(
        snapshot.retired_segment_files,
        snapshot.segment_files - snapshot.live_segments,
        "every unreferenced segment file is retired: {snapshot:?}"
    );
    assert!(
        snapshot.lexical_index_bytes < snapshot.recursive_index_bytes,
        "the live figure must exclude the retired files: {snapshot:?}"
    );
    assert_eq!(
        snapshot.db_growth_allowance_bytes,
        snapshot.db_bundle_bytes / 16,
        "{snapshot:?}"
    );
    assert!(
        snapshot.migration_copy_bytes == 0
            || snapshot.migration_copy_bytes == snapshot.db_bundle_bytes,
        "the db is copied whole or not at all: {snapshot:?}"
    );
    assert_eq!(
        snapshot.lexical_rebuild_basis_bytes, snapshot.lexical_index_bytes,
        "a live index sizes the rebuild: {snapshot:?}"
    );
    assert_eq!(
        snapshot.required_bytes,
        (512_u64 * 1024 * 1024).max(
            snapshot.lexical_rebuild_basis_bytes * 9 / 4
                + snapshot.db_growth_allowance_bytes
                + snapshot.migration_copy_bytes
        ),
        "the requirement charges only live lexical bytes: {snapshot:?}"
    );
    let retired_note = snapshot
        .notes
        .iter()
        .find(|note| note.contains("merge-retired segment file"))
        .unwrap_or_else(|| panic!("readiness must explain the retired bytes: {snapshot:?}"));
    assert!(retired_note.contains("cass index --gc"), "{retired_note}");

    // `cass index --gc` inside the grace period: a truthful no-op report.
    let gc = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass index --gc");
    assert!(
        gc.status.success(),
        "gc failed: stdout={} stderr={}",
        String::from_utf8_lossy(&gc.stdout),
        String::from_utf8_lossy(&gc.stderr)
    );
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).expect("gc json");
    assert_eq!(gc_json["success"], true, "{gc_json}");
    assert_eq!(
        gc_json["live_segments"].as_u64(),
        Some(snapshot.live_segments)
    );
    assert_eq!(
        gc_json["segment_files_before"].as_u64(),
        Some(snapshot.segment_files),
        "{gc_json}"
    );
    assert_eq!(gc_json["reclaimed_files"].as_u64(), Some(0), "{gc_json}");
    assert_eq!(gc_json["grace_secs"].as_u64(), Some(300), "{gc_json}");
    assert_eq!(
        gc_json["retired_bytes_after"].as_u64(),
        Some(snapshot.retired_segment_bytes),
        "{gc_json}"
    );

    // The flag is exclusive with a real run and refuses without an index.
    let conflict = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--full", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("conflicting flags");
    assert!(!conflict.status.success());
    let missing = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(home.join("no_such_data_dir"))
        .output()
        .expect("gc without an index");
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        missing_stderr.contains("missing-index")
            || missing_stderr.contains("no published lexical index"),
        "stderr={missing_stderr}"
    );
    assert!(
        !home.join("no_such_data_dir").join("index").exists(),
        "--gc must never create an index"
    );
}

/// GH #453, the slow half: with the grace period elapsed, `cass index --gc`
/// unlinks every folded input and the live figure equals the directory.
/// Ignored because it sleeps past the engine's 300 s grace; run with
/// `cargo test --test cli_index gh453_gc_reclaims -- --ignored --nocapture`.
#[test]
#[ignore = "sleeps past the engine's 300 s garbage grace period"]
fn gh453_gc_reclaims_folded_segments_after_the_grace_period() {
    gh453_assert_reclamation_after_grace(false);
}

/// Later publications must not restart the grace clock for older retirements.
#[test]
#[ignore = "sleeps past the engine's 300 s garbage grace period"]
fn gh453_gc_reclaims_despite_publication_during_the_grace_period() {
    gh453_assert_reclamation_after_grace(true);
}

fn gh453_assert_reclamation_after_grace(publish_during_grace: bool) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");

    // Two rounds have retired the original fold and leave room for one new
    // segment below the four-segment merge threshold. The quiet control keeps
    // its original three-round fixture.
    let rounds = if publish_during_grace { 2 } else { 3 };
    let before = gh453_run_rounds(home, &data_dir, &codex_root, rounds);
    assert!(before.retired_segment_files > 0, "{before:?}");
    eprintln!("gh453: before grace: {before:?}");
    let grace_start = std::time::Instant::now();
    let recent_publication_start = if publish_during_grace {
        let index_dir = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
        let manifest_before = fs::read(index_dir.join("MANIFEST")).expect("published manifest");
        std::thread::sleep(std::time::Duration::from_secs(150));
        make_codex_session(
            &codex_root,
            "2026/09/07",
            "rollout-453-during-grace.jsonl",
            "reclaimprobe publication during grace",
        );
        let publication_start = std::time::Instant::now();
        let run = base_cmd(home)
            .current_dir(home)
            .args(["index", "--json", "--no-progress-events", "--data-dir"])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("publish during the retirement grace period");
        assert!(
            run.status.success(),
            "publication failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_ne!(
            fs::read(index_dir.join("MANIFEST")).expect("successor manifest"),
            manifest_before,
            "the intervening index must publish a successor generation"
        );
        assert!(
            grace_start.elapsed() < std::time::Duration::from_secs(300),
            "the intervening publication must finish before the original grace expires"
        );
        let during = gh453_snapshot(home, &data_dir);
        assert_eq!(
            during.retired_segment_files, before.retired_segment_files,
            "this fixture must preserve the original retired population: {during:?}"
        );
        Some(publication_start)
    } else {
        None
    };
    std::thread::sleep(std::time::Duration::from_secs(305).saturating_sub(grace_start.elapsed()));

    let gc = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass index --gc");
    if let Some(publication_start) = recent_publication_start {
        assert!(
            publication_start.elapsed() < std::time::Duration::from_secs(300),
            "GC must finish while the intervening publication is younger than the grace period"
        );
    }
    assert!(
        gc.status.success(),
        "{}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).expect("gc json");
    eprintln!("gh453: gc report: {gc_json}");
    let after = gh453_snapshot(home, &data_dir);
    eprintln!("gh453: after gc: {after:?}");
    assert_eq!(after.retired_segment_files, 0, "{after:?}");
    assert_eq!(after.segment_files, after.live_segments, "{after:?}");
    assert!(
        gc_json["reclaimed_files"].as_u64().unwrap_or(0) >= before.retired_segment_files,
        "{gc_json}"
    );

    // Search still answers over the consolidated generation.
    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "reclaimprobe",
            "--json",
            "--limit",
            "200",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("search after gc");
    assert!(search.status.success());
    let hits: serde_json::Value = serde_json::from_slice(&search.stdout).expect("search json");
    assert!(
        hits["hits"].as_array().is_some_and(|hits| hits.len() >= 3),
        "{hits}"
    );
    if publish_during_grace {
        assert!(
            hits["hits"]
                .as_array()
                .is_some_and(|hits| hits.iter().any(|hit| {
                    hit["source_path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("rollout-453-during-grace.jsonl"))
                })),
            "the intervening publication must remain searchable after GC: {hits}"
        );
    }
}

#[derive(Debug)]
struct Gh453Snapshot {
    segment_files: u64,
    live_segments: u64,
    retired_segment_files: u64,
    retired_segment_bytes: u64,
    lexical_index_bytes: u64,
    lexical_rebuild_basis_bytes: u64,
    recursive_index_bytes: u64,
    db_bundle_bytes: u64,
    db_growth_allowance_bytes: u64,
    migration_copy_bytes: u64,
    required_bytes: u64,
    notes: Vec<String>,
}

/// A fragmenting full build (one segment per conversation, final merge
/// skipped -- the gh441 fixture), then `rounds` incremental `cass index`
/// runs with one new session each and no pause between them. The first
/// incremental's maintenance pass folds the fragmented run; the next run's
/// publication drops the folded inputs from `MANIFEST.prev` and stamps
/// their retirement receipts; every run after that finds them inside the
/// engine's grace period.
fn gh453_run_rounds(
    home: &std::path::Path,
    data_dir: &std::path::Path,
    codex_root: &std::path::Path,
    rounds: usize,
) -> Gh453Snapshot {
    for n in 0..8 {
        make_codex_session(
            codex_root,
            "2026/09/05",
            &format!("rollout-453-seed-{n}.jsonl"),
            &format!("reclaimprobe seed {n}"),
        );
    }
    let fragment = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_TEST_SKIP_POST_RUN_LEXICAL_MAINTENANCE", "1")
        .env("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_BATCH_FETCH_CONVERSATIONS",
            "1",
        )
        .env("CASS_TANTIVY_REBUILD_COMMIT_EVERY_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_CONVERSATIONS",
            "1",
        )
        .output()
        .expect("fragmenting full index");
    assert!(
        fragment.status.success(),
        "fragmenting build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fragment.stdout),
        String::from_utf8_lossy(&fragment.stderr)
    );
    let fragmented = gh453_snapshot(home, data_dir);
    assert!(
        fragmented.live_segments >= 8,
        "the planted build must be fragmented: {fragmented:?}"
    );

    for round in 0..rounds {
        make_codex_session(
            codex_root,
            "2026/09/06",
            &format!("rollout-453-round-{round}.jsonl"),
            &format!("reclaimprobe round {round}"),
        );
        let run = base_cmd(home)
            .current_dir(home)
            .args(["index", "--json", "--no-progress-events", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("incremental index");
        assert!(
            run.status.success(),
            "round {round} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let snapshot = gh453_snapshot(home, data_dir);
        eprintln!("gh453: after incremental round {round}: {snapshot:?}");
    }
    gh453_snapshot(home, data_dir)
}

fn gh453_snapshot(home: &std::path::Path, data_dir: &std::path::Path) -> Gh453Snapshot {
    let index_dir = coding_agent_search::search::tantivy::expected_index_dir(data_dir);
    let segment_files = coding_agent_search::search::quill_bridge::segment_file_count(&index_dir)
        .expect("published Quill index") as u64;
    let live_segments = coding_agent_search::search::quill_bridge::live_segment_count(&index_dir)
        .expect("published Quill index") as u64;
    let recursive_index_bytes = walkdir::WalkDir::new(data_dir.join("index"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum();

    let out = base_cmd(home)
        .current_dir(home)
        .args(["doctor", "--check", "--json", "--data-dir"])
        .arg(data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass doctor --check --json");
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "doctor json: {err}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let readiness = &payload["storage_pressure"]["full_rebuild_readiness"];
    let field = |name: &str| -> u64 {
        readiness[name].as_u64().unwrap_or_else(|| {
            panic!("full_rebuild_readiness.{name} must be an integer: {readiness}")
        })
    };
    Gh453Snapshot {
        segment_files,
        live_segments,
        retired_segment_files: field("retired_segment_files"),
        retired_segment_bytes: field("retired_segment_bytes"),
        lexical_index_bytes: field("lexical_index_bytes"),
        lexical_rebuild_basis_bytes: field("lexical_rebuild_basis_bytes"),
        recursive_index_bytes,
        db_bundle_bytes: field("db_bundle_bytes"),
        db_growth_allowance_bytes: field("db_growth_allowance_bytes"),
        migration_copy_bytes: field("migration_copy_bytes"),
        required_bytes: field("required_bytes"),
        notes: readiness["notes"]
            .as_array()
            .map(|notes| {
                notes
                    .iter()
                    .filter_map(|note| note.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Rows of `sql` as stock SQLite's CLI reads them, strictly read-only.
fn stock_sqlite_json(db: &std::path::Path, sql: &str) -> Vec<serde_json::Value> {
    let output = std::process::Command::new("sqlite3")
        .args(["-readonly", "-json"])
        .arg(db)
        .arg(sql)
        .output()
        .expect("run the stock sqlite3 CLI");
    assert!(
        output.status.success(),
        "sqlite3 {sql:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("sqlite3 output is UTF-8");
    if stdout.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str(&stdout).expect("sqlite3 -json output parses")
}

/// Texts in `expected` with no stored copy, and stored texts nobody wrote.
fn payload_mismatches(expected: &[String], stored: &[String]) -> (usize, usize) {
    let mut remaining = std::collections::HashMap::<&str, usize>::new();
    for text in expected {
        *remaining.entry(text.as_str()).or_default() += 1;
    }
    let mut unexpected = 0;
    for text in stored {
        match remaining.get_mut(text.as_str()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => unexpected += 1,
        }
    }
    (remaining.values().sum(), unexpected)
}

/// gi7k7 (#516): FrankenSQLite's 0.4.10 data-integrity advisory (bd-obwsy)
/// covers inserts inside an explicit transaction that could corrupt a table
/// b-tree, which stock SQLite reports as "Rowid N out of order". Every
/// `cass index` batch writes variable-width rows inside explicit
/// transactions. This drives the real `cass index --full` over 2,000 messages
/// 50 to 3,200 characters wide, then has stock SQLite verify the archive:
/// integrity_check, exact counts, and every message payload.
#[test]
fn index_full_variable_width_corpus_passes_stock_sqlite_verification() {
    let sqlite3_available = std::process::Command::new("sqlite3")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !sqlite3_available {
        eprintln!(
            "skipping index_full_variable_width_corpus_passes_stock_sqlite_verification: \
             the stock verification requires the sqlite3 CLI"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let sessions = home.join(".codex/sessions/2026/10/17");
    fs::create_dir_all(&sessions).unwrap();
    let data_dir = home.join("cass_data");

    // Deterministic widths and text without a rand dependency (PCG constants).
    let mut state: u64 = 0x0b5e_0b5e;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let mut expected = Vec::new();
    for session in 0..20_u64 {
        let id = format!("00000000-0000-4000-8000-{session:012}");
        let mut lines = vec![
            serde_json::json!({
                "timestamp": "2026-10-17T10:00:00.000Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "timestamp": "2026-10-17T10:00:00.000Z",
                    "cwd": format!("/tmp/obwsy/{session}"),
                    "originator": "codex_cli_rs",
                    "cli_version": "0.1.0"
                }
            })
            .to_string(),
        ];
        for message in 0..100_u64 {
            let width = 50 + usize::try_from(next() % 3_151).unwrap();
            let mut text = format!("obwsy s{session} m{message} ");
            while text.len() < width {
                text.push(char::from(b'a' + u8::try_from(next() % 26).unwrap()));
            }
            let (role, kind) = if message % 2 == 0 {
                ("user", "input_text")
            } else {
                ("assistant", "output_text")
            };
            lines.push(
                serde_json::json!({
                    "timestamp": format!(
                        "2026-10-17T10:{:02}:{:02}.000Z",
                        (message + 1) / 60,
                        (message + 1) % 60
                    ),
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": role,
                        "content": [{"type": kind, "text": text}]
                    }
                })
                .to_string(),
            );
            expected.push(text);
        }
        fs::write(
            sessions.join(format!("rollout-2026-10-17T10-00-00-{id}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }

    base_cmd(home)
        .current_dir(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    let db = data_dir.join("agent_search.db");
    assert_eq!(
        stock_sqlite_json(&db, "PRAGMA integrity_check"),
        vec![serde_json::json!({"integrity_check": "ok"})],
        "stock SQLite must find the archive intact"
    );
    assert_eq!(
        stock_sqlite_json(
            &db,
            "SELECT (SELECT count(*) FROM conversations) AS conversations, \
             (SELECT count(*) FROM messages) AS messages",
        ),
        vec![serde_json::json!({"conversations": 20, "messages": 2000})]
    );
    let stored: Vec<String> = stock_sqlite_json(&db, "SELECT content FROM messages")
        .into_iter()
        .map(|row| row["content"].as_str().expect("content is text").to_owned())
        .collect();
    assert_eq!(
        payload_mismatches(&expected, &stored),
        (0, 0),
        "every written message must be stored exactly once, byte for byte"
    );

    // The comparison is not vacuous: one altered text is one missing and one
    // unexpected payload.
    let mut altered = expected.clone();
    altered[1_000].push('!');
    assert_eq!(payload_mismatches(&altered, &stored), (1, 1));
}

/// Bead 962e8 (GH #458): stale-on-read catch-up, the scheduled incremental
/// job and the daemon timer run `cass index --background` without
/// `--semantic`, so every ingest left the semantic index behind the archive
/// and semantic search was refused until someone reran `cass index --semantic`.
/// A background run now extends an existing semantic index by the delta.
/// Planted negative: a foreground `cass index` (unchanged behavior) leaves the
/// new message semantically unsearchable. No-bulk guard: an archive without a
/// semantic index gets none from a background run. The same holds for a tier
/// published only by `cass models backfill`, which records its own vector
/// space's watermark and no other.
#[test]
fn background_index_keeps_an_existing_semantic_index_current() {
    use serde_json::{Value, json};
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let project = home.join(".claude/projects/-bg-semantic");
    fs::create_dir_all(&project).unwrap();
    let session = project.join("bg-semantic.jsonl");
    let append = |ordinal: usize, text: &str| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&session)
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type": "user", "sessionId": "bg-semantic",
                "uuid": format!("bg-semantic-{ordinal}"),
                "timestamp": format!("2025-11-12T18:3{ordinal}:18.697Z"),
                "cwd": home.to_string_lossy(),
                "message": {"role": "user", "content": text}
            })
        )
        .unwrap();
        age_closed_session(&session);
    };
    let cass = |data_dir: &std::path::Path, args: &[&str]| {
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
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CASS_SEMANTIC_EMBEDDER", "hash")
            .env("RUST_MIN_STACK", "134217728")
            .args(args)
            .arg("--data-dir")
            .arg(data_dir)
            .timeout(std::time::Duration::from_secs(180));
        cmd.output().unwrap()
    };
    let index = |data_dir: &std::path::Path, args: &[&str]| {
        let output = cass(data_dir, args);
        assert!(
            output.status.success(),
            "{args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let semantic_top = |data_dir: &std::path::Path, query: &str| {
        let output = cass(
            data_dir,
            &[
                "search",
                query,
                "--mode",
                "semantic",
                "--no-maintenance",
                "--json",
                "--limit",
                "1",
            ],
        );
        if !output.status.success() {
            return Err(output.status.code());
        }
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        Ok(payload["hits"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    };

    let data_dir = home.join("data");
    append(1, "zzbgalpha first durable note about the parser");
    index(
        &data_dir,
        &[
            "index",
            "--full",
            "--semantic",
            "--embedder",
            "hash",
            "--json",
        ],
    );
    let first = semantic_top(&data_dir, "zzbgalpha").expect("semantic search after --semantic");
    assert!(first.contains("zzbgalpha"), "top hit: {first}");

    append(2, "zzbgomega appended after the semantic index was built");
    // Foreground incremental run: unchanged, so the semantic index now lags
    // the archive. Its certified vectors stay served (c72b890f), without the
    // appended message.
    index(&data_dir, &["index", "--embedder", "hash", "--json"]);
    let lagging = semantic_top(&data_dir, "zzbgomega").expect("certified vectors stay served");
    assert!(
        !lagging.contains("zzbgomega"),
        "a foreground run must not extend the semantic index: {lagging}"
    );

    // Background run (what auto-refresh, the scheduler and the daemon spawn):
    // the lexical scan finds nothing new, but the semantic delta catches up.
    index(
        &data_dir,
        &["index", "--background", "--embedder", "hash", "--json"],
    );
    let caught_up =
        semantic_top(&data_dir, "zzbgomega").expect("semantic search after background run");
    assert!(caught_up.contains("zzbgomega"), "top hit: {caught_up}");
    let still = semantic_top(&data_dir, "zzbgalpha").expect("older vectors stay served");
    assert!(still.contains("zzbgalpha"), "top hit: {still}");

    // No bulk pass: a background run never creates a semantic index.
    let lexical_only = home.join("lexical-only");
    index(&lexical_only, &["index", "--full", "--json"]);
    index(
        &lexical_only,
        &["index", "--background", "--embedder", "hash", "--json"],
    );
    let vectors = lexical_only.join("vector_index");
    let fsvi_files = fs::read_dir(&vectors)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "fsvi"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        fsvi_files, 0,
        "background run must not bulk-embed an archive"
    );

    // A tier published only by `cass models backfill` (the nightly scheduler's
    // path) had no embed watermark, so background runs could not extend it and
    // every ingest turned semantic search off until the next backfill. The
    // backfill now records its own vector space's watermark.
    let backfilled = home.join("backfilled");
    index(&backfilled, &["index", "--full", "--json"]);
    index(
        &backfilled,
        &[
            "models",
            "backfill",
            "--tier",
            "fast",
            "--embedder",
            "hash",
            "--json",
        ],
    );
    {
        use coding_agent_search::storage::sqlite::FrankenStorage;
        let storage = FrankenStorage::open_readonly(&backfilled.join("agent_search.db")).unwrap();
        let max_id = storage.max_message_id().unwrap();
        assert!(max_id.is_some());
        assert_eq!(
            storage.get_last_embedded_message_id("fnv1a-384").unwrap(),
            max_id,
            "a published backfill certifies its own vector space"
        );
        assert_eq!(
            storage.get_last_embedded_message_id("minilm-384").unwrap(),
            None,
            "and no other"
        );
        storage.close().unwrap();
    }
    let served = semantic_top(&backfilled, "zzbgomega").expect("semantic search after backfill");
    assert!(served.contains("zzbgomega"), "top hit: {served}");

    append(3, "zzbgdelta appended after the backfill published");
    index(&backfilled, &["index", "--embedder", "hash", "--json"]);
    let lagging = semantic_top(&backfilled, "zzbgdelta").expect("certified vectors stay served");
    assert!(
        !lagging.contains("zzbgdelta"),
        "a foreground run must not extend the backfilled tier: {lagging}"
    );
    index(
        &backfilled,
        &["index", "--background", "--embedder", "hash", "--json"],
    );
    let caught_up = semantic_top(&backfilled, "zzbgdelta")
        .expect("backfilled tier served after background run");
    assert!(caught_up.contains("zzbgdelta"), "top hit: {caught_up}");
    let still = semantic_top(&backfilled, "zzbgalpha").expect("backfilled vectors stay served");
    assert!(still.contains("zzbgalpha"), "top hit: {still}");
}

#[test]
#[cfg(unix)]
fn background_semantic_backlog_resumes_under_append_budget() {
    use coding_agent_search::search::semantic_manifest::SemanticManifest;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::{Value, json};

    const EMBEDDER_ID: &str = "fnv1a-384";
    const TOTAL: usize = 67;
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let project = home.join(".claude/projects/-semantic-backlog");
    fs::create_dir_all(&project).unwrap();
    let data_dir = home.join("data");
    let content = |ordinal: usize| {
        format!(
            "backlogrecord{ordinal} preserves the complete parser investigation and its durable implementation notes"
        )
    };
    let add_session = |ordinal: usize| {
        let session = format!("semantic-backlog-{ordinal:03}");
        let record = json!({
            "type": "user", "sessionId": session,
            "uuid": format!("backlog-message-{ordinal}"),
            "timestamp": "2025-11-12T18:30:18.697Z",
            "cwd": home.to_string_lossy(),
            "message": {"role": "user", "content": content(ordinal)}
        });
        fs::write(
            project.join(format!("{session}.jsonl")),
            format!("{record}\n"),
        )
        .unwrap();
    };
    let cass = |args: &[&str], append_budget: Option<&str>| {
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
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CASS_SEMANTIC_EMBEDDER", "hash")
            .env("RUST_MIN_STACK", "134217728")
            .args(args)
            .arg("--data-dir")
            .arg(&data_dir)
            .timeout(std::time::Duration::from_secs(180));
        if let Some(budget) = append_budget {
            cmd.env("CASS_SEMANTIC_APPEND_MAX_BYTES", budget);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let background = ["index", "--background", "--embedder", "hash", "--json"];

    add_session(0);
    cass(
        &[
            "index",
            "--full",
            "--semantic",
            "--embedder",
            "hash",
            "--json",
        ],
        None,
    );
    // First establish a certified generation. Otherwise an uncertified legacy
    // tier already takes reconciliation and would not expose the append bug.
    add_session(1);
    cass(&background, None);
    let prior = SemanticManifest::load(&data_dir).unwrap().unwrap();
    let certificate = &prior.coverage[EMBEDDER_ID];
    assert_eq!(certificate.doc_count, 2);
    assert!(prior.checkpoint.is_none());
    let artifact_path = data_dir.join(&certificate.artifact_path);
    let parent_path = data_dir.join(&certificate.parent_path);
    let artifact_bytes = fs::read(&artifact_path).unwrap();
    let parent_bytes = fs::read(&parent_path).unwrap();

    for ordinal in 2..TOTAL {
        add_session(ordinal);
    }
    // A complete atomic append cannot fit this budget. Maintenance must admit
    // the tail before inference and checkpoint a bounded reconciliation pass.
    cass(&background, Some("4096"));
    let partial = SemanticManifest::load(&data_dir).unwrap().unwrap();
    let checkpoint = partial.checkpoint.as_ref().expect("durable backlog cursor");
    assert_eq!(checkpoint.embedder_id, EMBEDDER_ID);
    assert!(checkpoint.docs_embedded > certificate.doc_count);
    assert!(checkpoint.docs_embedded < TOTAL as u64);
    assert!(!checkpoint.cursor_exhausted);
    assert_eq!(partial.fast_tier, prior.fast_tier);
    assert_eq!(partial.coverage.get(EMBEDDER_ID), Some(certificate));
    assert_eq!(fs::read(&artifact_path).unwrap(), artifact_bytes);
    assert_eq!(fs::read(&parent_path).unwrap(), parent_bytes);
    {
        let storage = FrankenStorage::open_readonly(&data_dir.join("agent_search.db")).unwrap();
        assert_eq!(storage.total_conversation_count().unwrap(), TOTAL);
        assert_eq!(storage.total_message_count().unwrap(), TOTAL);
        assert_eq!(
            storage.get_last_embedded_message_id(EMBEDDER_ID).unwrap(),
            Some(certificate.max_message_id),
            "a partial candidate must not acknowledge the unembedded tail"
        );
        storage.close().unwrap();
    }

    // This fresh process must resume the saved cursor despite the old serving
    // certificate still being valid and the append budget remaining too small.
    cass(&background, Some("4096"));
    let completed = SemanticManifest::load(&data_dir).unwrap().unwrap();
    assert!(completed.checkpoint.is_none(), "backlog did not finish");
    let complete_certificate = &completed.coverage[EMBEDDER_ID];
    let artifact = completed.fast_tier.as_ref().unwrap();
    assert!(artifact.ready);
    assert!(complete_certificate.matches_artifact(artifact));
    assert_eq!(artifact.doc_count, TOTAL as u64);
    assert_eq!(complete_certificate.parent_count, TOTAL as u64);
    {
        let storage = FrankenStorage::open_readonly(&data_dir.join("agent_search.db")).unwrap();
        let max_id = storage.max_message_id().unwrap();
        assert_eq!(Some(complete_certificate.max_message_id), max_id);
        assert_eq!(
            storage.get_last_embedded_message_id(EMBEDDER_ID).unwrap(),
            max_id
        );
        assert_eq!(storage.total_message_count().unwrap(), TOTAL);
        storage.close().unwrap();
    }
    // Real hash inference is a deterministic lifecycle control; these checks
    // cover old/new retrieval without making a native-model quality claim.
    for ordinal in [0, TOTAL - 1] {
        let query = content(ordinal);
        let output = cass(
            &[
                "search",
                &query,
                "--mode",
                "semantic",
                "--no-maintenance",
                "--json",
                "--limit",
                "1",
            ],
            None,
        );
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["hits"][0]["content"].as_str(), Some(query.as_str()));
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| output.stdout.trim_ascii() == b"0")
}

#[cfg(unix)]
struct ReadOnlyTreeGuard {
    root: std::path::PathBuf,
}

#[cfg(unix)]
impl ReadOnlyTreeGuard {
    fn lock_tree(root: &std::path::Path) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let mut dirs = Vec::new();
        for entry in walkdir::WalkDir::new(root) {
            let entry = entry.expect("walkdir entry");
            let path = entry.path().to_path_buf();
            if entry.file_type().is_dir() {
                dirs.push(path);
            } else if entry.file_type().is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o444))
                    .expect("chmod file 0444");
            }
        }
        // Lock deepest directories first so child chmods succeed.
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in dirs {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod dir 0555");
        }
        Self {
            root: root.to_path_buf(),
        }
    }

    fn unlock_tree(root: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;

        if !root.exists() {
            return;
        }
        // Unlock shallowest directories first so traversal can descend.
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyTreeGuard {
    fn drop(&mut self) {
        Self::unlock_tree(&self.root);
    }
}

/// GH #596: On a read-only data dir built by the same cass version, default
/// `cass search` (without `--no-maintenance`) must fail open to the readable
/// lexical index instead of exiting 5 with `storage-fingerprint`, and
/// `cass status --json` must distinguish a readable DB in a read-only dir from
/// corruption (never recommending `cass doctor check`).
#[cfg(unix)]
#[test]
fn gh596_readonly_dir_default_search_answers_and_status_avoids_doctor_mislead() {
    use coding_agent_search::search::tantivy::expected_index_dir;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("ro_data");
    let codex_home = home.join(".codex");
    make_codex_session(
        &codex_home,
        "2026/11/06",
        "rollout-gh596-ro.jsonl",
        "gh596_readonly_unique_probe_token",
    );

    base_cmd(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .assert()
        .success();

    // Remove the optional archive fingerprint cache sidecar so default search
    // must exercise the live fingerprint open path against the read-only dir.
    let index_path = expected_index_dir(&data_dir);
    let fp_cache = index_path.join(".archive-fingerprint-cache.json");
    if fp_cache.exists() {
        fs::write(&fp_cache, b"{\"schema_version\":0}").unwrap();
    }

    {
        let _ro_guard = ReadOnlyTreeGuard::lock_tree(&data_dir);

        // Default `cass search` (no `--no-maintenance`, default mode) and
        // `--mode lexical` must both succeed and return the indexed hit.
        for extra in [
            vec!["--json"],
            vec!["--mode", "lexical", "--json"],
            vec!["--mode", "lexical", "--no-maintenance", "--json"],
        ] {
            let output = base_cmd(home)
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_IGNORE_SOURCES_CONFIG", "1")
                .args(["search", "gh596_readonly_unique_probe_token", "--data-dir"])
                .arg(&data_dir)
                .args(&extra)
                .output()
                .expect("run cass search on read-only dir");
            assert!(
                output.status.success(),
                "search {extra:?} on read-only dir must succeed: code={:?} stdout={} stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let payload: Value = serde_json::from_slice(&output.stdout).expect("search json");
            assert!(
                payload["count"].as_u64().unwrap_or(0) >= 1,
                "expected at least 1 hit for {extra:?}: {payload}"
            );
        }

        // `cass status --json` must not misdirect to `cass doctor` for a
        // healthy readable database inside a read-only directory.
        let status_out = base_cmd(home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .args(["status", "--json", "--data-dir"])
            .arg(&data_dir)
            .output()
            .expect("run cass status on read-only dir");
        let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("status json");
        if status_json["database"]["opened"] == Value::Bool(false) {
            assert_eq!(
                status_json["database"]["read_only_directory"],
                Value::Bool(true),
                "unopened readable DB in read-only dir must set read_only_directory=true: {status_json}"
            );
            let open_error = status_json["database"]["open_error"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                open_error.contains("read-only")
                    && open_error.contains("not indicate database corruption"),
                "open_error must explain read-only dir vs corruption: {open_error}"
            );
            let action = status_json["recommended_action"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                !action.contains("cass doctor"),
                "recommended_action must not misdirect to cass doctor: {action}"
            );
            let commands = status_json["recommended_commands"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for cmd in &commands {
                let text = cmd["command"].as_str().unwrap_or_default();
                assert!(
                    !text.contains(" doctor "),
                    "recommended_commands must not suggest cass doctor on healthy read-only dir: {commands:?}"
                );
            }
        }
    }

    // Negative control: an unreadable DB file (chmod 0000) inside a writable
    // directory must NOT be classified as `read_only_directory=true` and must
    // still fail closed on default search.
    let db_path = data_dir.join("agent_search.db");
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).unwrap();
    let enforced_unreadable = fs::File::open(&db_path).is_err();
    let status_unreadable = base_cmd(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run cass status on unreadable db");
    let search_unreadable = base_cmd(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args([
            "search",
            "gh596_readonly_unique_probe_token",
            "--mode",
            "lexical",
            "--json",
            "--data-dir",
        ])
        .arg(&data_dir)
        .output()
        .expect("run cass search on unreadable db");
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();

    if enforced_unreadable {
        let status_json: Value =
            serde_json::from_slice(&status_unreadable.stdout).expect("unreadable status json");
        assert_ne!(
            status_json["database"]["read_only_directory"],
            Value::Bool(true),
            "chmod 0000 unreadable DB must not be misclassified as read_only_directory: {status_json}"
        );
        assert_eq!(
            search_unreadable.status.code(),
            Some(5),
            "chmod 0000 unreadable DB must still fail closed with exit 5"
        );
    }
}

/// GH #596: Exit-5 lexical refusals caused by a version tokenizer/schema
/// mismatch (0.11.0 -> 0.12.0) or moved checkpoint path must explain the cause
/// and name rebuilding with `cass index --full` on a writable copy at the
/// serving path.
#[test]
fn gh596_schema_mismatch_and_moved_path_refusals_give_actionable_upgrade_hints() {
    use coding_agent_search::search::tantivy::expected_index_dir;
    use serde_json::Value;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("upgrade_data");
    let codex_home = home.join(".codex");
    make_codex_session(
        &codex_home,
        "2026/11/06",
        "rollout-gh596-upgrade.jsonl",
        "gh596_upgrade_schema_mismatch_probe",
    );

    base_cmd(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .assert()
        .success();

    let index_path = expected_index_dir(&data_dir);
    let schema_file = index_path.join("schema_hash.json");
    let original_schema = fs::read_to_string(&schema_file).unwrap();

    // Simulate a 0.11.0 pre-unicode lexical index.
    fs::write(
        &schema_file,
        br#"{"schema_hash":"quill-fslx-schema-v9-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}"#,
    )
    .unwrap();

    // 1. `--no-maintenance` refusal must exit 5 with actionable version + rebuild hint.
    let no_maint = base_cmd(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args([
            "search",
            "gh596_upgrade_schema_mismatch_probe",
            "--mode",
            "lexical",
            "--no-maintenance",
            "--json",
            "--data-dir",
        ])
        .arg(&data_dir)
        .output()
        .expect("search --no-maintenance on 0.11.0 schema");
    assert_eq!(
        no_maint.status.code(),
        Some(5),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&no_maint.stdout),
        String::from_utf8_lossy(&no_maint.stderr)
    );
    let no_maint_json: Value = serde_json::from_slice(&no_maint.stderr)
        .or_else(|_| serde_json::from_slice(&no_maint.stdout))
        .expect("no-maintenance error json");
    assert_eq!(no_maint_json["error"]["kind"], "maintenance-required");
    let hint = no_maint_json["error"]["hint"]
        .as_str()
        .expect("missing hint");
    assert!(
        hint.contains("different cass version")
            && hint.contains("index --full")
            && hint.contains("writable copy"),
        "hint must explain version mismatch and rebuild on writable copy: {hint}"
    );

    // 2. On a read-only dir without `--no-maintenance`, default search exits 5
    //    with `lexical-rebuild` and actionable read-only + version hint, and
    //    `cass status --json` recommends rebuilding on a writable copy (not doctor).
    //    Root ignores directory permissions, so it cannot stage this section.
    #[cfg(unix)]
    if running_as_root() {
        eprintln!("skipping the read-only section: root can write a 0555 directory");
    } else {
        let _ro_guard = ReadOnlyTreeGuard::lock_tree(&data_dir);
        let ro_search = base_cmd(home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .args([
                "search",
                "gh596_upgrade_schema_mismatch_probe",
                "--mode",
                "lexical",
                "--json",
                "--data-dir",
            ])
            .arg(&data_dir)
            .output()
            .expect("default search on read-only 0.11.0 schema");
        assert_eq!(
            ro_search.status.code(),
            Some(5),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&ro_search.stdout),
            String::from_utf8_lossy(&ro_search.stderr)
        );
        let ro_json: Value = serde_json::from_slice(&ro_search.stderr)
            .or_else(|_| serde_json::from_slice(&ro_search.stdout))
            .expect("ro search error json");
        assert_eq!(ro_json["error"]["kind"], "lexical-rebuild");
        assert_eq!(ro_json["error"]["retryable"], Value::Bool(false));
        let ro_hint = ro_json["error"]["hint"].as_str().expect("missing ro hint");
        assert!(
            ro_hint.contains("different cass version")
                && ro_hint.contains("read-only")
                && ro_hint.contains("index --full"),
            "ro hint must mention version mismatch, read-only dir, and index --full: {ro_hint}"
        );

        let ro_status = base_cmd(home)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .args(["status", "--json", "--data-dir"])
            .arg(&data_dir)
            .output()
            .expect("status on read-only mismatched dir");
        let ro_status_json: Value =
            serde_json::from_slice(&ro_status.stdout).expect("ro status json");
        if ro_status_json["database"]["opened"] == Value::Bool(false) {
            let action = ro_status_json["recommended_action"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                action.contains("index --full") && !action.contains("cass doctor"),
                "read-only mismatched status must recommend index --full on writable copy, not doctor: {action}"
            );
        }
    }

    // 3. Restore schema hash, then simulate a copy served from a different path
    //    by rewriting `db_path` inside the lexical checkpoint.
    fs::write(&schema_file, original_schema).unwrap();
    let checkpoint_path = index_path.join(".lexical-rebuild-state.json");
    assert!(
        checkpoint_path.exists(),
        "expected lexical rebuild checkpoint at {}",
        checkpoint_path.display()
    );
    let mut checkpoint: Value =
        serde_json::from_str(&fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
    if let Some(db) = checkpoint.get_mut("db").and_then(Value::as_object_mut) {
        db.insert(
            "db_path".to_string(),
            Value::String("/other/staging/path/agent_search.db".to_string()),
        );
    }
    fs::write(&checkpoint_path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();

    let moved = base_cmd(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args([
            "search",
            "gh596_upgrade_schema_mismatch_probe",
            "--mode",
            "lexical",
            "--no-maintenance",
            "--json",
            "--data-dir",
        ])
        .arg(&data_dir)
        .output()
        .expect("search --no-maintenance on moved checkpoint");
    assert_eq!(moved.status.code(), Some(5));
    let moved_json: Value = serde_json::from_slice(&moved.stderr)
        .or_else(|_| serde_json::from_slice(&moved.stdout))
        .expect("moved checkpoint error json");
    let moved_hint = moved_json["error"]["hint"]
        .as_str()
        .expect("missing moved hint");
    assert!(
        moved_hint.contains("absolute path")
            && moved_hint.contains("serving path")
            && moved_hint.contains("index --full"),
        "moved checkpoint hint must explain absolute path pinning and serving path rebuild: {moved_hint}"
    );
}
