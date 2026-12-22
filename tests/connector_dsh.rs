//! DeepSeek Harness sessions through the real `cass` binary (GH #569). The
//! parser lives in franken_agent_detection (`dsh`); this proves CASS finds the
//! default store, reads a log of concatenated zstd frames, follows a session as
//! it grows and moves to a newer log format, and leaves injected context and
//! files outside `sessions/` out of the archive.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const SESSION: &str = "0f5c6a1e-7d42-4b7e-9d1f-6c2b8e4a9f10";

fn session_dir(home: &Path) -> PathBuf {
    project_dir(home, "--work-dsh-demo--")
}

fn project_dir(home: &Path, project: &str) -> PathBuf {
    let dir = home
        .join(".dsh/sessions")
        .join(project)
        .join(format!("session-{SESSION}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn header(version: u64) -> Value {
    json!({"type": "session", "version": version, "id": SESSION, "createdAt": 1_767_225_600_000_i64,
           "cwd": "/work/dsh-demo", "isSeeded": false, "delegationDepth": 0})
}

fn user(seq: u64, source: &str, text: &str) -> Value {
    json!({"type": "user/message", "seq": seq, "time": 1_767_225_600_000_i64 + seq as i64,
           "surfaceOp": "append",
           "data": {"role": "user", "id": format!("m{seq}"), "source": {"kind": source},
                    "content": [{"type": "text", "text": text}]}})
}

fn reply(seq: u64, text: &str) -> Value {
    json!({"type": "assistant/message", "seq": seq, "time": 1_767_225_600_000_i64 + seq as i64,
           "surfaceOp": "append",
           "data": {"turn": 1, "step": seq, "usage": {"inputTokens": 80, "outputTokens": 12},
                    "message": {"role": "assistant", "id": format!("m{seq}"),
                                "source": {"kind": "model", "model": "deepseek-v4-flash",
                                           "provider": "deepseek-official"},
                                "content": [{"type": "text", "text": text}]}}})
}

fn plain(records: &[Value]) -> Vec<u8> {
    records
        .iter()
        .flat_map(|record| format!("{record}\n").into_bytes())
        .collect()
}

/// The harness appends each batch of records as its own checksummed frame.
fn frame(records: &[Value]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(&plain(records)).unwrap();
    encoder.finish().unwrap()
}

fn cass(home: &Path, args: &[&str]) -> Value {
    cass_excluding(home, None, args)
}

fn cass_excluding(home: &Path, excluded: Option<&Path>, args: &[&str]) -> Value {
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
        .env("CASS_DATA_DIR", home.join("data"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("RUST_MIN_STACK", "134217728")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .args(["--color", "never"])
        .args(args);
    if let Some(path) = excluded {
        command.env("CASS_EXCLUDE_PATHS", path);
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

/// Text and archived source of each hit, after checking that all are DSH
/// sessions. A word of the title finds every message of its conversation.
fn search(home: &Path, query: &str) -> Vec<(String, String)> {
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
            assert_eq!(hit["agent"], "dsh", "{query}: {result}");
            let text = |key: &str| hit[key].as_str().unwrap().to_owned();
            (text("content"), text("source_path"))
        })
        .collect()
}

/// The archived source of each message that contains `phrase`.
fn messages(home: &Path, phrase: &str) -> Vec<String> {
    let mut hits = search(home, phrase);
    hits.retain(|(content, _)| content.contains(phrase));
    hits.into_iter().map(|(_, source)| source).collect()
}

fn conversations(home: &Path) -> i64 {
    cass(home, &["stats", "--json"])["conversations"]
        .as_i64()
        .unwrap()
}

#[test]
fn a_compressed_session_is_indexed_and_followed_as_it_grows() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let dir = session_dir(home);
    fs::write(home.join(".dsh/.credentials.yaml"), "dshprobecredential: 1").unwrap();
    let log = dir.join("session.v4.jsonl.zstd");
    let mut bytes = [
        frame(&[header(4)]),
        frame(&[
            user(1, "runtime-context", "dshprobeinjected host context"),
            user(2, "user", "dshprobeprompt where is the parser"),
            reply(3, "dshprobereply it is in the library"),
        ]),
    ]
    .concat();
    fs::write(&log, &bytes).unwrap();

    let summary = cass(home, &["index", "--full", "--json"]);
    let connector = summary["indexing_stats"]["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["name"] == "dsh")
        .unwrap_or_else(|| panic!("no dsh connector: {summary}"));
    assert_eq!(connector["conversations"], 1, "{summary}");
    for phrase in ["dshprobeprompt", "dshprobereply"] {
        let hits = messages(home, phrase);
        assert_eq!(hits.len(), 1, "{phrase}");
        assert!(hits[0].ends_with("session.v4.jsonl.zstd"), "{hits:?}");
    }
    for private in ["dshprobeinjected", "dshprobecredential"] {
        assert!(search(home, private).is_empty(), "{private}");
    }

    // A batch still being written is not read, and does not fail the run.
    let next = frame(&[user(4, "user", "dshprobenext add a test")]);
    let torn = [bytes.as_slice(), &next[..next.len() - 1]].concat();
    fs::write(&log, torn).unwrap();
    cass(home, &["index", "--json"]);
    assert!(search(home, "dshprobenext").is_empty());
    assert_eq!(messages(home, "dshprobeprompt").len(), 1);

    // Once it is complete, the message joins the same conversation.
    bytes.extend_from_slice(&next);
    fs::write(&log, &bytes).unwrap();
    cass(home, &["index", "--json"]);
    assert_eq!(messages(home, "dshprobenext").len(), 1);
    assert_eq!(conversations(home), 1);
}

#[test]
fn a_damaged_or_excluded_neighbor_does_not_affect_a_healthy_session() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let healthy = session_dir(home).join("session.v4.jsonl.zstd");
    fs::write(
        &healthy,
        frame(&[header(4), user(1, "user", "dshprobehealthy prompt")]),
    )
    .unwrap();
    // An older readable log beside a damaged newer one must not stand in for it.
    let damaged = project_dir(home, "--work-damaged--");
    let stale = [header(3), user(1, "user", "dshprobestale prompt")];
    fs::write(damaged.join("session.v3.jsonl"), plain(&stale)).unwrap();
    fs::write(damaged.join("session.v4.jsonl.zstd"), b"not a zstd frame").unwrap();
    let excluded = project_dir(home, "--work-private--");
    fs::write(
        excluded.join("session.v4.jsonl.zstd"),
        frame(&[header(4), user(1, "user", "dshprobeexcluded prompt")]),
    )
    .unwrap();
    let excluded = excluded.parent().unwrap();

    let before = fs::read(&healthy).unwrap();
    for run in [&["index", "--full", "--json"][..], &["index", "--json"][..]] {
        cass_excluding(home, Some(excluded), run);
        assert_eq!(messages(home, "dshprobehealthy").len(), 1, "{run:?}");
        assert!(search(home, "dshprobestale").is_empty(), "{run:?}");
        assert!(search(home, "dshprobeexcluded").is_empty(), "{run:?}");
        assert_eq!(conversations(home), 1, "{run:?}");
    }
    assert_eq!(fs::read(&healthy).unwrap(), before);
}

#[test]
fn a_session_rewritten_in_a_newer_format_stays_one_conversation() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let dir = session_dir(home);
    let records = [
        user(1, "user", "dshprobeoldformat first prompt"),
        reply(2, "dshprobeoldreply first answer"),
    ];
    let older = [vec![header(3)], records.to_vec()].concat();
    fs::write(dir.join("session.v3.jsonl"), plain(&older)).unwrap();
    cass(home, &["index", "--full", "--json"]);
    assert_eq!(messages(home, "dshprobeoldformat").len(), 1);

    let newer = [
        vec![header(4)],
        records.to_vec(),
        vec![user(3, "user", "dshprobenewformat second prompt")],
    ]
    .concat();
    fs::write(dir.join("session.v4.jsonl"), plain(&newer)).unwrap();
    cass(home, &["index", "--json"]);
    assert_eq!(conversations(home), 1);
    for phrase in ["dshprobeoldformat", "dshprobeoldreply", "dshprobenewformat"] {
        assert_eq!(messages(home, phrase).len(), 1, "{phrase}");
    }
}
