//! Exercise the real binary module and its Quill-backed session regressions.
// The run entrypoint is exercised through the real binary below.
#[allow(dead_code)]
#[path = "../src/search_service.rs"]
mod search_service;

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

/// Waits for a service child while reading both of its pipes. Reading only after
/// exit deadlocks once the replies outgrow the pipe buffer: the service blocks on
/// write and never reaches its EOF handling (8 KiB pipes once the per-user pipe
/// quota is exhausted, for example).
fn wait_with_output_timeout(
    mut child: std::process::Child,
    timeout: Duration,
    what: &str,
) -> anyhow::Result<std::process::Output> {
    use std::io::Read;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).map(|_| buf)
    });
    let Some(status) = child.wait_timeout(timeout)? else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("{what}");
    };
    Ok(std::process::Output {
        status,
        stdout: out.join().expect("stdout reader")?,
        stderr: err.join().expect("stderr reader")?,
    })
}

#[test]
fn cass_serve_dispatches_stdio_without_entering_ordinary_cli_setup() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let absent = temp.path().join("explicit-never-opened-index");
    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args(["serve", "--stdio", "--index"])
        .arg(&absent)
        .env("CASS_DATA_DIR", temp.path().join("unrelated"))
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{\"op\":\"status\",\"id\":1}\n{\"op\":\"shutdown\",\"id\":2}\n")?;
    drop(input);
    let output = wait_with_output_timeout(
        child,
        Duration::from_secs(20),
        "stdio service did not terminate after shutdown",
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<serde_json::Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[0]["result"]["loaded"], false);
    assert_eq!(replies[0]["result"]["open_attempts"], 0);
    assert_eq!(replies[1]["result"]["shutdown"], true);
    assert!(!absent.exists());
    assert!(!temp.path().join("unrelated").exists());
    Ok(())
}

