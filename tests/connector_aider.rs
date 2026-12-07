//! Aider connector integration tests.
//!
//! Fixtures follow what aider/io.py writes to `.aider.chat.history.md`:
//! - each run opens with `# aider chat started at <time>`;
//! - every prompt line, the user's `/commands` included, is `#### <text>`
//!   ending in Markdown's two-space line break;
//! - Aider's own status and tool output (launch banner, "Added … to the
//!   chat", "Applied edit to …", token reports) are `> ` blockquote lines;
//! - the model's reply is plain Markdown.
//!
//! The parser reads `#### ` blocks as "user", `> ` blocks and the run header
//! (with the launch banner under it) as "system", and plain text after a
//! prompt or status block as "assistant".

use coding_agent_search::connectors::aider::AiderConnector;
use coding_agent_search::connectors::{
    Connector, NormalizedConversation, NormalizedMessage, ScanContext, ScanRoot,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

mod util;

const HISTORY: &str = ".aider.chat.history.md";

/// 2025-12-03T00:00:00Z in ms: a fixed, whole-second history mtime.
const PINNED_MTIME_MS: u64 = 1_764_720_000_000;

const DAY_MS: i64 = 86_400_000;

/// One Aider run: the header and launch banner, one prompt, the reply, and
/// the token report Aider prints after it.
const ONE_TURN_RUN: &str = concat!(
    "\n",
    "# aider chat started at 2025-12-01 20:07:47\n",
    "\n",
    "> aider --model sonnet  \n",
    "> Aider v0.86.1  \n",
    "\n",
    "#### Test  \n",
    "\n",
    "Response\n",
    "\n",
    "> Tokens: 1.2k sent, 40 received.  \n",
);

// Helper to create test fixtures
fn create_aider_fixture(dir: &TempDir, filename: &str, content: &str) -> PathBuf {
    let path = dir.path().join(filename);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    path
}

/// Scans `root` as an explicit scan root. Fixtures are sources, not cass
/// state directories, and default detection would also walk the process
/// cwd and HOME.
fn scan_root(root: &Path, since_ts: Option<i64>) -> Vec<NormalizedConversation> {
    let ctx = ScanContext {
        data_dir: root.to_path_buf(),
        scan_roots: vec![ScanRoot::local(root.to_path_buf())],
        since_ts,
        progress_tick: None,
    };
    AiderConnector::new().scan(&ctx).expect("scan")
}

/// Writes `content` as a temp dir's only Aider history and returns its
/// messages, after checking what every message shares: `idx` counts from 0
/// in order, `author` repeats the role, and there is no per-message time.
fn parse_history(content: &str) -> Vec<NormalizedMessage> {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, HISTORY, content);
    let mut convs = scan_root(tmp.path(), None);
    assert_eq!(convs.len(), 1, "one history file is one conversation");
    let messages = convs.remove(0).messages;
    for (position, msg) in messages.iter().enumerate() {
        assert_eq!(msg.idx, i64::try_from(position).unwrap(), "{msg:?}");
        assert_eq!(msg.author.as_deref(), Some(msg.role.as_str()), "{msg:?}");
        assert!(msg.created_at.is_none(), "{msg:?}");
    }
    messages
}

/// Each message as `(role, content)`, for exact transcript assertions.
fn turns(messages: &[NormalizedMessage]) -> Vec<(&str, &str)> {
    messages
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect()
}

/// Sets a history's mtime. Aider records no per-message time, so the
/// connector dates the conversation from the file.
fn set_mtime_ms(path: &Path, ms: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(ms)))
        .unwrap();
}

// =============================================================================
// BASIC PARSING TESTS
// =============================================================================

