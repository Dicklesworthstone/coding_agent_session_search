//! MiniMax Code v2 sessions through the real `cass` binary (GH #591). The
//! reader lives in franken_agent_detection (`mcode`); this proves CASS finds
//! the default and the relocated data folder, follows a session as it grows,
//! and keeps the raw model calls, snapshots and tool output stored beside each
//! transcript out of the archive. MiniMax transcripts are Pi-agent records, so
//! it also proves that Pi and OMP sessions stay theirs, that folders without a
//! MiniMax manifest are not claimed, and that a broad configured root does not
//! let another reader index MiniMax transcripts. With the runtime catalog
//! present, hidden sessions stay out until the catalog shows them.

use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::ConnectionExt;
use coding_agent_search::franken_sync::params;
use coding_agent_search::sources::config::{SourceDefinition, SourcesConfig};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "mvs_0123456789abcdef0123456789abcdef";

fn session_dir(data: &Path, clock: &str) -> PathBuf {
    let dir = data
        .join("v2/sessions/2026/12/04")
        .join(format!("{clock}-session_bXZzXzAxMjM0NTY3ODk"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(source: &str, layout: &str, session: &str) -> String {
    json!({"schemaVersion": 1, "source": source, "layout": layout, "sessionId": session,
           "createdAtMs": 1_767_225_600_000_i64})
    .to_string()
}

fn record(id: &str, message: Value) -> Value {
    json!({"turn_id": "turn1", "message_id": id, "message": message,
           "turn_config": {"system_prompt": "mcprobesystem prompt"}})
}

fn user(id: &str, text: &str) -> Value {
    record(
        id,
        json!({"role": "user", "content": text, "timestamp": 1_767_225_600_000_i64}),
    )
}

fn reply(id: &str, text: &str) -> Value {
    record(
        id,
        json!({"role": "assistant", "model": "MiniMax-M2.7", "provider": "minimax",
               "stopReason": "stop", "content": [{"type": "text", "text": text}],
               "timestamp": 1_767_225_601_000_i64}),
    )
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

/// A session folder as MiniMax Code writes it, with the files beside the
/// transcript that are not conversation.
fn write_session(data: &Path, records: &[Value]) -> PathBuf {
    write_session_at(data, "08-52-31-674", SESSION, records)
}

fn write_session_at(data: &Path, clock: &str, session: &str, records: &[Value]) -> PathBuf {
    let dir = session_dir(data, clock);
    let local = manifest("local-runtime", "v2-final-dated-session", session);
    fs::write(dir.join("manifest.json"), local).unwrap();
    let call = json!({"request": "mcprobellmcall raw request"}).to_string();
    fs::write(dir.join("llm-call.json"), call).unwrap();
    fs::create_dir_all(dir.join("snapshots")).unwrap();
    let snapshot = json!({"env": "mcprobesnapshot"}).to_string();
    fs::write(dir.join("snapshots/context.json"), snapshot).unwrap();
    fs::create_dir_all(dir.join("reports/tool-outputs")).unwrap();
    fs::write(dir.join("reports/tool-outputs/1.txt"), "mcprobetooloutput").unwrap();
    let messages = dir.join("messages.jsonl");
    fs::write(&messages, lines(records)).unwrap();
    messages
}

/// A Pi-format session, as Pi and OMP both write them.
fn write_pi_family_session(store: &Path, id: &str, text: &str) {
    let dir = store.join("--work-project--");
    fs::create_dir_all(&dir).unwrap();
    let rows = [
        json!({"type": "session", "version": 3, "id": id,
               "timestamp": "2026-12-04T08:52:31.674Z", "cwd": "/work/project"}),
        json!({"type": "message", "id": "m1", "parentId": null,
               "timestamp": "2026-12-04T08:52:32.000Z",
               "message": {"role": "user", "content": [{"type": "text", "text": text}],
                           "timestamp": 1_764_838_352_000_i64}}),
        json!({"type": "message", "id": "m2", "parentId": "m1",
               "timestamp": "2026-12-04T08:52:33.000Z",
               "message": {"role": "assistant", "content": [{"type": "text", "text": "noted"}],
                           "timestamp": 1_764_838_353_000_i64}}),
    ];
    let file = dir.join(format!("2026-12-04T08-52-31-674Z_{id}.jsonl"));
    fs::write(file, lines(&rows)).unwrap();
}

/// The schema MiniMax Code 0.8.3 reported on #591, reduced to what the reader
/// queries; the catalog must hold all four tables to be accepted.
const CATALOG: &str = "PRAGMA journal_mode=DELETE;
    CREATE TABLE local_runtime_sessions (
      session_id TEXT PRIMARY KEY, history_relative_dir TEXT, agent_name TEXT,
      parent_session_id TEXT, title TEXT, workspace_dir TEXT, project_workspace_dir TEXT,
      session_kind TEXT, archived INTEGER, visibility TEXT, created_at_ms INTEGER,
      updated_at_ms INTEGER, record_json TEXT, columnar_version INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE local_runtime_message_rows (data_json TEXT);
    CREATE TABLE local_runtime_v2_schema_migrations (version INTEGER);
    CREATE TABLE local_runtime_token_usage (session_id TEXT, turn_id TEXT, model TEXT,
      input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
      cache_write_tokens INTEGER, reasoning_tokens INTEGER, cost_usd REAL, raw TEXT);";

fn catalog(data: &Path) -> Connection {
    let path = data.join("v2/sqlite/runtime-state.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_string_lossy().as_ref()).unwrap();
    db.execute_batch(CATALOG).unwrap();
    db.execute_compat(
        "INSERT INTO local_runtime_message_rows VALUES (?1)",
        params!["mcprobeuirow display copy"],
    )
    .unwrap();
    db
}

/// A catalog row as MiniMax Code 0.8.3 writes it. The reader trusts only
/// rows at columnar version 3; older rows can report visible before their
/// visibility has migrated.
fn catalog_session(db: &Connection, session: &str, visibility: &str) {
    db.execute_compat(
        "INSERT INTO local_runtime_sessions (session_id, session_kind, archived, visibility,
           created_at_ms, updated_at_ms, record_json, columnar_version)
         VALUES (?1, 'conversation', 0, ?2, 1767225600000, 1767225602000, '{}', 3)",
        params![session, visibility],
    )
    .unwrap();
}

/// The original path of every source the raw mirror captured.
fn mirrored_originals(data_dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, in_manifests: bool, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let manifests = in_manifests || entry.file_name() == "manifests";
            if path.is_dir() {
                walk(&path, manifests, out);
            } else if manifests
                && let Ok(text) = fs::read_to_string(&path)
                && let Ok(manifest) = serde_json::from_str::<Value>(&text)
                && let Some(original) = manifest["original_path"].as_str()
            {
                out.push(original.to_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(data_dir, false, &mut out);
    out
}

struct Run<'a> {
    home: &'a Path,
    env: Vec<(&'static str, PathBuf)>,
    sources_config: bool,
}

impl<'a> Run<'a> {
    fn new(home: &'a Path) -> Self {
        Self {
            home,
            env: Vec::new(),
            sources_config: false,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command.env_clear();
        // Keep only OS runtime essentials, never the operator's history roots.
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let home = self.home;
        command
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("APPDATA", home.join("AppData/Roaming"))
            .env("LOCALAPPDATA", home.join("AppData/Local"))
            .env("CASS_DATA_DIR", home.join("cass-data"))
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728")
            .env("NO_COLOR", "1")
            .current_dir(home)
            .args(["--color", "never"])
            .args(args);
        if !self.sources_config {
            command.env("CASS_IGNORE_SOURCES_CONFIG", "1");
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command
    }

    fn try_cass(&self, args: &[&str]) -> Result<Value, String> {
        let output = assert_cmd::Command::from_std(self.command(args))
            .timeout(Duration::from_secs(180))
            .output()
            .map_err(|error| format!("{args:?}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "{args:?}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        serde_json::from_slice(&output.stdout).map_err(|error| format!("{args:?}: {error}"))
    }

    fn cass(&self, args: &[&str]) -> Value {
        self.try_cass(args)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn index_full(&self) -> Value {
        self.cass(&["index", "--full", "--json"])
    }

    /// Agent and archived source of each message that contains `phrase`.
    fn try_messages(&self, phrase: &str) -> Result<Vec<(String, String)>, String> {
        let result = self.try_cass(&[
            "search",
            phrase,
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
        ])?;
        let hits = result["hits"]
            .as_array()
            .ok_or_else(|| format!("no hits: {result}"))?;
        Ok(hits
            .iter()
            .filter(|hit| hit["content"].as_str().unwrap().contains(phrase))
            .map(|hit| {
                let text = |key: &str| hit[key].as_str().unwrap().to_owned();
                (text("agent"), text("source_path"))
            })
            .collect())
    }

    fn messages(&self, phrase: &str) -> Vec<(String, String)> {
        self.try_messages(phrase)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn agents(&self, phrase: &str) -> Vec<String> {
        self.messages(phrase)
            .into_iter()
            .map(|(agent, _)| agent)
            .collect()
    }

    fn conversations(&self) -> i64 {
        self.cass(&["stats", "--json"])["conversations"]
            .as_i64()
            .unwrap()
    }
}

fn indexed_by(summary: &Value, name: &str) -> i64 {
    summary["indexing_stats"]["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["name"] == name)
        .unwrap_or_else(|| panic!("no {name} connector: {summary}"))["conversations"]
        .as_i64()
        .unwrap()
}

#[test]
fn a_session_is_indexed_followed_and_kept_apart_from_its_private_files() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let mut records = vec![
        user("q", "mcprobeprompt where is the reader"),
        record(
            "hidden",
            json!({"role": "custom", "content": "mcprobereminder", "display": true}),
        ),
        reply("a", "mcprobereply it is in the library"),
    ];
    let transcript = write_session(&home.join(".minimax"), &records);
    let run = Run::new(home);

    let summary = run.index_full();
    assert_eq!(indexed_by(&summary, "mcode"), 1, "{summary}");
    for phrase in ["mcprobeprompt", "mcprobereply"] {
        let hits = run.messages(phrase);
        assert_eq!(hits.len(), 1, "{phrase}: {hits:?}");
        assert_eq!(hits[0].0, "mcode", "{phrase}");
        assert!(hits[0].1.ends_with("messages.jsonl"), "{hits:?}");
    }
    for private in [
        "mcprobellmcall",
        "mcprobesnapshot",
        "mcprobetooloutput",
        "mcprobereminder",
        "mcprobesystem",
    ] {
        assert!(run.messages(private).is_empty(), "{private}");
    }
    // The raw mirror keeps the transcript, and nothing stored beside it.
    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        captured.iter().any(|path| path.ends_with("messages.jsonl")),
        "{captured:?}"
    );
    for private in ["llm-call", "snapshots", "tool-outputs", "runtime-state"] {
        assert!(
            captured.iter().all(|path| !path.contains(private)),
            "{private}: {captured:?}"
        );
    }

    // A later turn joins the same conversation.
    records.push(user("q2", "mcprobenext add a test"));
    fs::write(&transcript, lines(&records)).unwrap();
    run.cass(&["index", "--json"]);
    assert_eq!(run.agents("mcprobenext"), ["mcode"]);
    assert_eq!(run.messages("mcprobeprompt").len(), 1);
    assert_eq!(run.conversations(), 1);
}

#[test]
fn a_relocated_data_folder_is_read_from_either_setting() {
    for key in ["MINIMAX_DATA_DIR", "MAVIS_DATA_DIR"] {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let data = home.join("relocated");
        write_session(&data, &[user("q", "mcprobemoved prompt")]);

        // Not found without the setting: the default folder is empty.
        let run = Run::new(home);
        run.index_full();
        assert!(run.messages("mcprobemoved").is_empty(), "{key}");

        let mut run = Run::new(home);
        run.env.push((key, data.clone()));
        let summary = run.index_full();
        assert_eq!(indexed_by(&summary, "mcode"), 1, "{key}: {summary}");
        assert_eq!(run.agents("mcprobemoved"), ["mcode"], "{key}");
    }
}

#[test]
fn pi_omp_and_lookalike_folders_are_not_claimed() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let data = home.join(".minimax");
    write_session(&data, &[user("q", "mcprobereal prompt")]);
    write_pi_family_session(
        &home.join(".pi/agent/sessions"),
        "0f5c6a1e-7d42-4b7e-9d1f-6c2b8e4a9f10",
        "mcprobepi prompt",
    );
    write_pi_family_session(
        &home.join(".omp/agent/sessions"),
        "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d",
        "mcprobeomp prompt",
    );
    // Session folders whose manifest lacks one of the markers MiniMax Code
    // writes: its layout, its local-runtime source, or an `mvs_` session id.
    for (clock, source, layout, session, text) in [
        (
            "09-00-00-001",
            "local-runtime",
            "v1-session",
            SESSION,
            "mcprobelayout",
        ),
        (
            "09-00-00-002",
            "cloud",
            "v2-final-dated-session",
            SESSION,
            "mcprobesource",
        ),
        (
            "09-00-00-003",
            "local-runtime",
            "v2-final-dated-session",
            "pi_0123",
            "mcprobeid",
        ),
    ] {
        let dir = session_dir(&data, clock);
        fs::write(dir.join("manifest.json"), manifest(source, layout, session)).unwrap();
        fs::write(dir.join("messages.jsonl"), lines(&[user("q", text)])).unwrap();
    }

    let run = Run::new(home);
    let summary = run.index_full();
    assert_eq!(indexed_by(&summary, "mcode"), 1, "{summary}");
    assert_eq!(run.agents("mcprobereal"), ["mcode"]);
    assert_eq!(run.agents("mcprobepi"), ["pi_agent"]);
    assert_eq!(run.agents("mcprobeomp"), ["omp"]);
    for lookalike in ["mcprobelayout", "mcprobesource", "mcprobeid"] {
        assert!(run.agents(lookalike).is_empty(), "{lookalike}");
    }
}

#[test]
fn a_broad_configured_root_leaves_minimax_transcripts_to_their_reader() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    write_session(
        &home.join(".minimax"),
        &[
            user("q", "mcprobewide prompt"),
            reply("a", "mcprobeanswer done"),
        ],
    );
    write_pi_family_session(
        &home.join(".pi/agent/sessions"),
        "0f5c6a1e-7d42-4b7e-9d1f-6c2b8e4a9f10",
        "mcprobehomepi prompt",
    );
    // Every connector stays enabled, so any reader that takes a MiniMax
    // transcript for its own would show up as a second agent here.
    let mut source = SourceDefinition::local("broad-home");
    source.paths = vec![home.to_string_lossy().into_owned()];
    let config = SourcesConfig {
        sources: vec![source],
        disabled_agents: Vec::new(),
    };
    let path = home.join(".config/cass/sources.toml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();

    let mut run = Run::new(home);
    run.sources_config = true;
    let summary = run.index_full();
    assert_eq!(summary["success"], true, "{summary}");
    for phrase in ["mcprobewide", "mcprobeanswer"] {
        assert_eq!(run.agents(phrase), ["mcode"], "{phrase}");
    }
    assert_eq!(run.agents("mcprobehomepi"), ["pi_agent"]);
}

#[test]
fn the_runtime_catalog_hides_sessions_until_it_shows_them() {
    const SHOWN: &str = "mvs_00000000000000000000000000000a01";
    const HIDDEN: &str = "mvs_00000000000000000000000000000b02";
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let data = home.join(".minimax");
    write_session_at(
        &data,
        "08-00-00-000",
        SHOWN,
        &[user("q", "mcprobeshown prompt")],
    );
    write_session_at(
        &data,
        "09-00-00-000",
        HIDDEN,
        &[user("q", "mcprobehidden prompt")],
    );
    let db = catalog(&data);
    catalog_session(&db, SHOWN, "visible");
    catalog_session(&db, HIDDEN, "hidden");
    db.close().unwrap();

    let run = Run::new(home);
    let summary = run.index_full();
    assert_eq!(indexed_by(&summary, "mcode"), 1, "{summary}");
    assert_eq!(run.agents("mcprobeshown"), ["mcode"]);
    assert!(run.agents("mcprobehidden").is_empty());
    // UI display copies in the catalog are not messages.
    assert!(run.agents("mcprobeuirow").is_empty());
    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        captured.iter().all(|path| !path.contains("runtime-state")),
        "{captured:?}"
    );

    // Showing the session changes only the catalog; the next run reads it.
    std::thread::sleep(Duration::from_millis(1100));
    let db = Connection::open(
        data.join("v2/sqlite/runtime-state.sqlite")
            .to_string_lossy()
            .as_ref(),
    )
    .unwrap();
    db.execute_compat(
        "UPDATE local_runtime_sessions SET visibility = 'visible', updated_at_ms = ?1
         WHERE session_id = ?2",
        params![1_767_225_700_000_i64, HIDDEN],
    )
    .unwrap();
    db.close().unwrap();
    run.cass(&["index", "--json"]);
    assert_eq!(run.agents("mcprobehidden"), ["mcode"]);
    assert_eq!(run.agents("mcprobeshown"), ["mcode"]);
    assert_eq!(run.conversations(), 2);
}

/// MiniMax Code keeps its catalog open in WAL mode while it runs, so showing
/// a session can be a commit that reaches only the catalog's WAL.
#[test]
fn a_session_shown_while_watching_is_indexed_from_the_catalog_wal() {
    struct Watch(Child);
    impl Drop for Watch {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    const SHOWN: &str = "mvs_00000000000000000000000000000c03";
    const LATER: &str = "mvs_00000000000000000000000000000d04";
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let data = home.join(".minimax");
    write_session_at(
        &data,
        "08-00-00-000",
        SHOWN,
        &[user("q", "mcprobewatchshown prompt")],
    );
    write_session_at(
        &data,
        "09-00-00-000",
        LATER,
        &[user("q", "mcprobewatchlater prompt")],
    );
    let db = catalog(&data);
    catalog_session(&db, SHOWN, "visible");
    catalog_session(&db, LATER, "hidden");
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    // One committed WAL transaction lets another process open the catalog
    // read-only while this writer stays open (see the ZCode watch test).
    db.execute("UPDATE local_runtime_sessions SET title = title")
        .unwrap();

    let run = Run::new(home);
    let stdout = home.join("watch.stdout");
    let stderr = home.join("watch.stderr");
    let logs = || {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            fs::read_to_string(&stdout).unwrap_or_default(),
            fs::read_to_string(&stderr).unwrap_or_default()
        )
    };
    let mut watch = Watch(
        run.command(&[
            "--verbose",
            "index",
            "--watch",
            "--watch-interval",
            "1",
            "--json",
        ])
        .env("RUST_LOG", "info")
        // The sessions were written just now, and watch mode defers a session
        // file modified within the last 120 s as one being written. This test
        // is about the catalog, so it turns that wait off.
        .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
        .stdout(Stdio::from(fs::File::create(&stdout).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
        .spawn()
        .unwrap(),
    );
    let startup = Instant::now() + Duration::from_secs(90);
    while !logs().contains("watch mode: minimum interval between scan cycles") {
        assert!(
            watch.0.try_wait().unwrap().is_none(),
            "watcher exited: {}",
            logs()
        );
        assert!(Instant::now() < startup, "watch startup: {}", logs());
        std::thread::sleep(Duration::from_millis(100));
    }
    // The startup scan has written the archive by now, but search can lag it,
    // as in the other watch tests, so wait for the shown session there.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(
            watch.0.try_wait().unwrap().is_none(),
            "watcher exited: {}",
            logs()
        );
        let found = run.try_messages("mcprobewatchshown");
        if found
            .as_ref()
            .is_ok_and(|hits| hits.iter().any(|(agent, _)| agent == "mcode"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the visible session was not indexed at startup: {found:?}\n{}",
            logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(run.agents("mcprobewatchshown"), ["mcode"]);
    assert_eq!(run.conversations(), 1, "the hidden session must stay out");
    assert!(run.agents("mcprobewatchlater").is_empty());

    let path = data.join("v2/sqlite/runtime-state.sqlite");
    let main_before = fs::read(&path).unwrap();
    db.execute_compat(
        "UPDATE local_runtime_sessions SET visibility = 'visible' WHERE session_id = ?1",
        params![LATER],
    )
    .unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        main_before,
        "the change must live only in the WAL"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(
            watch.0.try_wait().unwrap().is_none(),
            "watcher exited: {}",
            logs()
        );
        let found = run.try_messages("mcprobewatchlater");
        if found
            .as_ref()
            .is_ok_and(|hits| hits.iter().any(|(agent, _)| agent == "mcode"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the shown session was not indexed: {found:?}\n{}",
            logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    db.close().unwrap();
}