#[test]
fn cass_serve_help_is_available_without_archive_access() {
    let output = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args(["serve", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for flag in ["--index", "--data-dir", "--stdio"] {
        assert!(help.contains(flag), "{help}");
    }
}

#[test]
fn cass_serve_searches_repeatedly_through_the_real_cli() -> anyhow::Result<()> {
    use coding_agent_search::search::tantivy::{TantivyIndex, expected_index_dir};
    use frankensearch::quill::cass::CassDocument;

    let temp = tempfile::tempdir()?;
    let path = expected_index_dir(temp.path());
    let mut writer = TantivyIndex::open_or_create(&path)?;
    writer.add_prebuilt_documents_slice(&[CassDocument {
        agent: "codex".into(),
        workspace: Some("/work".into()),
        workspace_original: None,
        source_path: "/history/session.jsonl".into(),
        msg_idx: 12,
        created_at: Some(1_700_000_000_000),
        title: Some("fixture".into()),
        content: "retainedreaderneedle".into(),
        source_id: "local".into(),
        origin_kind: "local".into(),
        origin_host: None,
        conversation_id: Some(42),
    }])?;
    writer.commit()?;
    drop(writer);
    std::fs::write(temp.path().join("agent_search.db"), b"must not be opened")?;
    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args(["serve", "--stdio", "--data-dir"])
        .arg(temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    for id in [1, 2] {
        writeln!(
            input,
            "{}",
            serde_json::json!({
                "op": "search", "id": id, "query": "retainedreaderneedle", "limit": 1
            })
        )?;
    }
    // EOF is also a clean lifecycle boundary; no explicit shutdown required.
    drop(input);
    let output = wait_with_output_timeout(
        child,
        Duration::from_secs(30),
        "search worker did not terminate after EOF",
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<serde_json::Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(replies.len(), 2);
    for (position, reply) in replies.iter().enumerate() {
        assert_eq!(reply["ok"], true, "{reply}");
        let result = &reply["result"];
        assert_eq!(result["count"], 1);
        assert_eq!(result["reader_reused"], position > 0);
        assert_eq!(result["snapshot"]["successful_opens"], 1);
        assert_eq!(result["hits"][0]["conversation_id"], 42);
        assert_eq!(result["hits"][0]["message_index"], 13);
        assert_eq!(result["hits"][0]["source_id"], "local");
    }
    assert_eq!(
        std::fs::read(temp.path().join("agent_search.db"))?,
        b"must not be opened"
    );
    Ok(())
}

#[test]
fn gh564_tool_hits_survive_cli_projections_stdio_and_mcp() -> anyhow::Result<()> {
    use coding_agent_search::search::query::{FieldMask, SearchClient, SearchFilters};
    use coding_agent_search::search::tantivy::{TantivyIndex, expected_index_dir};
    use frankensearch::quill::cass::CassDocument;
    use serde_json::{Value, json};

    let temp = tempfile::tempdir()?;
    let path = expected_index_dir(temp.path());
    let mut writer = TantivyIndex::open_or_create(&path)?;
    let query = "deploy cache stall";
    let mut contents: Vec<String> = (1..=24)
        .map(|step| format!("[Tool: Bash - deploy check {step}: did the cache stall]"))
        .collect();
    contents.extend((1..=4).map(|step| {
        format!("note {step}: ordinary prose about release checks. After the deploy the cache had a stall on restart.")
    }));
    let long_tool_id = i64::try_from(contents.len())? + 1;
    contents.push(format!(
        "[Tool: Bash - deploy cache stall {}]",
        "工具 ".repeat(1000)
    ));
    let expected_match_count = contents.len();
    contents.extend([
        "[Tool: Bash - deploy cache stall".into(),
        "[Tool:]".into(),
        "Acknowledged.".into(),
        "System prompt: deploy cache stall".into(),
    ]);
    let documents: Vec<_> = contents
        .into_iter()
        .enumerate()
        .map(|(index, content)| CassDocument {
            agent: "claude_code".into(),
            workspace: Some("/work".into()),
            workspace_original: None,
            source_path: format!("/history/tool-hit-{}.jsonl", index + 1),
            msg_idx: 0,
            created_at: Some(1_700_000_000_000 + index as i64),
            title: Some(query.into()),
            content,
            source_id: "local".into(),
            origin_kind: "local".into(),
            origin_host: None,
            conversation_id: Some(index as i64 + 1),
        })
        .collect();
    writer.add_prebuilt_documents_slice(&documents)?;
    writer.commit()?;
    drop(writer);
    // The long tool call loses its closing bracket in the stored preview.
    // Index-only callers must retain that inconclusive prefix while still
    // rejecting the complete malformed and system-prompt messages above.
    let client = SearchClient::open(&path, None)?.expect("fixture reader");
    let mut expected_pages = Vec::new();
    for limit in [5, 50] {
        let baseline = client.search(query, SearchFilters::default(), limit, 0, FieldMask::FULL)?;
        assert_eq!(baseline.len(), limit.min(expected_match_count));
        let expected: Vec<i64> = baseline
            .iter()
            .map(|hit| hit.conversation_id.unwrap())
            .collect();
        assert!(expected.iter().all(|id| *id <= long_tool_id));
        if limit >= expected_match_count {
            let long_hit = baseline
                .iter()
                .find(|hit| hit.conversation_id == Some(long_tool_id))
                .expect("long tool call must survive without a canonical database");
            assert!(
                long_hit
                    .content
                    .starts_with("[Tool: Bash - deploy cache stall ")
            );
            assert!(long_hit.content.ends_with('…'));
            assert!(!long_hit.content.contains(']'));
        }
        for fields in [
            "minimal",
            "conversation_id,content",
            "conversation_id,snippet",
        ] {
            let child = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
                .args([
                    "search",
                    query,
                    "--robot",
                    "--no-maintenance",
                    "--mode",
                    "lexical",
                    "--fields",
                    fields,
                    "--timeout",
                    "10000",
                    "--limit",
                ])
                .arg(limit.to_string())
                .arg("--data-dir")
                .arg(temp.path())
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_AUTOMATIC_WILDCARD_FALLBACK_MAX_DOCS", "0")
                .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let output = wait_with_output_timeout(
                child,
                Duration::from_secs(30),
                "projected search timed out",
            )?;
            assert!(
                output.status.success(),
                "{fields}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let response: Value = serde_json::from_slice(&output.stdout)?;
            let hits = response["hits"].as_array().expect("CLI hits");
            let actual: Vec<i64> = hits
                .iter()
                .map(|hit| hit["conversation_id"].as_i64().unwrap())
                .collect();
            assert_eq!(actual, expected, "{fields}, limit={limit}");
            if !fields.contains("content") {
                assert!(hits.iter().all(|hit| hit.get("content").is_none()));
            }
        }
        expected_pages.push((limit, expected));
    }

    // Keep the service index-only even when a canonical-looking path exists.
    // Opening this file to resolve the long preview would fail the request.
    let archive = temp.path().join("agent_search.db");
    let archive_sentinel = b"must not be opened to classify a stored preview";
    std::fs::write(&archive, archive_sentinel)?;
    for mcp in [false, true] {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args(["serve", "--stdio", "--data-dir"])
            .arg(temp.path());
        if mcp {
            command.arg("--mcp");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().expect("service stdin");
        if mcp {
            writeln!(
                input,
                "{}",
                json!({
                    "jsonrpc":"2.0", "id":"init", "method":"initialize",
                    "params":{"protocolVersion":"2025-11-25", "capabilities":{},
                        "clientInfo":{"name":"noise-regression","version":"1"}}
                })
            )?;
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
            )?;
        }
        for (id, (limit, _)) in expected_pages.iter().enumerate() {
            for pass in 0..2 {
                let request = if mcp {
                    json!({"jsonrpc":"2.0", "id":id * 2 + pass, "method":"tools/call",
                        "params":{"name":"cass_search", "arguments":{"query":query,"limit":limit}}})
                } else {
                    json!({"op":"search", "id":id * 2 + pass, "query":query,"limit":limit})
                };
                writeln!(input, "{request}")?;
            }
        }
        drop(input);
        let output = wait_with_output_timeout(
            child,
            Duration::from_secs(30),
            "noise regression service timed out",
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let replies = std::str::from_utf8(&output.stdout)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let replies = if mcp { &replies[1..] } else { &replies[..] };
        assert_eq!(replies.len(), expected_pages.len() * 2);
        for (index, reply) in replies.iter().enumerate() {
            let result = if mcp {
                assert_eq!(reply["result"]["isError"], false, "{reply}");
                &reply["result"]["structuredContent"]
            } else {
                assert_eq!(reply["ok"], true, "{reply}");
                &reply["result"]
            };
            let actual: Vec<i64> = result["hits"]
                .as_array()
                .expect("service hits")
                .iter()
                .map(|hit| hit["conversation_id"].as_i64().unwrap())
                .collect();
            assert_eq!(actual, expected_pages[index / 2].1, "MCP={mcp}, {reply}");
        }
    }
    assert_eq!(std::fs::read(&archive)?, archive_sentinel);
    Ok(())
}

#[test]
fn multilingual_cli_stdio_and_mcp_share_the_v9_query_contract() -> anyhow::Result<()> {
    use coding_agent_search::search::tantivy::{TantivyIndex, expected_index_dir};
    use frankensearch::quill::cass::CassDocument;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir()?;
    let path = expected_index_dir(temp.path());
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("v9-quill")
    );
    let mut writer = TantivyIndex::open_or_create(&path)?;
    let documents = [
        (1, "fixture", "Kérlek nézd"),
        (2, "fixture", "k unrelated rlek"),
        (3, "k", "rlek"),
        (4, "fixture", "größere Straße München"),
        (5, "fixture", "ke\u{301}rlek"),
        (6, "fixture", "café"),
        (7, "fixture", "cafeteria"),
        (8, "fixture", "日本語"),
        (9, "fixture", "Проверь сервер и перезапусти nginx"),
        (10, "fixture", "Привет, как дела? Hello world"),
    ]
    .into_iter()
    .map(|(id, title, content)| CassDocument {
        agent: "codex".into(),
        workspace: Some("/work".into()),
        workspace_original: None,
        source_path: format!("/history/multilingual-{id}.jsonl"),
        msg_idx: 0,
        created_at: Some(1_700_000_000_000 + id),
        title: Some(title.into()),
        content: content.into(),
        source_id: "local".into(),
        origin_kind: "local".into(),
        origin_host: None,
        conversation_id: Some(id),
    })
    .collect::<Vec<_>>();
    writer.add_prebuilt_documents_slice(&documents)?;
    writer.commit()?;
    drop(writer);
    let manifest = std::fs::read(path.join("MANIFEST"))?;
    let queries: &[(&str, &[i64])] = &[
        ("kérlek", &[1]),
        ("KÉRLEK", &[1]),
        ("ke\u{301}rlek", &[5]),
        ("kérlek", &[1]),
        ("kérl*", &[1]),
        ("\"kérlek nézd\"", &[1]),
        ("GRÖẞERE", &[4]),
        ("Straße", &[4]),
        ("café*", &[6]),
        ("日本語", &[8]),
        ("kérlek OR é", &[1]),
        ("NOT é", &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]),
        ("NOT 🚀", &[]),
        ("kérlek OR *kérlek*", &[1]),
        ("сервер", &[9]),
        ("СЕРВЕР", &[9]),
        ("серв*", &[9]),
        ("\"проверь сервер\"", &[9]),
        ("ПРИВЕТ", &[10]),
        ("привет OR сервер", &[9, 10]),
        ("сервер AND NOT nginx", &[]),
        ("*", &[]),
        ("OR", &[]),
        ("\"\"", &[]),
    ];

    for mcp in [false, true] {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args(["serve", "--stdio", "--data-dir"])
            .arg(temp.path())
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1");
        if mcp {
            command.arg("--mcp");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().expect("service stdin");
        if mcp {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0", "id":"handshake", "method":"initialize",
                    "params":{"protocolVersion":"2025-11-25", "capabilities":{},
                        "clientInfo":{"name":"multilingual-regression","version":"1"}}})
            )?;
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0", "method":"notifications/initialized"})
            )?;
        }
        for (id, (query, _)) in queries.iter().enumerate() {
            let request = if mcp {
                json!({"jsonrpc":"2.0", "id":id, "method":"tools/call",
                    "params":{"name":"cass_search", "arguments":{"query":query,"limit":20}}})
            } else {
                json!({"op":"search", "id":id, "query":query, "limit":20})
            };
            writeln!(input, "{request}")?;
        }
        drop(input);
        let output = wait_with_output_timeout(
            child,
            Duration::from_secs(30),
            "multilingual search worker did not finish",
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let replies = std::str::from_utf8(&output.stdout)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let search_replies = if mcp { &replies[1..] } else { &replies[..] };
        assert_eq!(search_replies.len(), queries.len());
        for ((query, expected), reply) in queries.iter().zip(search_replies) {
            let result = if mcp {
                assert_eq!(reply["result"]["isError"], false, "{query:?}: {reply}");
                &reply["result"]["structuredContent"]
            } else {
                assert_eq!(reply["ok"], true, "{query:?}: {reply}");
                &reply["result"]
            };
            let hits = result["hits"].as_array().expect("search hits");
            let actual = hits
                .iter()
                .map(|hit| {
                    hit["conversation_id"]
                        .as_i64()
                        .expect("conversation identity")
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                actual,
                expected.iter().copied().collect(),
                "MCP={mcp}, {query:?}"
            );
            assert_eq!(hits.len(), expected.len(), "duplicate hits for {query:?}");
            assert_eq!(result["count"], expected.len());
        }
    }
    // The ordinary CLI dispatch has its own argument projection and sparse
    // fallback path. Exercise it as well as the retained worker interfaces.
    for (query, expected) in [
        ("kérlek", vec![1]),
        ("ke\u{301}rlek", vec![5]),
        ("kérl*", vec![1]),
        ("NOT é", vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]),
        ("kérlek OR 🚀", vec![]),
        ("сервер", vec![9]),
        ("СЕРВЕР", vec![9]),
        ("серв*", vec![9]),
        ("привет", vec![10]),
    ] {
        let child = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
            .args([
                "search",
                query,
                "--robot",
                "--no-maintenance",
                "--mode",
                "lexical",
                "--fields",
                "source_path,conversation_id",
                "--limit",
                "20",
                "--timeout",
                "10000",
                "--data-dir",
            ])
            .arg(temp.path())
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let output = wait_with_output_timeout(
            child,
            Duration::from_secs(30),
            "multilingual CLI search did not finish",
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(reply["budget"]["timed_out"], false, "{reply}");
        let hits = reply["hits"].as_array().expect("CLI search hits");
        let actual = hits
            .iter()
            .map(|hit| {
                hit["conversation_id"]
                    .as_i64()
                    .expect("conversation identity")
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected.iter().copied().collect(), "CLI {query:?}");
        assert_eq!(hits.len(), expected.len());
    }
    assert_eq!(std::fs::read(path.join("MANIFEST"))?, manifest);
    assert!(!temp.path().join("index/v10-quill").exists());
    assert!(!temp.path().join("agent_search.db").exists());
    Ok(())
}

#[test]
fn cass_serve_mcp_dispatches_real_negotiation_without_archive_access() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let absent = temp.path().join("never-opened");
    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
        .args(["serve", "--stdio", "--mcp", "--index"])
        .arg(&absent)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    for request in [
        serde_json::json!({"jsonrpc": "2.0", "id": "handshake", "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "fixture", "version": "1"}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        serde_json::json!({"jsonrpc": "2.0", "id": "catalog", "method": "tools/list"}),
        serde_json::json!({"jsonrpc": "2.0", "id": "status", "method": "tools/call",
            "params": {"name": "cass_status", "arguments": {}}}),
    ] {
        writeln!(input, "{request}")?;
    }
    drop(input);
    let output = wait_with_output_timeout(
        child,
        Duration::from_secs(20),
        "MCP service did not terminate after EOF",
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<serde_json::Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(replies.len(), 3, "notifications get no response");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 4);
    assert_eq!(replies[2]["id"], "status");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["open_attempts"],
        0
    );
    assert!(!absent.exists());
    Ok(())
}

#[test]
fn cass_serve_reads_explicit_canonical_archive_without_opening_an_index() -> anyhow::Result<()> {
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::{Value, json};

    let temp = tempfile::tempdir()?;
    let db = temp.path().join("archive.db");
    let storage = FrankenStorage::open(&db)?;
    let agent = storage.ensure_agent(&Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    let outcome = storage.insert_conversation_tree(
        agent,
        None,
        &Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some("binary-canonical-service".into()),
            title: None,
            source_path: "/absent/source.jsonl".into(),
            started_at: None,
            ended_at: None,
            approx_tokens: None,
            metadata_json: json!({}),
            source_id: "local".into(),
            origin_host: None,
            messages: vec![Message {
                id: None,
                idx: 12,
                role: MessageRole::Agent,
                author: None,
                created_at: None,
                content: "complete canonical evidence δ".into(),
                extra_json: json!({}),
                snippets: Vec::new(),
            }],
        },
    )?;
    drop(storage);
    let before = std::fs::read(&db)?;
    for enabled in [false, true] {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args(["serve", "--stdio", "--index"])
            .arg(temp.path().join("absent-index"));
        if enabled {
            command.arg("--db").arg(&db);
        }
        let mut child = command
            .current_dir(temp.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        writeln!(
            input,
            "{}",
            json!({"op":"view", "id":1,
            "source_path":"/absent/source.jsonl", "source_id":"local",
            "conversation_id":outcome.conversation_id, "message_index":13})
        )?;
        writeln!(input, "{}", json!({"op":"status", "id":2}))?;
        drop(input);
        let output = wait_with_output_timeout(
            child,
            Duration::from_secs(20),
            "canonical service failed to terminate after EOF",
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let replies: Vec<Value> = std::str::from_utf8(&output.stdout)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["ok"], enabled, "{}", replies[0]);
        if enabled {
            assert_eq!(
                replies[0]["result"]["messages"][0]["content"],
                "complete canonical evidence δ"
            );
            assert_eq!(replies[0]["result"]["messages"][0]["message_index"], 13);
        } else {
            assert_eq!(replies[0]["error"]["kind"], "canonical_access_disabled");
        }
        assert_eq!(replies[1]["result"]["open_attempts"], 0);
        assert_eq!(
            replies[1]["result"]["canonical_read_attempts"],
            u64::from(enabled)
        );
        assert!(!temp.path().join("absent-index").exists());
        assert_eq!(std::fs::read(&db)?, before);
    }
    Ok(())
}

// Keep every owned child reaped even when a regression assertion fails.
struct DeadlineChild(std::process::Child);

impl Drop for DeadlineChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn deadline_child(index: &std::path::Path, mcp: bool) -> std::io::Result<DeadlineChild> {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command.args(["serve", "--stdio", "--request-timeout-ms", "500", "--index"]);
    command.arg(index);
    if mcp {
        command.arg("--mcp");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(DeadlineChild)
}

#[test]
fn partial_jsonl_and_mcp_frames_cannot_hold_the_worker_forever() -> anyhow::Result<()> {
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("never-opened");
        let mut child = deadline_child(&index, mcp)?;
        let mut input = child.0.stdin.take().unwrap();
        input.write_all(b"{\"unfinished\":")?;
        input.flush()?;
        // Keep stdin open: EOF would end the frame without exercising the limit.
        let status = child.0.wait_timeout(Duration::from_secs(10))?;
        assert_eq!(status.and_then(|status| status.code()), Some(124));
        assert!(!index.exists());
        drop(input);
    }
    Ok(())
}

#[test]
fn idle_connections_and_completed_requests_do_not_inherit_old_deadlines() -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("never-opened");
        let mut child = deadline_child(&index, mcp)?;
        let mut input = child.0.stdin.take().unwrap();
        let mut output = BufReader::new(child.0.stdout.take().unwrap());
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut line = String::new();
                let result = output.read_line(&mut line).map(|_| line);
                if sender.send(result).is_err() {
                    break;
                }
            }
        });
        for id in [1, 2] {
            std::thread::sleep(Duration::from_millis(750));
            assert!(
                child.0.try_wait()?.is_none(),
                "idle time is not request work"
            );
            let request = if mcp {
                serde_json::json!({"jsonrpc":"2.0", "id":id, "method":"ping"})
            } else {
                serde_json::json!({"op":"status", "id":id})
            };
            writeln!(input, "{request}")?;
            input.flush()?;
            // Independent outer bound: the test must fail even if the service's
            // own watchdog regresses. DeadlineChild reaps it on an early return.
            let line = receiver.recv_timeout(Duration::from_secs(10))??;
            assert!(!line.is_empty());
            let response: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(response["id"], id);
            assert!(response.get("error").is_none(), "{response}");
        }
        drop(input);
        assert!(
            child
                .0
                .wait_timeout(Duration::from_secs(10))?
                .is_some_and(|s| s.success())
        );
        reader.join().expect("bounded response reader panicked");
        assert!(!index.exists());
    }
    Ok(())
}

