//! Alma desktop chats (GH #572) and Apache Maka workspace sessions (GH #570)
//! through the real `cass` binary. Both readers live in
//! franken_agent_detection (`alma`, `maka`). This proves CASS indexes and
//! searches them, leaves out what each app hides, and never copies either
//! database into the raw mirror: Alma keeps provider credentials beside its
//! chats, and a Maka workspace database holds capability grants. An ordinary
//! session indexed in the same run is mirrored, so the raw mirror was on.
//! The fixtures are synthetic, shaped after the schemas reported on the issues.

use coding_agent_search::franken_sync::Connection;
use coding_agent_search::sources::config::{SourceDefinition, SourcesConfig};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Alma 0.4.977's chat tables as reported on #572, with a credential row, plus
/// the thread and message columns 0.4.2950 added (reported on #572 too), which
/// the reader must tolerate: the database people have now is the newer one.
const ALMA: &str = r#"PRAGMA journal_mode=DELETE;
CREATE TABLE workspaces (
    id TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT NOT NULL,
    is_temporary INTEGER NOT NULL DEFAULT 0, show_in_list INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE chat_threads (
    id TEXT PRIMARY KEY, title TEXT NOT NULL, model TEXT, metadata TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, is_incognito INTEGER DEFAULT 0,
    workspace_id TEXT REFERENCES workspaces(id),
    parent_thread_id TEXT, sidebar_pin_slot INTEGER, fast_mode INTEGER DEFAULT 0);
CREATE TABLE chat_messages (
    id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES chat_threads(id),
    parent_id TEXT, slot_id TEXT, depth INTEGER NOT NULL DEFAULT 0,
    message TEXT NOT NULL, timestamp TEXT NOT NULL, metadata TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, parent_tool_call_id TEXT);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
INSERT INTO settings VALUES ('providers', '{"apiKey":"almaprobesecret"}');
INSERT INTO workspaces (id, path, name, created_at, updated_at)
VALUES ('w', '/work/alma-probe', 'Probe', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
INSERT INTO chat_threads
    (id, title, model, metadata, created_at, updated_at, is_incognito, workspace_id)
VALUES
    ('chat', 'Probe chat', 'gpt-5', '{"activePath":["u","a"]}',
     '2026-12-01T00:00:00Z', '2026-12-01T00:02:00Z', 0, 'w'),
    ('private', 'Private chat', 'gpt-5', '{}',
     '2026-12-01T00:00:00Z', '2026-12-01T00:02:00Z', 1, 'w'),
    ('nightly', 'Nightly digest', 'gpt-5', '{"isCron":true}',
     '2026-12-01T00:00:00Z', '2026-12-01T00:02:00Z', 0, 'w');
INSERT INTO chat_messages
    (id, thread_id, parent_id, depth, message, timestamp, metadata, created_at, updated_at)
VALUES
    ('u', 'chat', NULL, 0,
     '{"id":"u","role":"user","parts":[{"type":"text","text":"almaprobeprompt why did the build fail"},{"type":"file","filename":"almaprobefilename.log","mediaType":"text/plain","url":"data:text/plain;base64,YWxtYXByb2JlZW1iZWRkZWQ="}]}',
     '2026-12-01T00:00:00Z', '{}', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z'),
    ('a', 'chat', 'u', 1,
     '{"id":"a","role":"assistant","parts":[{"type":"step-start"},{"type":"reasoning","text":"almaprobereasoning"},{"type":"tool-read_file","toolCallId":"c1","state":"output-available","input":{"path":"build.log"},"output":{"stdout":"almaprobetooloutput"}},{"type":"text","text":"almaprobeanswer a name was missing"}]}',
     '2026-12-01T00:01:00Z', '{}', '2026-12-01T00:01:00Z', '2026-12-01T00:01:00Z'),
    ('regenerated', 'chat', 'u', 1,
     '{"id":"regenerated","role":"assistant","parts":[{"type":"text","text":"almaprobediscarded"}]}',
     '2026-12-01T00:02:00Z', '{}', '2026-12-01T00:02:00Z', '2026-12-01T00:02:00Z'),
    ('p', 'private', NULL, 0,
     '{"id":"p","role":"user","parts":[{"type":"text","text":"almaprobeincognito"}]}',
     '2026-12-01T00:00:00Z', '{}', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z'),
    ('n', 'nightly', NULL, 0,
     '{"id":"n","role":"user","parts":[{"type":"text","text":"almaprobescheduled digest"}]}',
     '2026-12-01T00:00:00Z', '{}', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');"#;

#[cfg(unix)]
/// A Maka workspace database shaped after #570, with a capability grant and a
/// deleted session.
const MAKA: &str = r#"PRAGMA journal_mode=DELETE;
CREATE TABLE operational_schema_migrations(scope TEXT, version INTEGER, applied_at INTEGER);
INSERT INTO operational_schema_migrations VALUES ('session', 1, 1767225600000);
CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY, name TEXT, payload_json TEXT,
    model TEXT, backend TEXT, created_at INTEGER, last_message_at INTEGER, is_archived INTEGER,
    parent_session_id TEXT, external_adapter_id TEXT, external_source_session_id TEXT);
CREATE TABLE session_messages(session_id TEXT, sequence INTEGER, message_id TEXT,
    message_type TEXT, message_ts INTEGER, record_json TEXT, PRIMARY KEY(session_id, sequence));
CREATE TABLE session_metadata_tombstones(session_id TEXT);
CREATE TABLE core_client_capability_session_grants(secret TEXT);
INSERT INTO core_client_capability_session_grants VALUES ('makaprobegrant');
INSERT INTO session_metadata VALUES ('gone', 'Deleted', '{}', '', '',
    1767225600000, 1767225600000, 0, NULL, NULL, NULL);
INSERT INTO session_metadata_tombstones VALUES ('gone');
INSERT INTO session_messages VALUES ('gone', 0, 'g', 'user', 1767225600000,
    '{"id":"g","type":"user","text":"makaprobedeleted"}');"#;

fn sql(path: &Path, batch: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_string_lossy().as_ref()).unwrap();
    db.execute_batch(batch).unwrap();
}

#[cfg(unix)]
/// One Maka session `id` whose messages carry `word` in every record kind.
fn maka_session(id: &str, word: &str) -> String {
    let record = |seq: i64, kind: &str, record: Value| {
        let ts = 1_767_225_600_000_i64 + seq * 10_000;
        let record = record.to_string();
        format!(
            "INSERT INTO session_messages VALUES ('{id}', {seq}, '{id}{seq}', '{kind}', {ts}, '{record}');"
        )
    };
    [
        format!(
            "INSERT INTO session_metadata VALUES ('{id}', 'Probe session', '{{\"cwd\":\"/work/maka-probe\"}}', \
             'model', 'native', 1767225600000, 1767225640000, 0, NULL, NULL, NULL);"
        ),
        record(
            0,
            "user",
            json!({"id": format!("{id}0"), "type": "user", "turnId": "t",
                   "displayText": format!("{word}prompt check main"),
                   "text": format!("{word}expanded injected context")}),
        ),
        record(
            1,
            "assistant",
            json!({"id": format!("{id}1"), "type": "assistant", "turnId": "t",
                   "thinking": {"text": format!("{word}reasoning")},
                   "text": format!("{word}answer reading it")}),
        ),
        record(
            2,
            "tool_call",
            json!({"id": format!("{id}2"), "type": "tool_call", "turnId": "t",
                   "toolName": "read", "args": {"file": format!("{word}toolarg")}}),
        ),
        record(
            3,
            "tool_result",
            json!({"id": format!("{id}3"), "type": "tool_result", "turnId": "t",
                   "toolUseId": format!("{id}2"),
                   "content": {"kind": "text", "text": format!("{word}tooloutput")}}),
        ),
    ]
    .join("\n")
}

/// An ordinary Claude Code session, which the raw mirror does capture.
fn claude_session(home: &Path, word: &str) -> PathBuf {
    let dir = home.join(".claude/projects/-work-control");
    fs::create_dir_all(&dir).unwrap();
    let line = |uuid: &str, parent: Value, message: Value, at: &str| {
        json!({"parentUuid": parent, "cwd": "/work/control", "sessionId": "control",
               "version": "2.0.37", "type": message["role"], "message": message,
               "uuid": uuid, "timestamp": at})
        .to_string()
    };
    let lines = [
        line(
            "m1",
            Value::Null,
            json!({"role": "user", "content": format!("{word} question")}),
            "2026-12-01T00:00:00.000Z",
        ),
        line(
            "m2",
            json!("m1"),
            json!({"role": "assistant", "model": "claude", "id": "msg", "type": "message",
                   "content": [{"type": "text", "text": "noted"}]}),
            "2026-12-01T00:00:01.000Z",
        ),
    ];
    let path = dir.join("0f6b1b9e-0000-4000-8000-000000000001.jsonl");
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

/// Where `dirs::config_dir` points for a test HOME.
#[cfg(unix)]
fn config_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join(".config")
    }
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
    env: Vec<(&'static str, &'static str)>,
    sources_config: bool,
}

impl Run<'_> {
    fn cass(&self, args: &[&str]) -> Value {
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
            .env("CASS_RAW_MIRROR", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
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
        let output = assert_cmd::Command::from_std(command)
            .timeout(Duration::from_secs(180))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn index(&self, full: bool) -> Value {
        let summary = if full {
            self.cass(&["index", "--full", "--json"])
        } else {
            self.cass(&["index", "--json"])
        };
        assert_eq!(summary["success"], true, "{summary}");
        summary
    }

    /// Agent and archived source of each message that contains `phrase`.
    fn messages(&self, phrase: &str) -> Vec<(String, String)> {
        let result = self.cass(&[
            "search",
            phrase,
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
        ]);
        result["hits"]
            .as_array()
            .unwrap_or_else(|| panic!("no hits: {result}"))
            .iter()
            .filter(|hit| hit["content"].as_str().unwrap().contains(phrase))
            .map(|hit| {
                let text = |key: &str| hit[key].as_str().unwrap().to_owned();
                (text("agent"), text("source_path"))
            })
            .collect()
    }

    fn agents(&self, phrase: &str) -> Vec<String> {
        self.messages(phrase)
            .into_iter()
            .map(|(agent, _)| agent)
            .collect()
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
fn alma_chats_are_indexed_and_the_credential_database_is_never_mirrored() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    // Outside macOS Alma has no default location: the user selects a folder
    // holding the database, as a configured local source.
    let export = home.join("alma-export");
    let db = export.join("chat_threads.db");
    sql(&db, ALMA);
    let before = fs::read(&db).unwrap();
    claude_session(home, "almaprobecontrol");
    let mut source = SourceDefinition::local("alma-export");
    source.paths = vec![export.to_string_lossy().into_owned()];
    let config = SourcesConfig {
        sources: vec![source],
        disabled_agents: Vec::new(),
    };
    let path = home.join(".config/cass/sources.toml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    let mut run = Run {
        home,
        env: Vec::new(),
        sources_config: true,
    };

    let summary = run.index(true);
    assert_eq!(indexed_by(&summary, "alma"), 1, "{summary}");
    for phrase in [
        "almaprobeprompt",
        "almaprobefilename",
        "almaprobereasoning",
        "almaprobetooloutput",
        "almaprobeanswer",
    ] {
        let hits = run.messages(phrase);
        assert_eq!(hits.len(), 1, "{phrase}: {hits:?}");
        assert_eq!(hits[0].0, "alma", "{phrase}");
        assert!(hits[0].1.ends_with("chat_threads.db"), "{hits:?}");
    }
    // Incognito and scheduled threads, the regenerated reply off the saved
    // path, and the credential row stay out.
    for hidden in [
        "almaprobeincognito",
        "almaprobescheduled",
        "almaprobediscarded",
        "almaprobesecret",
    ] {
        assert!(run.messages(hidden).is_empty(), "{hidden}");
    }
    assert_eq!(run.agents("almaprobecontrol"), ["claude_code"]);
    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        captured
            .iter()
            .any(|path| path.ends_with("0f6b1b9e-0000-4000-8000-000000000001.jsonl")),
        "the ordinary session must be mirrored: {captured:?}"
    );
    assert!(
        !captured.iter().any(|path| path.contains("alma-export")),
        "the Alma database was raw-mirrored: {captured:?}"
    );
    assert_eq!(
        fs::read(&db).unwrap(),
        before,
        "indexing changed the database"
    );

    // The switch brings scheduled threads in; incognito stays out.
    run.env = vec![("CASS_ALMA_INCLUDE_CRON", "1")];
    run.index(true);
    assert_eq!(run.agents("almaprobescheduled"), ["alma"]);
    assert!(run.messages("almaprobeincognito").is_empty());
    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        !captured.iter().any(|path| path.contains("alma-export")),
        "{captured:?}"
    );
}

#[cfg(unix)]
#[test]
fn maka_workspaces_are_indexed_including_later_ones_and_never_mirrored() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let workspaces = config_dir(home).join("Maka/workspaces");
    let red = workspaces.join("red/runtime.sqlite");
    sql(&red, &format!("{MAKA}\n{}", maka_session("s", "makaprobe")));
    let before = fs::read(&red).unwrap();
    claude_session(home, "makaprobecontrol");
    let run = Run {
        home,
        env: Vec::new(),
        sources_config: false,
    };

    let summary = run.index(true);
    assert_eq!(indexed_by(&summary, "maka"), 1, "{summary}");
    for phrase in [
        "makaprobeprompt",
        "makaprobereasoning",
        "makaprobeanswer",
        "makaprobetoolarg",
        "makaprobetooloutput",
    ] {
        let hits = run.messages(phrase);
        assert_eq!(hits.len(), 1, "{phrase}: {hits:?}");
        assert_eq!(hits[0].0, "maka", "{phrase}");
        assert!(hits[0].1.ends_with("red/runtime.sqlite"), "{hits:?}");
    }
    // Expanded prompt context behind the shown text, the deleted session and
    // the capability grant stay out.
    for hidden in ["makaprobeexpanded", "makaprobedeleted", "makaprobegrant"] {
        assert!(run.messages(hidden).is_empty(), "{hidden}");
    }
    assert_eq!(run.agents("makaprobecontrol"), ["claude_code"]);

    // A workspace created after the first run is found by the next one.
    let blue = workspaces.join("blue/runtime.sqlite");
    sql(&blue, &format!("{MAKA}\n{}", maka_session("b", "makablue")));
    run.index(false);
    let hits = run.messages("makablueprompt");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].0, "maka");
    assert!(hits[0].1.ends_with("blue/runtime.sqlite"), "{hits:?}");
    assert_eq!(run.messages("makaprobeprompt").len(), 1);

    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        captured
            .iter()
            .any(|path| path.ends_with("0f6b1b9e-0000-4000-8000-000000000001.jsonl")),
        "the ordinary session must be mirrored: {captured:?}"
    );
    assert!(
        !captured.iter().any(|path| path.contains("runtime.sqlite")),
        "a Maka database was raw-mirrored: {captured:?}"
    );
    assert_eq!(
        fs::read(&red).unwrap(),
        before,
        "indexing changed the database"
    );
}