#[test]
fn aider_parses_chat_history() {
    let fixture_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aider");
    let convs = scan_root(&fixture_root, None);

    assert_eq!(convs.len(), 1, "the fixture directory holds one history");
    let conv = &convs[0];
    assert_eq!(conv.agent_slug, "aider");
    assert_eq!(conv.title.as_deref(), Some("Aider Chat: aider"));
    assert_eq!(conv.workspace.as_deref(), Some(fixture_root.as_path()));
    assert_eq!(conv.source_path, fixture_root.join(HISTORY));

    // One run: the header with its launch banner, `/add` and Aider's
    // confirmation, the refactor prompt, a reply carrying a SEARCH/REPLACE
    // block (its `>>>>>>> REPLACE` line is inside the fence, so it is not
    // status), then the token report and edit confirmation.
    let reply = concat!(
        "Sure, here is the code.\n",
        "\n",
        "src/main.rs\n",
        "```rust\n",
        "<<<<<<< SEARCH\n",
        "fn main() {\n",
        "    println!(\"hello\");\n",
        "}\n",
        "=======\n",
        "fn main() {\n",
        "    greet();\n",
        "}\n",
        "\n",
        "fn greet() {\n",
        "    println!(\"hello\");\n",
        "}\n",
        ">>>>>>> REPLACE\n",
        "```",
    );
    assert_eq!(
        turns(&conv.messages),
        [
            (
                "system",
                concat!(
                    "# aider chat started at 2025-12-01 20:07:47\n",
                    "\n",
                    "aider --model sonnet\n",
                    "Aider v0.86.1\n",
                    "Main model: claude-sonnet-4-5 with diff edit format\n",
                    "Git repo: .git with 3 files\n",
                    "Repo-map: using 4096 tokens, auto refresh",
                ),
            ),
            ("user", "/add src/main.rs"),
            ("system", "Added src/main.rs to the chat"),
            ("user", "Please refactor."),
            ("assistant", reply),
            (
                "system",
                concat!(
                    "Tokens: 2.3k sent, 96 received. Cost: $0.0084 message, $0.0084 session.\n",
                    "Applied edit to src/main.rs",
                ),
            ),
        ]
    );
    let idx: Vec<i64> = conv.messages.iter().map(|m| m.idx).collect();
    assert_eq!(idx, [0, 1, 2, 3, 4, 5]);
}

/// Test that `agent_slug` is always "aider"
#[test]
fn aider_sets_agent_slug() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, HISTORY, "#### Hello  \n\nWorld\n");

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].agent_slug, "aider");
}

/// Test that `source_path` is set to the chat history file
#[test]
fn aider_sets_source_path() {
    let tmp = TempDir::new().unwrap();
    let path = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].source_path, path);
}

/// Test `external_id` from filename
#[test]
fn aider_sets_external_id_from_filename() {
    let tmp = TempDir::new().unwrap();
    let path = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert_eq!(
        convs[0].external_id,
        Some(path.to_string_lossy().to_string())
    );
}

/// Test title format includes path
#[test]
fn aider_title_includes_path() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, "my-project/.aider.chat.history.md", ONE_TURN_RUN);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    // The title names the history's directory, not the full file path.
    assert_eq!(convs[0].title.as_deref(), Some("Aider Chat: my-project"));
}

/// Test workspace is set to parent directory
#[test]
fn aider_sets_workspace_to_parent() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, "project/.aider.chat.history.md", ONE_TURN_RUN);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].workspace, Some(tmp.path().join("project")));
}

// =============================================================================
// TIMESTAMP TESTS
// =============================================================================

/// Test `started_at` and `ended_at` are set from file mtime
#[test]
fn aider_timestamps_from_mtime() {
    let tmp = TempDir::new().unwrap();
    let path = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);
    set_mtime_ms(&path, PINNED_MTIME_MS);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    // Bead 7k7pl: BOTH timestamps are the file's mtime in ms, not merely
    // present. A regression that emitted 0 / MIN / time::now(), or read the
    // run header's zone-less "2025-12-01 20:07:47", would not match.
    let pinned = i64::try_from(PINNED_MTIME_MS).unwrap();
    assert_eq!(convs[0].started_at, Some(pinned));
    assert_eq!(convs[0].ended_at, Some(pinned));
}

