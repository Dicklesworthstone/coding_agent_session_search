//! Craft Agents sessions through the real `cass` binary (GH #571). The parser
//! lives in franken_agent_detection (`craft_agent`); this proves CASS finds
//! registered workspaces wherever they are, follows a session that Craft
//! rewrites on every save, and leaves private rows and files out.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn header(id: &str, workspace: &str, saved: i64) -> Value {
    json!({"id": id, "workspaceRootPath": workspace, "createdAt": 1_767_225_600_000_i64,
           "lastUsedAt": saved, "lastMessageAt": saved, "name": format!("Session {id}"),
           "model": "claude-sonnet-4-5", "messageCount": saved % 1000,
           "tokenUsage": {"inputTokens": 400, "outputTokens": 95, "totalTokens": 495}})
}

fn row(id: &str, kind: &str, text: &str) -> Value {
    json!({"id": id, "type": kind, "content": text, "timestamp": 1_767_225_601_000_i64})
}

/// Craft writes a complete temporary file and renames it over the session.
fn save(workspace: &Path, id: &str, rows: &[Value]) -> PathBuf {
    let dir = workspace.join("sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    let next = dir.join("session.jsonl.tmp");
    fs::write(&next, text).unwrap();
    let path = dir.join("session.jsonl");
    fs::rename(&next, &path).unwrap();
    path
}

fn cass(home: &Path, args: &[&str]) -> Value {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command.env_clear();
    // Keep only OS runtime essentials, never the operator's history roots.
    for key in ["PATH", "SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        // Windows resolves the home folder without HOME, so name it.
        .env("CRAFT_CONFIG_DIR", home.join(".craft-agent"))
        .env("CASS_DATA_DIR", home.join("data"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("RUST_MIN_STACK", "134217728")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .args(["--color", "never"])
        .args(args);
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

/// Text and archived source of each hit, after checking that all are Craft
/// sessions. A word of the title finds every message of its conversation.
fn search(home: &Path, query: &str) -> Vec<(String, PathBuf)> {
    let result = cass(
        home,
        &[
            "search",
            query,
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
        ],
    );
    let hits = result["hits"].as_array().unwrap();
    hits.iter()
        .map(|hit| {
            assert_eq!(hit["agent"], "craft_agent", "{query}: {result}");
            let text = |key: &str| hit[key].as_str().unwrap().to_owned();
            (text("content"), PathBuf::from(text("source_path")))
        })
        .collect()
}

/// The archived source of each message that contains `phrase`.
fn messages(home: &Path, phrase: &str) -> Vec<PathBuf> {
    let mut hits = search(home, phrase);
    hits.retain(|(content, _)| content.contains(phrase));
    hits.into_iter().map(|(_, source)| source).collect()
}

#[test]
fn registered_workspaces_are_indexed_and_followed_as_craft_rewrites_them() {
    let home = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(home.path()).unwrap();
    let config = home.join(".craft-agent");
    let builtin = config.join("workspaces.noindex/main");
    let outside = home.join("elsewhere/team");
    let first = vec![
        header(
            "s1",
            "~/.craft-agent/workspaces.noindex/main",
            1_767_225_602_001,
        ),
        row("m1", "user", "craftprobeprompt where is the parser"),
        json!({"id": "m2", "type": "tool", "content": "Running Bash...", "toolName": "Bash",
               "toolUseId": "call_1", "toolInput": {"command": "ls"},
               "toolResult": "craftprobetool parser.rs", "timestamp": 1_767_225_601_500_i64}),
        row("m3", "auth-request", "craftprobeprivate sign-in"),
        row("m4", "assistant", "craftprobereply it is in the library"),
    ];
    let log = save(&builtin, "s1", &first);
    let other = save(
        &outside,
        "s2",
        &[
            header("s2", "~/elsewhere/team", 1_767_225_602_002),
            row("m1", "user", "craftprobeoutside prompt"),
        ],
    );
    let mut hidden = header("s3", "~/elsewhere/team", 1_767_225_602_003);
    hidden["hidden"] = json!(true);
    save(
        &outside,
        "s3",
        &[hidden, row("m1", "user", "craftprobehidden prompt")],
    );
    fs::write(
        config.join("config.json"),
        json!({"workspaces": [{"rootPath": outside}, {"rootPath": builtin}]}).to_string(),
    )
    .unwrap();
    fs::write(config.join("credentials.enc"), "craftprobecredential").unwrap();

    let summary = cass(&home, &["index", "--full", "--json"]);
    let connector = summary["indexing_stats"]["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["name"] == "craft_agent")
        .unwrap_or_else(|| panic!("no craft_agent connector: {summary}"));
    assert_eq!(connector["conversations"], 2, "{summary}");
    for (phrase, source) in [
        ("craftprobeprompt", &log),
        ("craftprobetool", &log),
        ("craftprobereply", &log),
        ("craftprobeoutside", &other),
    ] {
        assert_eq!(
            messages(&home, phrase),
            std::slice::from_ref(source),
            "{phrase}"
        );
    }
    for private in [
        "craftprobeprivate",
        "craftprobehidden",
        "craftprobecredential",
    ] {
        assert!(search(&home, private).is_empty(), "{private}");
    }

    // The next save rewrites the header as well as adding messages.
    let mut second = first;
    second[0] = header(
        "s1",
        "~/.craft-agent/workspaces.noindex/main",
        1_767_225_609_004,
    );
    second.push(row("m5", "user", "craftprobenext add a test"));
    assert_eq!(save(&builtin, "s1", &second), log);
    let before = fs::read(&log).unwrap();
    for _ in 0..2 {
        cass(&home, &["index", "--json"]);
        for phrase in ["craftprobeprompt", "craftprobereply", "craftprobenext"] {
            assert_eq!(
                messages(&home, phrase),
                std::slice::from_ref(&log),
                "{phrase}"
            );
        }
        let stats = cass(&home, &["stats", "--json"]);
        assert_eq!(stats["conversations"], 2, "{stats}");
        assert_eq!(stats["messages"], 5, "{stats}");
    }
    assert_eq!(fs::read(&log).unwrap(), before);
}

fn timed(id: &str, kind: &str, text: &str, at: i64, queued: Option<bool>) -> Value {
    let mut row = json!({"id": id, "type": kind, "content": text, "timestamp": at});
    if let Some(queued) = queued {
        row["isQueued"] = json!(queued);
    }
    row
}

/// A prompt typed while the agent works waits in the file, flagged as queued,
/// in front of the answer being written. Craft sends it after that answer: it
/// clears the flag on the same row and gives it the time of sending. The sent
/// prompt must be kept and found, and nothing archived may be stored twice.
#[test]
fn a_prompt_sent_from_the_queue_is_kept_and_found() {
    let home = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(home.path()).unwrap();
    let config = home.join(".craft-agent");
    let builtin = config.join("workspaces.noindex/main");
    let workspace = "~/.craft-agent/workspaces.noindex/main";
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.json"),
        json!({"workspaces": [{"rootPath": builtin}]}).to_string(),
    )
    .unwrap();
    let question = timed(
        "u1",
        "user",
        "craftqueuequestion walrus",
        1_767_225_601_000,
        None,
    );
    let answer = timed(
        "a1",
        "assistant",
        "craftqueueanswer giraffe",
        1_767_225_601_500,
        None,
    );
    let waiting = timed(
        "u2",
        "user",
        "craftqueuefollowup otter",
        1_767_225_601_200,
        Some(true),
    );
    let sent = timed(
        "u2",
        "user",
        "craftqueuefollowup otter",
        1_767_225_602_000,
        Some(false),
    );
    let second = timed(
        "a2",
        "assistant",
        "craftqueuesecond heron",
        1_767_225_603_000,
        None,
    );
    let index_and_count = |saved: i64, rows: &[&Value]| {
        let mut file = vec![header("q1", workspace, saved)];
        file.extend(rows.iter().map(|row| (*row).clone()));
        let log = save(&builtin, "q1", &file);
        cass(&home, &["index", "--json"]);
        let stats = cass(&home, &["stats", "--json"]);
        (log, stats["messages"].clone())
    };

    let (log, count) = index_and_count(1_767_225_601_001, &[&question]);
    assert_eq!(count, 1);
    let (_, count) = index_and_count(1_767_225_601_201, &[&question, &waiting]);
    assert_eq!(count, 1, "a queued prompt is a draft");
    assert!(messages(&home, "craftqueuefollowup").is_empty());
    let (_, count) = index_and_count(1_767_225_601_501, &[&question, &waiting, &answer]);
    assert_eq!(count, 2);

    let (_, count) = index_and_count(1_767_225_602_001, &[&question, &sent, &answer]);
    assert_eq!(count, 3, "the sent prompt is stored, the answer once");
    assert_eq!(
        messages(&home, "craftqueuefollowup"),
        std::slice::from_ref(&log)
    );
    let (_, count) = index_and_count(1_767_225_603_001, &[&question, &sent, &answer, &second]);
    assert_eq!(count, 4);
    for phrase in [
        "craftqueuequestion",
        "craftqueueanswer",
        "craftqueuefollowup",
        "craftqueuesecond",
    ] {
        assert_eq!(
            messages(&home, phrase),
            std::slice::from_ref(&log),
            "{phrase}"
        );
    }
}