#[test]
fn maka_workspaces_whose_sessions_share_an_id_stay_two_conversations() {
    // Present together from the first run, and the second added later.
    for later in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let workspaces = config_dir(home).join("Maka/workspaces");
        let red = workspaces.join("red/runtime.sqlite");
        let blue = workspaces.join("blue/runtime.sqlite");
        sql(&red, &format!("{MAKA}\n{}", maka_session("s", "makared")));
        let add_blue = || sql(&blue, &format!("{MAKA}\n{}", maka_session("s", "makablue")));
        if !later {
            add_blue();
        }
        let run = Run {
            home,
            env: Vec::new(),
            sources_config: false,
        };
        run.index(true);
        if later {
            add_blue();
            run.index(false);
        }
        // A further run keeps both.
        for pass in ["first", "again"] {
            if pass == "again" {
                run.index(false);
            }
            for (word, folder) in [("makared", "red"), ("makablue", "blue")] {
                let phrase = format!("{word}prompt");
                let hits = run.messages(&phrase);
                assert_eq!(hits.len(), 1, "later={later} {pass} {phrase}: {hits:?}");
                assert_eq!(hits[0].0, "maka");
                assert!(
                    hits[0].1.ends_with(&format!("{folder}/runtime.sqlite")),
                    "later={later} {pass}: {hits:?}"
                );
            }
        }
    }
}