/// Test `since_ts` filtering excludes old files
#[test]
fn aider_since_ts_filters_old_files() {
    let tmp = TempDir::new().unwrap();
    let path = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);
    set_mtime_ms(&path, PINNED_MTIME_MS);
    let pinned = i64::try_from(PINNED_MTIME_MS).unwrap();

    // A watermark a day after the file's last write filters it out...
    assert!(scan_root(tmp.path(), Some(pinned + DAY_MS)).is_empty());
    // ...and one a day before keeps it, so the cut is on the mtime.
    assert_eq!(scan_root(tmp.path(), Some(pinned - DAY_MS)).len(), 1);
}

/// Test `since_ts=None` includes all files
#[test]
fn aider_no_since_ts_includes_all() {
    let tmp = TempDir::new().unwrap();
    let path = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);
    // Even a history last written in 1970 is included without a watermark.
    set_mtime_ms(&path, 100_000);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
}

// =============================================================================
// MESSAGE PARSING TESTS
// =============================================================================

/// Test message indices are sequential
#[test]
fn aider_message_indices_sequential() {
    let msgs = parse_history(concat!(
        "# aider chat started at 2025-12-01 20:07:47\n",
        "> Aider v0.86.1  \n",
        "\n",
        "#### First user message  \n",
        "\n",
        "First response\n",
        "\n",
        "#### Second user message  \n",
        "\n",
        "Second response\n",
    ));

    // The run header, then two prompt/reply turns.
    let idx: Vec<i64> = msgs.iter().map(|m| m.idx).collect();
    assert_eq!(idx, [0, 1, 2, 3, 4]);
    assert_eq!(msgs[1].content, "First user message");
    assert_eq!(msgs[4].content, "Second response");
}

/// Test author field matches role
#[test]
fn aider_author_matches_role() {
    let msgs = parse_history(ONE_TURN_RUN);

    // Covers every role the parser emits: run header, prompt, reply, status.
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "system"]);
    for msg in &msgs {
        assert_eq!(msg.author, Some(msg.role.clone()));
    }
}

/// `#### ` lines are the user's prompts, `/commands` included; `> ` lines are
/// Aider's own status output, recorded as "system". Both prefixes are
/// stripped.
#[test]
fn aider_hash_prefix_is_user_and_quote_prefix_is_status() {
    let msgs = parse_history(concat!(
        "#### /add file.rs  \n",
        "> Added file.rs to the chat  \n",
        "\n",
        "#### Continue this line  \n",
        "\n",
        "Response here\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            ("user", "/add file.rs"),
            ("system", "Added file.rs to the chat"),
            ("user", "Continue this line"),
            ("assistant", "Response here"),
        ]
    );
}

/// Test multi-line user input is combined
#[test]
fn aider_multiline_user_input() {
    // Aider writes each line of a multi-line prompt as its own `#### ` line.
    let msgs = parse_history("#### Line 1  \n#### Line 2  \n#### Line 3  \n\nResponse\n");

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Line 1\nLine 2\nLine 3"),
            ("assistant", "Response")
        ]
    );
}

/// A blank line inside a multi-line prompt is a `####` line with nothing
/// after the marker; it stays part of the prompt.
#[test]
fn aider_multiline_user_input_keeps_blank_prompt_lines() {
    let msgs = parse_history(concat!(
        "#### first paragraph  \n",
        "####   \n",
        "#### second paragraph  \n",
        "####\n",
        "#### third paragraph  \n",
        "\n",
        "Reply\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            (
                "user",
                "first paragraph\n\nsecond paragraph\n\nthird paragraph"
            ),
            ("assistant", "Reply"),
        ]
    );
}

/// Test assistant response after user block
#[test]
fn aider_assistant_after_user() {
    let msgs = parse_history(
        "#### User prompt  \n\nThis is the assistant response.\nMultiple lines here.\n",
    );

    assert_eq!(
        turns(&msgs),
        [
            ("user", "User prompt"),
            (
                "assistant",
                "This is the assistant response.\nMultiple lines here."
            ),
        ]
    );
}

/// Test multiple conversation turns
#[test]
fn aider_multiple_turns() {
    let msgs = parse_history(concat!(
        "#### First question  \n\nFirst answer\n\n",
        "#### Second question  \n\nSecond answer\n\n",
        "#### Third question  \n\nThird answer\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            ("user", "First question"),
            ("assistant", "First answer"),
            ("user", "Second question"),
            ("assistant", "Second answer"),
            ("user", "Third question"),
            ("assistant", "Third answer"),
        ]
    );
}