#[test]
fn blocked_response_pipes_terminate_both_transports() -> anyhow::Result<()> {
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("never-opened");
        let mut child = deadline_child(&index, mcp)?;
        let mut input = child.0.stdin.take().unwrap();
        // Do not drain stdout. Bounded request count, with an 8-KiB correlation
        // ID for MCP, fills the pipe without loading any index or database.
        let request = if mcp {
            serde_json::json!({"jsonrpc":"2.0", "id":"x".repeat(8192), "method":"ping"})
        } else {
            serde_json::json!({"op":"status", "id":1})
        };
        let writer = std::thread::spawn(move || {
            for _ in 0..2048 {
                if writeln!(input, "{request}").is_err() {
                    break;
                }
            }
        });
        let status = child.0.wait_timeout(Duration::from_secs(15))?;
        // Kill/reap on failure before joining a writer that may be in write().
        if status.is_none() {
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
        writer.join().expect("bounded input writer panicked");
        assert_eq!(status.and_then(|status| status.code()), Some(124));
        assert!(!index.exists());
    }
    Ok(())
}

#[test]
fn service_rejects_disabled_or_unbounded_deadlines_before_access() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("never-opened");
    for value in ["0", "300001", "18446744073709551616"] {
        let mut child = DeadlineChild(
            Command::new(assert_cmd::cargo::cargo_bin!("cass"))
                .args(["serve", "--stdio", "--request-timeout-ms", value, "--index"])
                .arg(&index)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let status = child.0.wait_timeout(Duration::from_secs(10))?;
        assert!(status.is_some_and(|status| !status.success()));
        assert!(!index.exists());
    }
    Ok(())
}

