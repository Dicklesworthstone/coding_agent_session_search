//! Windsurf Cascade sessions through the real `cass` binary. The reader lives
//! in franken_agent_detection (`windsurf`); this proves CASS indexes the hook
//! transcripts in the default store as `windsurf`, reads nothing else under
//! `~/.windsurf`, keeps a raw copy of each transcript, and indexes a Download
//! Trajectory export named in a local source while leaving other Markdown out.

use coding_agent_search::sources::config::{SourceDefinition, SourcesConfig};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The first lines of every Download Trajectory export.
const EXPORT_HEADER: &str = "# Cascade Chat Conversation\n\n  Note: _This is purely the output of the chat conversation and does not contain any raw data, codebase snippets, etc. used to generate the output._\n\n";

fn lines(steps: &[Value]) -> String {
    steps.iter().map(|step| format!("{step}\n")).collect()
}

fn prompt(text: &str) -> Value {
    json!({"type": "user_input", "status": "done", "timestamp": "2026-12-20T10:00:00Z",
           "user_input": {"user_response": text}})
}

fn planner(text: &str) -> Value {
    json!({"type": "planner_response", "status": "done", "timestamp": "2026-12-20T10:00:05Z",
           "planner_response": {"response": text}})
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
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
    sources_config: bool,
}

impl Run<'_> {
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
        command
    }

    fn cass(&self, args: &[&str]) -> Value {
        let output = assert_cmd::Command::from_std(self.command(args))
            .timeout(Duration::from_secs(180))
            .output();
        assert!(output.is_ok(), "{args:?}: {output:?}");
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "{args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Result<Value, _> = serde_json::from_slice(&output.stdout);
        assert!(value.is_ok(), "{args:?}: {value:?}");
        value.unwrap()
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
        let hits = result["hits"].as_array();
        assert!(hits.is_some(), "no hits: {result}");
        hits.unwrap()
            .iter()
            .filter(|hit| hit["content"].as_str().unwrap().contains(phrase))
            .map(|hit| {
                let text = |key: &str| hit[key].as_str().unwrap().to_owned();
                (text("agent"), text("source_path"))
            })
            .collect()
    }
}

fn indexed_by(summary: &Value, name: &str) -> i64 {
    let entry = summary["indexing_stats"]["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["name"] == name);
    assert!(entry.is_some(), "no {name} connector: {summary}");
    entry.unwrap()["conversations"].as_i64().unwrap()
}

#[test]
fn hook_transcripts_in_the_default_store_are_indexed_as_windsurf() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let transcript = home.join(".windsurf/transcripts/trajectory-1.jsonl");
    write(
        &transcript,
        &lines(&[
            prompt("wsprobeprompt why does the build time out"),
            planner("wsprobereply the cache is cold"),
        ]),
    );
    // Windsurf keeps extensions and settings beside its transcripts. A reader
    // that walked all of `~/.windsurf` would take this Cascade-shaped file too.
    let extension = home.join(".windsurf/extensions/acme.tool/history.jsonl");
    write(
        &extension,
        &lines(&[prompt("wsprobeextension not a session")]),
    );
    let run = Run {
        home,
        sources_config: false,
    };

    let summary = run.cass(&["index", "--full", "--json"]);
    assert_eq!(indexed_by(&summary, "windsurf"), 1, "{summary}");
    for phrase in ["wsprobeprompt", "wsprobereply"] {
        let hits = run.messages(phrase);
        assert_eq!(hits.len(), 1, "{phrase}: {hits:?}");
        assert_eq!(hits[0].0, "windsurf", "{phrase}");
        assert!(hits[0].1.ends_with("trajectory-1.jsonl"), "{hits:?}");
    }
    assert!(run.messages("wsprobeextension").is_empty());
    let captured = mirrored_originals(&home.join("cass-data"));
    assert!(
        captured
            .iter()
            .any(|path| path.ends_with("trajectory-1.jsonl")),
        "{captured:?}"
    );
    assert!(
        !captured.iter().any(|path| path.contains("extensions")),
        "{captured:?}"
    );
}

#[test]
fn a_download_trajectory_export_named_in_a_local_source_is_indexed() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let export = home.join("exports/Fix the timeout.md");
    write(
        &export,
        &format!(
            "{EXPORT_HEADER}### User Input\n\nwsprobeexportprompt fix the timeout\n\n\
             ### Planner Response\n\nwsprobeexportreply raised the limit\n"
        ),
    );
    // Markdown without Cascade's export header is not a conversation.
    let notes = home.join("exports/notes.md");
    write(&notes, "### User Input\n\nwsprobenotes plain notes\n");
    let mut source = SourceDefinition::local("windsurf-exports");
    source.paths = [&export, &notes]
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let config = SourcesConfig {
        sources: vec![source],
        disabled_agents: Vec::new(),
    };
    write(
        &home.join(".config/cass/sources.toml"),
        &toml::to_string(&config).unwrap(),
    );
    let run = Run {
        home,
        sources_config: true,
    };

    let summary = run.cass(&["index", "--full", "--json"]);
    assert_eq!(summary["success"], true, "{summary}");
    assert_eq!(indexed_by(&summary, "windsurf"), 1, "{summary}");
    for phrase in ["wsprobeexportprompt", "wsprobeexportreply"] {
        let hits = run.messages(phrase);
        assert_eq!(hits.len(), 1, "{phrase}: {hits:?}");
        assert_eq!(hits[0].0, "windsurf", "{phrase}");
        assert!(hits[0].1.ends_with("Fix the timeout.md"), "{hits:?}");
    }
    assert!(run.messages("wsprobenotes").is_empty());
}