// =============================================================================
// EMPTY / EDGE CASE TESTS
// =============================================================================

/// Test empty file returns no messages
#[test]
fn aider_empty_file() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, HISTORY, "");

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert!(convs[0].messages.is_empty());
}

/// Test whitespace-only file
#[test]
fn aider_whitespace_only_file() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, HISTORY, "   \n\n\t\n   ");

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert!(convs[0].messages.is_empty());
}

/// Markers with nothing after them open blocks that hold no text, and an
/// empty block is dropped rather than emitted as an empty message.
#[test]
fn aider_bare_markers_produce_no_messages() {
    let msgs = parse_history("####\n>\n\n####   \n>   \n");

    assert!(msgs.is_empty(), "{msgs:?}");
}

/// Test file with only user messages (no responses)
#[test]
fn aider_only_user_messages() {
    // Prompts with no reply or status between them form one user message.
    let msgs = parse_history("#### First command  \n\n#### Second command  \n");

    assert_eq!(turns(&msgs), [("user", "First command\n\nSecond command")]);
}

/// Text before any prompt or status, with no run header, is the "system"
/// preamble; markers only count at the start of a line.
#[test]
fn aider_no_user_prefix_content() {
    let msgs = parse_history("This is just some text\nwithout any #### or > prefix\n");

    assert_eq!(
        turns(&msgs),
        [(
            "system",
            "This is just some text\nwithout any #### or > prefix"
        )]
    );
}

// =============================================================================
// DIRECTORY SCANNING TESTS
// =============================================================================

/// Test scanning finds files in subdirectories
#[test]
fn aider_scans_subdirectories() {
    let tmp = TempDir::new().unwrap();
    for (dir, n) in [
        ("project1", 1),
        ("project2/subdir", 2),
        ("deep/nested/path", 3),
    ] {
        create_aider_fixture(
            &tmp,
            &format!("{dir}/{HISTORY}"),
            &format!("#### Test {n}  \n\nResponse {n}\n"),
        );
    }

    let convs = scan_root(tmp.path(), None);

    // Every history is found, in path order, each parsed on its own.
    let found: Vec<(PathBuf, Vec<(&str, &str)>)> = convs
        .iter()
        .map(|c| {
            (
                c.source_path
                    .strip_prefix(tmp.path())
                    .unwrap()
                    .to_path_buf(),
                turns(&c.messages),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                Path::new("deep/nested/path").join(HISTORY),
                vec![("user", "Test 3"), ("assistant", "Response 3")],
            ),
            (
                Path::new("project1").join(HISTORY),
                vec![("user", "Test 1"), ("assistant", "Response 1")],
            ),
            (
                Path::new("project2/subdir").join(HISTORY),
                vec![("user", "Test 2"), ("assistant", "Response 2")],
            ),
        ]
    );
}

/// Test only .aider.chat.history.md files are scanned
#[test]
fn aider_only_scans_chat_history_files() {
    let tmp = TempDir::new().unwrap();
    // Valid file
    let history = create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);
    // Invalid files (should be ignored), including Aider's own prompt history
    for other in ["other.md", ".aider.log", "chat.md", ".aider.input.history"] {
        create_aider_fixture(&tmp, other, ONE_TURN_RUN);
    }

    let convs = scan_root(tmp.path(), None);

    // Only the .aider.chat.history.md file should be found
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].source_path, history);
}