#[test]
fn trickling_input_cannot_restart_the_whole_request_deadline() -> anyhow::Result<()> {
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("never-opened");
        let mut child = deadline_child(&index, mcp)?;
        let mut input = child.0.stdin.take().unwrap();
        input.write_all(b"{")?;
        input.flush()?;
        let writer = std::thread::spawn(move || {
            // Keep presenting frame bytes much faster than the 500-ms deadline.
            // A per-read/sliding timer would let this incomplete request survive
            // for five seconds; the whole-request guard must not be extended.
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(50));
                if input.write_all(b" ").and_then(|()| input.flush()).is_err() {
                    break;
                }
            }
        });
        let status = child.0.wait_timeout(Duration::from_secs(3))?;
        if status.is_none() {
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
        writer.join().expect("bounded trickle writer panicked");
        assert_eq!(status.and_then(|status| status.code()), Some(124));
        assert!(!index.exists());
    }
    Ok(())
}

#[test]
fn admission_refusal_reaches_both_transports_without_loading_storage() -> anyhow::Result<()> {
    use std::fs::OpenOptions;
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let pool = temp.path().join("pool");
        std::fs::create_dir(&pool)?;
        std::fs::write(pool.join("policy-v1"), b"CASS-READER-POOL-1\nslots=1\n")?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(pool.join("reader-00.lock"))?;
        lease.try_lock()?;
        let index = temp.path().join("absent-index");
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args(["serve", "--stdio", "--index"])
            .arg(&index)
            .arg("--admission-dir")
            .arg(&pool);
        if mcp {
            command.arg("--mcp");
        }
        let mut child = DeadlineChild(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let mut input = child.0.stdin.take().unwrap();
        let requests = if mcp {
            vec![
                serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                    "protocolVersion":"2025-11-25", "capabilities":{}, "clientInfo":{"name":"fixture","version":"1"}}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
                serde_json::json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{
                    "name":"cass_search", "arguments":{"query":"needle"}}}),
                serde_json::json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{
                    "name":"cass_status", "arguments":{}}}),
            ]
        } else {
            vec![
                serde_json::json!({"op":"search", "id":2, "query":"needle"}),
                serde_json::json!({"op":"status", "id":3}),
            ]
        };
        for request in requests {
            writeln!(input, "{request}")?;
        }
        drop(input);
        assert!(
            child
                .0
                .wait_timeout(Duration::from_secs(20))?
                .is_some_and(|s| s.success())
        );
        let mut output = String::new();
        std::io::Read::read_to_string(&mut child.0.stdout.take().unwrap(), &mut output)?;
        let replies = output
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let (refusal, status) = if mcp {
            assert_eq!(replies.len(), 3);
            assert_eq!(replies[1]["result"]["isError"], true);
            (
                &replies[1]["result"]["structuredContent"],
                &replies[2]["result"]["structuredContent"],
            )
        } else {
            assert_eq!(replies.len(), 2);
            assert_eq!(replies[0]["ok"], false);
            (&replies[0], &replies[1]["result"])
        };
        assert_eq!(refusal["error"]["kind"], "admission_busy");
        assert_eq!(status["open_attempts"], 0);
        assert_eq!(status["canonical_read_attempts"], 0);
        assert_eq!(status["reader_admission"]["lease_held"], false);
        assert!(!index.exists());
    }
    Ok(())
}

