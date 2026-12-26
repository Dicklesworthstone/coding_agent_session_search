//! Regression tests for Markdown export of direct-file Antigravity
//! transcripts, driven through the `cass export` CLI.
//!
//! Raw Antigravity `transcript.jsonl` steps are
//! `{ step_index, source, type, status, created_at, content?, thinking?, tool_calls? }`
//! and carry no `role`, which used to make the Markdown renderer skip every
//! record and emit only the title.

use std::path::{Path, PathBuf};
use std::process::Command;

fn cass_export(path: &Path, extra: &[&str]) -> String {
    let home = tempfile::tempdir().expect("temp home");
    let output = Command::new(env!("CARGO_BIN_EXE_cass"))
        .arg("export")
        .arg(path)
        .args(extra)
        .env("HOME", home.path())
        .env("CASS_DATA_DIR", home.path().join("cass-data"))
        .env("XDG_DATA_HOME", home.path().join("xdg"))
        .output()
        .expect("run cass export");
    assert!(
        output.status.success(),
        "cass export failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 export")
}

fn write_transcript(body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let logs = dir
        .path()
        .join("brain/5d737e76-6cf8-4557-ac6b-dd0bee568201/.system_generated/logs");
    std::fs::create_dir_all(&logs).expect("create antigravity layout");
    let path = logs.join("transcript.jsonl");
    std::fs::write(&path, body.trim_start()).expect("write transcript");
    (dir, path)
}