/// Test multiple chat history files in different projects
#[test]
fn aider_multiple_projects() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(
        &tmp,
        "frontend/.aider.chat.history.md",
        "#### Frontend task  \n\nFrontend done\n",
    );
    create_aider_fixture(
        &tmp,
        "backend/.aider.chat.history.md",
        "#### Backend task  \n\nBackend done\n",
    );

    let convs = scan_root(tmp.path(), None);

    // Each project's history is its own conversation in its own workspace.
    let found: Vec<(PathBuf, Vec<(&str, &str)>)> = convs
        .iter()
        .map(|c| (c.workspace.clone().unwrap(), turns(&c.messages)))
        .collect();
    assert_eq!(
        found,
        [
            (
                tmp.path().join("backend"),
                vec![("user", "Backend task"), ("assistant", "Backend done")],
            ),
            (
                tmp.path().join("frontend"),
                vec![("user", "Frontend task"), ("assistant", "Frontend done")],
            ),
        ]
    );
}

// =============================================================================
// SPECIAL CONTENT TESTS
// =============================================================================

/// Aider logs the user's `/commands` as `#### ` prompts and answers them with
/// `> ` status; each command is kept verbatim as a user message.
#[test]
fn aider_preserves_commands() {
    let msgs = parse_history(concat!(
        "#### /add src/main.rs  \n",
        "> Added src/main.rs to the chat  \n",
        "\n",
        "#### /drop src/test.rs  \n",
        "> Removed src/test.rs from the chat  \n",
        "\n",
        "#### /run cargo build  \n",
        "> Add 0.1k tokens of command output to the chat? (Y)es/(N)o [Yes]: y  \n",
        "> Added 4 lines of output to the chat.  \n",
        "\n",
        "#### fix the warning  \n",
        "\n",
        "Done!\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            ("user", "/add src/main.rs"),
            ("system", "Added src/main.rs to the chat"),
            ("user", "/drop src/test.rs"),
            ("system", "Removed src/test.rs from the chat"),
            ("user", "/run cargo build"),
            (
                "system",
                concat!(
                    "Add 0.1k tokens of command output to the chat? (Y)es/(N)o [Yes]: y\n",
                    "Added 4 lines of output to the chat.",
                ),
            ),
            ("user", "fix the warning"),
            ("assistant", "Done!"),
        ]
    );
}

/// Test code blocks in responses
#[test]
fn aider_code_blocks_in_response() {
    let msgs = parse_history(concat!(
        "#### Write hello world  \n",
        "\n",
        "Here's the code:\n",
        "```rust\n",
        "fn main() {\n",
        "    println!(\"Hello, world!\");\n",
        "}\n",
        "```\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Write hello world"),
            (
                "assistant",
                "Here's the code:\n```rust\nfn main() {\n    println!(\"Hello, world!\");\n}\n```",
            ),
        ]
    );
}

/// Test markdown formatting in response
#[test]
fn aider_markdown_formatting() {
    // A reply's own headings are content: of the `#` lines, only the run
    // header and the `#### ` prompt marker mean anything to the parser.
    let msgs = parse_history(
        "#### Explain this  \n\n# Heading\n\n## Subheading\n\n- Item 1\n- Item 2\n\n**Bold** and *italic*\n",
    );

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Explain this"),
            (
                "assistant",
                "# Heading\n\n## Subheading\n\n- Item 1\n- Item 2\n\n**Bold** and *italic*",
            ),
        ]
    );
}

/// `> ` and `#### ` lines inside a reply's fenced code blocks (``` or ~~~)
/// are code, not Aider status or a new prompt.
#[test]
fn aider_markers_inside_code_fences_are_reply_content() {
    let reply = concat!(
        "Compare first, then quote:\n",
        "```rust\n",
        "if a > b {\n",
        "    println!(\"greater\");\n",
        "}\n",
        "```\n",
        "\n",
        "```markdown\n",
        "> a quoted line\n",
        "#### a heading\n",
        "```\n",
        "\n",
        "~~~text\n",
        "> also quoted\n",
        "~~~\n",
        "\n",
        "That's all.",
    );
    let msgs = parse_history(&format!("#### Ask about comparisons  \n\n{reply}\n"));

    assert_eq!(
        turns(&msgs),
        [("user", "Ask about comparisons"), ("assistant", reply)]
    );
}