#[test]
fn service_memory_policy_is_enabled_in_both_transports_without_storage_access() -> anyhow::Result<()>
{
    for mcp in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("absent-index");
        let pool = temp.path().join("unopened-pool");
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args(["serve", "--stdio", "--index"])
            .arg(&index)
            .arg("--admission-dir")
            .arg(&pool)
            .args(["--max-resident-mib", "2048"]);
        if mcp {
            command.arg("--mcp");
        }
        let mut child = DeadlineChild(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let mut stdout = child.0.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut output = String::new();
            std::io::Read::read_to_string(&mut stdout, &mut output).map(|_| output)
        });
        let mut input = child.0.stdin.take().unwrap();
        let requests = if mcp {
            vec![
                serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                    "protocolVersion":"2025-11-25", "capabilities":{}, "clientInfo":{"name":"fixture","version":"1"}}}),
                serde_json::json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
                serde_json::json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{
                    "name":"cass_status", "arguments":{}}}),
            ]
        } else {
            vec![serde_json::json!({"op":"status", "id":2})]
        };
        for request in requests {
            writeln!(input, "{request}")?;
        }
        drop(input);
        let status = child.0.wait_timeout(Duration::from_secs(20))?;
        if status.is_none() {
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
        let output = reader.join().expect("memory-status reader panicked")?;
        assert!(status.is_some_and(|s| s.success()));
        let replies = output
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let status = if mcp {
            assert_eq!(replies.len(), 2);
            &replies[1]["result"]["structuredContent"]
        } else {
            assert_eq!(replies.len(), 1);
            &replies[0]["result"]
        };
        let memory = &status["memory_supervision"];
        assert_eq!(memory["enabled"], true);
        assert_eq!(memory["limit_bytes"], 2048_u64 * 1024 * 1024);
        assert_eq!(memory["kernel_enforced"], false);
        assert_eq!(memory["limit_exit_code"], 126);
        assert_eq!(memory["sample_interval_ms"], 100);
        assert!(memory["sampled_bytes"].as_u64().unwrap() > 0);
        assert_eq!(status["open_attempts"], 0);
        assert_eq!(status["canonical_read_attempts"], 0);
        assert!(!index.exists());
        assert!(!pool.exists());
    }
    Ok(())
}