fn markdown(body: &str, extra: &[&str]) -> String {
    let (_dir, path) = write_transcript(body);
    let mut args = vec!["--format", "markdown"];
    args.extend_from_slice(extra);
    cass_export(&path, &args)
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

const MIXED: &str = r##"
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-20T01:00:00Z","content":"<USER_REQUEST>\nUSER_PURE_PROMPT: list src.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}
{"step_index":1,"source":"SYSTEM","type":"CONVERSATION_HISTORY","status":"DONE","created_at":"2026-12-20T01:00:00Z"}
{"step_index":2,"source":"SYSTEM","type":"EPHEMERAL_MESSAGE","status":"DONE","created_at":"2026-12-20T01:00:00Z","content":"SYSTEM_EPHEMERAL_NOTE"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T01:00:01Z","content":"AGENT_THINKING_REPLY","thinking":"THINKING_SENTINEL"}
{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T01:00:02Z","content":"AGENT_WITH_TOOLCALL","tool_calls":[{"name":"run_command","id":"c1","arguments":{"command":"ls src"}}]}
{"step_index":5,"source":"MODEL","type":"RUN_COMMAND","status":"DONE","created_at":"2026-12-20T01:00:03Z","content":"TOOL_RUN_RESULT: 3","tool_calls":[{"name":"run_command","id":"c1","arguments":{"command":"ls src"}}]}
{"step_index":6,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-20T01:00:04Z","content":"GENERIC_TASK_STATUS"}
{"step_index":7,"source":"MODEL","type":"VIEW_FILE","status":"DONE","created_at":"2026-12-20T01:00:05Z","content":"TOOL_VIEW_RESULT","tool_calls":null}
{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T01:00:06Z","content":"AGENT_PLAIN_REPLY"}
{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T01:00:07Z","content":"","tool_calls":[{"name":"view_file","id":"c2","arguments":"{\"path\":\"src/lib.rs\"}"}]}
{"step_index":10,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-20T01:00:08Z","content":"SYSTEM_MESSAGE_NOTE"}
{"step_index":11,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T01:00:09Z","content":""}
{"step_index":12,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-20T01:00:10Z","content":"<USER_REQUEST>\nUSER_SECOND_PROMPT\n</USER_REQUEST>"}
{"step_index":13,"source":"USER_EXPLICIT","type":"USER_EXPLICIT","status":"DONE","created_at":"2026-12-20T01:00:11Z","content":"USER_EXPLICIT_TYPE_EVENT"}
{"step_index":14,"source":"MODEL","type":"MODEL","status":"DONE","created_at":"2026-12-20T01:00:12Z","content":"MODEL_TYPE_EVENT"}
"##;

// 1. Pure user message.
#[test]
fn antigravity_md_pure_user_message() {
    let out = markdown(
        r##"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nhello there\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nmeta\n</ADDITIONAL_METADATA>"}"##,
        &[],
    );
    assert!(out.contains("## 👤 User\n\nhello there"), "{out}");
    assert!(!out.contains("USER_REQUEST"), "{out}");
    assert!(!out.contains("ADDITIONAL_METADATA"), "{out}");
}

// 2. Normal agent reply (PLANNER_RESPONSE and MODEL type).
#[test]
fn antigravity_md_plain_agent_reply_and_model_type() {
    let out = markdown(
        r##"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","content":"plain reply"}
{"step_index":1,"source":"MODEL","type":"MODEL","content":"model type reply"}"##,
        &[],
    );
    assert_eq!(count(&out, "## 🤖 Assistant"), 2, "{out}");
    assert!(
        out.find("plain reply") < out.find("model type reply"),
        "{out}"
    );
}

// 3. Reply with thinking: reasoning follows the existing Markdown policy
// (ordinary Markdown export does not render reasoning), reply is kept.
#[test]
fn antigravity_md_thinking_follows_existing_markdown_policy() {
    let body = r##"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","content":"visible reply","thinking":"THINKING_SENTINEL"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","content":"","thinking":"ONLY_THINKING_SENTINEL"}"##;
    for extra in [&[][..], &["--include-tools"][..]] {
        let out = markdown(body, extra);
        assert!(out.contains("visible reply"), "{out}");
        assert!(!out.contains("THINKING_SENTINEL"), "{out}");
        assert_eq!(count(&out, "\n## "), 1, "{out}");
    }
}

// 4. Reply with tool_calls, including content + tool_calls together.
#[test]
fn antigravity_md_tool_calls_keep_content_and_calls() {
    let body = r##"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","content":"AGENT_WITH_TOOLCALL","tool_calls":[{"name":"run_command","arguments":{"command":"ls src"}}]}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","content":"","tool_calls":[{"name":"view_file","arguments":"{\"path\":\"src/lib.rs\"}"}]}"##;
    let with = markdown(body, &["--include-tools"]);
    assert!(with.contains("AGENT_WITH_TOOLCALL"), "{with}");
    assert!(with.contains("**Tool: run_command**"), "{with}");
    assert!(with.contains(r#""command": "ls src""#), "{with}");
    assert!(with.contains("**Tool: view_file**"), "{with}");
    assert!(with.contains(r#""path": "src/lib.rs""#), "{with}");

    let without = markdown(body, &[]);
    assert!(without.contains("AGENT_WITH_TOOLCALL"), "{without}");
    assert!(!without.contains("**Tool:"), "{without}");
    // Tool-call-only step is skipped rather than rendered as an empty heading.
    assert_eq!(count(&without, "## 🤖 Assistant"), 1, "{without}");
}

// 5. Tool execution results (RUN_COMMAND, GENERIC) are distinguished.
#[test]
fn antigravity_md_tool_results_are_distinguished() {
    let body = r##"{"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","content":"calling now"}
{"step_index":1,"source":"MODEL","type":"RUN_COMMAND","content":"TOOL_RUN_RESULT: 3","tool_calls":[{"name":"run_command","arguments":{"command":"ls src"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","content":"GENERIC_TASK_STATUS"}"##;
    let out = markdown(body, &[]);
    assert_eq!(count(&out, "## 🔧 Tool Result"), 2, "{out}");
    assert!(out.contains("TOOL_RUN_RESULT: 3"), "{out}");
    assert!(out.contains("GENERIC_TASK_STATUS"), "{out}");
    assert_eq!(count(&out, "## 🤖 Assistant"), 1, "{out}");
    let with = markdown(body, &["--include-tools"]);
    assert!(with.contains("**Tool: run_command**"), "{with}");
    assert!(with.contains("TOOL_RUN_RESULT: 3"), "{with}");
}

// 6. SYSTEM events hidden by default, shown with --include-system-reminders.
#[test]
fn antigravity_md_system_hidden_by_default_optional_shown() {
    let body = r##"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"hi"}
{"step_index":1,"source":"SYSTEM","type":"CONVERSATION_HISTORY"}
{"step_index":2,"source":"SYSTEM","type":"EPHEMERAL_MESSAGE","content":"SYSTEM_EPHEMERAL_NOTE"}
{"step_index":3,"source":"SYSTEM","type":"SYSTEM_MESSAGE","content":"SYSTEM_MESSAGE_NOTE"}"##;
    let hidden = markdown(body, &["--include-tools"]);
    assert!(hidden.contains("hi"), "{hidden}");
    assert!(!hidden.contains("SYSTEM_EPHEMERAL_NOTE"), "{hidden}");
    assert!(!hidden.contains("SYSTEM_MESSAGE_NOTE"), "{hidden}");
    let shown = markdown(body, &["--include-system-reminders"]);
    assert!(
        shown.contains("## system\n\nSYSTEM_EPHEMERAL_NOTE"),
        "{shown}"
    );
    assert!(
        shown.contains("## system\n\nSYSTEM_MESSAGE_NOTE"),
        "{shown}"
    );
    assert_eq!(count(&shown, "## system"), 2, "{shown}");
}

// 7. Empty content events are skipped cleanly.
#[test]
fn antigravity_md_empty_content_events_skipped() {
    let out = markdown(
        r##"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"hi"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","content":""}
{"step_index":2,"source":"MODEL","type":"GENERIC","content":"   "}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","content":"done"}"##,
        &["--include-tools"],
    );
    assert_eq!(count(&out, "\n## "), 2, "{out}");
    assert!(!out.contains("## 🔧 Tool Result"), "{out}");
}

// 8. Full mixed session: step_index order, no duplicates, nothing lost.
#[test]
fn antigravity_md_mixed_session_order_no_duplicates_no_loss() {
    let out = markdown(MIXED, &["--include-tools"]);
    let ordered = [
        "USER_PURE_PROMPT",
        "AGENT_THINKING_REPLY",
        "AGENT_WITH_TOOLCALL",
        "TOOL_RUN_RESULT: 3",
        "GENERIC_TASK_STATUS",
        "TOOL_VIEW_RESULT",
        "AGENT_PLAIN_REPLY",
        "**Tool: view_file**",
        "USER_SECOND_PROMPT",
        "USER_EXPLICIT_TYPE_EVENT",
        "MODEL_TYPE_EVENT",
    ];
    let mut last = 0;
    for marker in ordered {
        assert_eq!(count(&out, marker), 1, "{marker} in {out}");
        let pos = out.find(marker).unwrap();
        assert!(pos >= last, "{marker} out of order in {out}");
        last = pos;
    }
    for hidden in [
        "SYSTEM_EPHEMERAL_NOTE",
        "SYSTEM_MESSAGE_NOTE",
        "THINKING_SENTINEL",
        "ADDITIONAL_METADATA",
        "local time",
    ] {
        assert!(!out.contains(hidden), "{hidden} leaked in {out}");
    }

    // Records written out of order are sorted back into step_index order.
    let mut lines: Vec<&str> = MIXED.trim().lines().collect();
    lines.reverse();
    let reversed = markdown(&lines.join("\n"), &["--include-tools"]);
    assert_eq!(reversed, out);

    // Default export (no --include-tools) still carries user + agent messages.
    let default = markdown(MIXED, &[]);
    for marker in [
        "USER_PURE_PROMPT",
        "AGENT_THINKING_REPLY",
        "AGENT_WITH_TOOLCALL",
        "AGENT_PLAIN_REPLY",
        "USER_SECOND_PROMPT",
        "MODEL_TYPE_EVENT",
    ] {
        assert_eq!(count(&default, marker), 1, "{marker} in {default}");
    }
}

// JSON export of the raw Antigravity transcript stays verbatim.
#[test]
fn antigravity_json_export_keeps_raw_records() {
    let (_dir, path) = write_transcript(MIXED);
    let json_out = cass_export(&path, &["--format", "json", "--include-tools"]);
    let parsed: serde_json::Value = serde_json::from_str(&json_out).expect("json export");
    let expected: Vec<serde_json::Value> = MIXED
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(parsed, serde_json::Value::Array(expected));
}

// 9. Claude Code and Codex Markdown export regression.
#[test]
fn claude_and_codex_markdown_export_regression() {
    for rel in [
        "tests/fixtures/claude_code_real/projects/-test-project/agent-test123.jsonl",
        "tests/fixtures/codex_real/sessions/2025/11/25/rollout-test.jsonl",
        "tests/fixtures/codex_real/sessions/2025/11/26/rollout-tool-call.jsonl",
    ] {
        let path = fixture(rel);
        for extra in [&[][..], &["--include-tools"][..]] {
            let mut args = vec!["--format", "markdown"];
            args.extend_from_slice(extra);
            let out = cass_export(&path, &args);
            assert!(out.contains("## 👤 User"), "{rel}: {out}");
            assert!(out.contains("## 🤖 Assistant"), "{rel}: {out}");
            assert!(!out.contains("## 🔧 Tool Result"), "{rel}: {out}");
        }
        let json_out = cass_export(&path, &["--format", "json", "--include-tools"]);
        serde_json::from_str::<serde_json::Value>(&json_out).expect("json export parses");
    }
}

// Checked-in Antigravity connector fixture also exports.
#[test]
fn checked_in_antigravity_fixture_exports_markdown() {
    let path = fixture(
        "tests/fixtures/antigravity/brain/aaaa1111-bbbb-2222-cccc-333344445555/.system_generated/logs/transcript.jsonl",
    );
    let out = cass_export(&path, &["--format", "markdown"]);
    assert!(
        out.contains("Search the codebase for the FLYWHEEL marker"),
        "{out}"
    );
    assert!(!out.contains("USER_SETTINGS_CHANGE"), "{out}");
    assert!(
        out.contains("Found the FLYWHEEL marker in notes.txt"),
        "{out}"
    );
    assert!(out.contains("## 🔧 Tool Result"), "{out}");
}