/// Each `# aider chat started at` header opens a new "system" preamble that
/// takes in the launch banner under it, even when the previous run stopped
/// inside an unclosed code fence. A run with no prompt is only its preamble.
#[test]
fn aider_each_run_header_starts_a_system_preamble() {
    let msgs = parse_history(concat!(
        "\n",
        "# aider chat started at 2025-12-01 09:00:00\n",
        "\n",
        "> aider --model sonnet  \n",
        "> Aider v0.86.1  \n",
        "\n",
        "# aider chat started at 2025-12-01 10:00:00\n",
        "\n",
        "> aider --model sonnet  \n",
        "> Aider v0.86.1  \n",
        "\n",
        "#### first run prompt  \n",
        "\n",
        "A reply cut off inside its code block:\n",
        "```rust\n",
        "fn half_written() {\n",
        "\n",
        "# aider chat started at 2025-12-02 10:00:00\n",
        "\n",
        "> aider --model sonnet  \n",
        "\n",
        "#### second run prompt  \n",
        "\n",
        "Second reply.\n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            (
                "system",
                "# aider chat started at 2025-12-01 09:00:00\n\naider --model sonnet\nAider v0.86.1",
            ),
            (
                "system",
                "# aider chat started at 2025-12-01 10:00:00\n\naider --model sonnet\nAider v0.86.1",
            ),
            ("user", "first run prompt"),
            (
                "assistant",
                "A reply cut off inside its code block:\n```rust\nfn half_written() {",
            ),
            (
                "system",
                "# aider chat started at 2025-12-02 10:00:00\n\naider --model sonnet",
            ),
            ("user", "second run prompt"),
            ("assistant", "Second reply."),
        ]
    );
}

// =============================================================================
// DETECTION TESTS
// =============================================================================

/// Keep live detect() coverage without changing cwd or environment for sibling
/// libtest threads. The parent requires a receipt emitted after the assertions.
fn isolated_detection(test_name: &str, check: impl FnOnce()) {
    const CHILD_TEST: &str = "CASS_AIDER_DETECTION_CHILD";
    if dotenvy::var(CHILD_TEST).ok().as_deref() == Some(test_name) {
        check();
        println!("cass-aider-detection-ok:{test_name}");
        return;
    }

    let fixture = TempDir::new().unwrap();
    let home = fixture.path().join("home");
    let cwd = fixture.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test_name, "--nocapture"])
        .env_clear()
        .current_dir(&cwd)
        .env(CHILD_TEST, test_name)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RUST_MIN_STACK", "134217728");
    for key in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = util::timeout::spawn_with_timeout_or_diag(
        command,
        test_name,
        Some(fixture.path()),
        std::time::Duration::from_secs(60),
    );
    assert!(
        output.status.success(),
        "Aider detection child failed: {:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains(&format!("cass-aider-detection-ok:{test_name}")),
        "Aider detection child did not reach its assertions"
    );
}

/// Detect should only succeed when an aider history is actually present
/// and the probe should remain fast (no recursive walk on every call).
#[test]
fn aider_detect_requires_marker_and_is_fast() {
    use std::time::Instant;

    isolated_detection("aider_detect_requires_marker_and_is_fast", || {
        let cwd = std::env::current_dir().unwrap();
        // Build a moderately large directory tree to catch accidental recursion.
        for i in 0..50 {
            let dir = cwd.join(format!("nested/{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("noise.txt"), "noise").unwrap();
        }

        let start = Instant::now();
        let conn = AiderConnector::new();
        let result = conn.detect();
        let elapsed = start.elapsed();

        // No marker -> should not report detected.
        assert!(
            !result.detected,
            "detect() should be false without marker files"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "detect() should be fast without scanning entire tree"
        );
    });
}

/// Detect succeeds when .aider.chat.history.md is present in cwd
#[test]
fn aider_detect_with_marker_file() {
    isolated_detection("aider_detect_with_marker_file", || {
        let marker = std::env::current_dir()
            .unwrap()
            .join(".aider.chat.history.md");
        std::fs::write(&marker, "stub").unwrap();

        let conn = AiderConnector::new();
        let result = conn.detect();

        assert!(
            result.detected,
            "detect() should succeed when marker exists"
        );
        assert!(
            result
                .evidence
                .iter()
                .any(|e| e.contains(".aider.chat.history.md"))
        );
    });
}

// =============================================================================
// METADATA TESTS
// =============================================================================

/// Test metadata is empty JSON object
#[test]
fn aider_metadata_is_empty() {
    let tmp = TempDir::new().unwrap();
    create_aider_fixture(&tmp, HISTORY, ONE_TURN_RUN);

    let convs = scan_root(tmp.path(), None);

    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].metadata, serde_json::json!({}));
}