#[test]
fn service_memory_configuration_and_initial_overage_fail_before_storage_access()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("absent-index");
    let pool = temp.path().join("unopened-pool");
    for (value, expected_exit) in [
        ("0", 2),
        ("1048577", 2),
        ("18446744073709551616", 2),
        ("1", 126),
    ] {
        let mut child = DeadlineChild(
            Command::new(assert_cmd::cargo::cargo_bin!("cass"))
                .args(["serve", "--stdio", "--index"])
                .arg(&index)
                .arg("--admission-dir")
                .arg(&pool)
                .args(["--max-resident-mib", value])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let status = child.0.wait_timeout(Duration::from_secs(10))?;
        assert_eq!(
            status.and_then(|s| s.code()),
            Some(expected_exit),
            "{value}"
        );
        assert!(!index.exists());
        assert!(!pool.exists());
    }
    Ok(())
}

#[test]
fn binary_refinement_opt_in_is_lazy_and_mcp_rejects_invalid_work_before_access()
-> anyhow::Result<()> {
    use std::io::Read;

    for enabled in [false, true] {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("never-opened-index");
        let model = temp.path().join("never-opened-model");
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        command
            .args([
                "serve",
                "--stdio",
                "--mcp",
                "--request-timeout-ms",
                "5000",
                "--index",
            ])
            .arg(&index);
        if enabled {
            command.arg("--reranker-model").arg(&model);
        }
        let mut child = DeadlineChild(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
        // Drain both pipes while the process runs: an expanded tool catalog
        // must not deadlock the test at an operating-system pipe capacity.
        let mut stdout = child.0.stdout.take().unwrap();
        let output = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let mut stderr = child.0.stderr.take().unwrap();
        let diagnostics = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let mut input = child.0.stdin.take().unwrap();
        for request in [
            serde_json::json!({"jsonrpc": "2.0", "id": "initialize", "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "fixture", "version": "1"}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            serde_json::json!({"jsonrpc": "2.0", "id": "catalog", "method": "tools/list"}),
            serde_json::json!({"jsonrpc": "2.0", "id": "refine", "method": "tools/call",
                "params": {"name": "cass_refine", "arguments": {
                    "query": "relevance", "lexical_query": "performance", "limit": 0}}}),
            serde_json::json!({"jsonrpc": "2.0", "id": "status", "method": "tools/call",
                "params": {"name": "cass_status", "arguments": {}}}),
        ] {
            writeln!(input, "{request}")?;
        }
        drop(input);
        let status = child.0.wait_timeout(Duration::from_secs(15))?;
        if status.is_none() {
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
        let bytes = output.join().expect("stdout reader panicked")?;
        let stderr = diagnostics.join().expect("stderr reader panicked")?;
        assert!(
            status.is_some_and(|status| status.success()),
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        let replies = std::str::from_utf8(&bytes)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(replies.len(), 4);
        assert_eq!(
            replies[1]["result"]["tools"].as_array().unwrap().len(),
            if enabled { 5 } else { 4 }
        );
        assert_eq!(replies[2]["id"], "refine");
        if enabled {
            assert_eq!(replies[2]["result"]["isError"], true);
            assert_eq!(
                replies[2]["result"]["structuredContent"]["error"]["kind"],
                "invalid_request"
            );
        } else {
            assert_eq!(replies[2]["error"]["code"], -32602);
        }
        let state = &replies[3]["result"]["structuredContent"];
        assert_eq!(state["refinement"]["enabled"], enabled);
        assert_eq!(state["refinement"]["load_attempts"], 0);
        assert_eq!(state["open_attempts"], 0);
        assert_eq!(state["models_loaded"], false);
        assert!(!index.exists());
        assert!(!model.exists());
    }
    Ok(())
}