/// Test message extra is empty JSON object
#[test]
fn aider_message_extra_is_empty() {
    let msgs = parse_history(ONE_TURN_RUN);

    assert_eq!(msgs.len(), 4, "run header, prompt, reply and status");
    for msg in &msgs {
        assert_eq!(msg.extra, serde_json::json!({}));
    }
}

/// Test message `created_at` is None (aider doesn't store per-message timestamps)
#[test]
fn aider_message_created_at_is_none() {
    let msgs = parse_history(ONE_TURN_RUN);

    assert_eq!(msgs.len(), 4, "run header, prompt, reply and status");
    for msg in &msgs {
        assert!(msg.created_at.is_none());
    }
}

/// Test snippets are empty (aider doesn't extract snippets)
#[test]
fn aider_message_snippets_empty() {
    let msgs = parse_history(ONE_TURN_RUN);

    assert_eq!(msgs.len(), 4, "run header, prompt, reply and status");
    for msg in &msgs {
        assert!(msg.snippets.is_empty());
    }
}

// =============================================================================
// ERROR HANDLING TESTS
// =============================================================================

/// Test scan with non-existent directory returns empty
#[test]
fn aider_nonexistent_directory() {
    // An explicit scan root disables the default fallback to cwd/HOME.
    let convs = scan_root(Path::new("/nonexistent/path/that/does/not/exist"), None);

    assert!(convs.is_empty());
}

/// Test scan with empty directory returns empty
#[test]
fn aider_empty_directory() {
    let tmp = TempDir::new().unwrap();

    let convs = scan_root(tmp.path(), None);

    assert!(convs.is_empty());
}

// =============================================================================
// CONTENT EDGE CASES
// =============================================================================

/// Test very long user input
#[test]
fn aider_long_user_input() {
    let long_prompt = "x".repeat(10_000);
    let msgs = parse_history(&format!("#### {long_prompt}  \n\nResponse\n"));

    assert_eq!(
        turns(&msgs),
        [("user", long_prompt.as_str()), ("assistant", "Response")]
    );
}

/// Test special characters in content
#[test]
fn aider_special_characters() {
    let msgs = parse_history("#### Test with émojis 🎉 and ünïcödé  \n\nResponse with 日本語\n");

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Test with émojis 🎉 and ünïcödé"),
            ("assistant", "Response with 日本語"),
        ]
    );
}

/// Test blank lines between user prompt and response
#[test]
fn aider_blank_lines_between_messages() {
    let msgs = parse_history("#### Question  \n\n\n\n\nAnswer after many blank lines\n");

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Question"),
            ("assistant", "Answer after many blank lines"),
        ]
    );
}

/// Consecutive `#### ` lines form one user message, and consecutive `> `
/// lines one status message.
#[test]
fn aider_consecutive_marker_lines_combined() {
    let msgs = parse_history(concat!(
        "#### Line A  \n",
        "#### Line B  \n",
        "#### Line C  \n",
        "\n",
        "Response\n",
        "\n",
        "> Applied edit to src/a.rs  \n",
        "> Commit 1a2b3c4 refactor: split the module  \n",
    ));

    assert_eq!(
        turns(&msgs),
        [
            ("user", "Line A\nLine B\nLine C"),
            ("assistant", "Response"),
            (
                "system",
                "Applied edit to src/a.rs\nCommit 1a2b3c4 refactor: split the module",
            ),
        ]
    );
}

/// Test trailing whitespace is handled
#[test]
fn aider_trailing_whitespace() {
    let msgs = parse_history("#### Test   \n\nResponse   \n   \n");

    assert_eq!(turns(&msgs), [("user", "Test"), ("assistant", "Response")]);
}
