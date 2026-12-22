use super::super::{Session, protocol::Request};
use super::*;
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::storage::sqlite::FrankenStorage;
use std::path::PathBuf;

struct Fixture {
    root: tempfile::TempDir,
    db: PathBuf,
    conversation: i64,
}

fn archive_image(db: &Path) -> Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let mut image = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let mut name = db.as_os_str().to_os_string();
        name.push(suffix);
        let path = PathBuf::from(name);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        image.push((path, bytes));
    }
    Ok(image)
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("archive.db");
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
                external_id: Some("canonical-service".into()),
                title: Some("Canonical service".into()),
                source_path: PathBuf::from("/absent/shared.sqlite"),
                started_at: None,
                ended_at: None,
                approx_tokens: None,
                metadata_json: json!({}),
                source_id: "local".into(),
                origin_host: None,
                messages: [0, 7, 12, 99, 1000]
                    .into_iter()
                    .map(|idx| Message {
                        id: None,
                        idx,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: None,
                        content: format!("canonical content {idx}"),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    })
                    .collect(),
            },
        )?;
        drop(storage);
        Ok(Self {
            root,
            db,
            conversation: outcome.conversation_id,
        })
    }

    fn view(&self, context: usize) -> View<'_> {
        View {
            source_path: "/absent/shared.sqlite",
            source_id: "local",
            conversation_id: self.conversation,
            message_index: 13,
            context,
        }
    }

    fn request(&self, id: u64, context: usize) -> Request {
        Request::View {
            id,
            source_path: "/absent/shared.sqlite".into(),
            source_id: "local".into(),
            conversation_id: self.conversation,
            message_index: 13,
            context,
        }
    }

    fn content(&self, idx: i64, content: &str) -> Result<()> {
        let storage = FrankenStorage::open(&self.db)?;
        storage.raw().execute_compat(
            "UPDATE messages SET content = ?1 WHERE conversation_id = ?2 AND idx = ?3",
            params![content, self.conversation, idx],
        )?;
        Ok(())
    }
}

#[test]
fn canonical_service_requires_opt_in_and_refuses_invalid_work_before_access() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    let (reply, stop) = session.handle(fixture.request(7, 1));
    assert!(!stop);
    assert_eq!(reply.error.unwrap().kind, "canonical_access_disabled");
    session.archive = Some(fixture.db.clone());
    for (index, context) in [(0, 0), (u64::MAX, 0), (13, MAX_CONTEXT + 1)] {
        let mut value = json!({"op":"view", "id":9, "source_path":"/absent/shared.sqlite",
            "source_id":"local", "conversation_id":fixture.conversation,
            "message_index":index, "context":context});
        let (reply, _) = session.handle(serde_json::from_value(value.clone())?);
        assert_eq!(reply.error.unwrap().kind, "invalid_request");
        value["db"] = json!(fixture.db);
        assert!(
            serde_json::from_value::<Request>(value).is_err(),
            "per-request DB authority is forbidden"
        );
    }
    assert_eq!(session.status()["canonical_read_attempts"], 0);
    assert_eq!(session.open_attempts, 0);
    assert_eq!(session.status()["canonical_database_accessed"], false);
    Ok(())
}

#[test]
fn sparse_context_is_real_messages_with_exact_identity_and_no_raw_access() -> Result<()> {
    let fixture = Fixture::new()?;
    let before = archive_image(&fixture.db)?;
    let payload = read(&fixture.db, &fixture.view(1))?;
    let messages = payload["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|m| m["message_index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [8, 13, 100]
    );
    assert_eq!(messages[1]["content"], "canonical content 12");
    assert_eq!(
        messages.iter().filter(|m| m["is_target"] == true).count(),
        1
    );
    assert_eq!(payload["source_path"], "/absent/shared.sqlite");
    assert_eq!(payload["source_id"], "local");
    assert_eq!(payload["conversation_id"], fixture.conversation);
    assert_eq!(payload["more_before"], true);
    assert_eq!(payload["more_after"], true);
    assert!(payload["matches_lexical_snapshot"].is_null());
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn missing_coordinates_never_substitute_neighbours_or_other_sources() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut view = fixture.view(1);
    view.message_index = 12;
    assert_eq!(
        error_kind(&read(&fixture.db, &view).unwrap_err()),
        "canonical_not_found"
    );
    view.message_index = 13;
    view.source_id = "work-laptop";
    assert_eq!(
        error_kind(&read(&fixture.db, &view).unwrap_err()),
        "canonical_identity_mismatch"
    );
    view.source_id = "local";
    view.source_path = "/absent/SHARED.sqlite";
    assert_eq!(
        error_kind(&read(&fixture.db, &view).unwrap_err()),
        "canonical_identity_mismatch"
    );
    Ok(())
}

#[test]
fn excluded_malformed_payloads_are_not_decoded_but_requested_ones_fail() -> Result<()> {
    let fixture = Fixture::new()?;
    {
        let storage = FrankenStorage::open(&fixture.db)?;
        storage.raw().execute_compat(
            "UPDATE messages SET role = ?1 WHERE conversation_id = ?2 AND idx = 0",
            params![vec![255_u8], fixture.conversation],
        )?;
    }
    assert_eq!(
        read(&fixture.db, &fixture.view(1))?["messages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let failure = read(&fixture.db, &fixture.view(2)).unwrap_err();
    assert!(format!("{failure:#}").contains("canonical role must be text"));
    // The rejected read's rollback must not leave a transaction or reader alive.
    assert!(read(&fixture.db, &fixture.view(0)).is_ok());
    Ok(())
}

#[test]
fn protected_window_or_late_batch_member_refuses_the_complete_request() -> Result<()> {
    let fixture = Fixture::new()?;
    let safe = "DB_PARAMETER=iris\0 δ";
    fixture.content(12, safe)?;
    for text in [
        "config:\n  password: |-\n    IrisPrivateFixture\n  keep: yes",
        "DB_PASSWORD=IrisPrivateFixture",
        r#"tool output: {"password":"IrisPrivateFixture"}"#,
    ] {
        fixture.content(99, text)?;
        let before = archive_image(&fixture.db)?;
        let neighbour = View {
            message_index: 100,
            ..fixture.view(0)
        };
        for error in [
            read(&fixture.db, &neighbour).err().context("target")?,
            read(&fixture.db, &fixture.view(1))
                .err()
                .context("context")?,
            read_batch(&fixture.db, &[fixture.view(0), neighbour])
                .err()
                .context("late batch member")?,
        ] {
            assert_eq!(error_kind(&error), "canonical_protected_content");
            assert!(!format!("{error:#}").contains("IrisPrivateFixture"));
        }
        let window = read(&fixture.db, &fixture.view(0))?;
        assert_eq!(window["messages"][0]["content"], safe);
        assert_eq!(window["content_bytes"], safe.len());
        assert!(archive_image(&fixture.db)? == before);
    }
    Ok(())
}

#[test]
fn text_masked_at_indexing_is_returned_exactly() -> Result<()> {
    let fixture = Fixture::new()?;
    let masked = "header was Authorization: [REDACTED]\npassword=[REDACTED]";
    fixture.content(12, masked)?;
    let window = read(&fixture.db, &fixture.view(0))?;
    assert_eq!(window["messages"][0]["content"], masked);
    Ok(())
}

#[test]
fn content_budget_counts_utf8_and_embedded_nuls_without_partial_success() -> Result<()> {
    let fixture = Fixture::new()?;
    let exact = "\0é".repeat(MAX_CONTENT_BYTES / 3) + "x";
    assert_eq!(exact.len(), MAX_CONTENT_BYTES);
    fixture.content(12, &exact)?;
    let payload = read(&fixture.db, &fixture.view(0))?;
    assert_eq!(payload["messages"][0]["content"], exact);
    assert_eq!(payload["content_bytes"], MAX_CONTENT_BYTES);
    assert!(
        payload["more_before"].is_null(),
        "context-zero does not probe neighbours"
    );
    assert_eq!(
        error_kind(&read(&fixture.db, &fixture.view(1)).unwrap_err()),
        "canonical_payload_too_large"
    );
    fixture.content(12, &"x".repeat(MAX_CONTENT_BYTES + 1))?;
    assert_eq!(
        error_kind(&read(&fixture.db, &fixture.view(0)).unwrap_err()),
        "canonical_payload_too_large"
    );
    fixture.content(12, "readable after refusal")?;
    assert!(read(&fixture.db, &fixture.view(0)).is_ok());
    Ok(())
}

#[test]
fn canonical_views_do_not_load_or_relabel_the_lexical_snapshot() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let (first, stop) = session.handle(fixture.request(1, 0));
    assert!(first.ok && !stop, "{first:?}");
    fixture.content(12, "new canonical content after writer commit")?;
    let (second, _) = session.handle(fixture.request(2, 0));
    assert!(second.ok, "{second:?}");
    assert_eq!(
        second.result.unwrap()["messages"][0]["content"],
        "new canonical content after writer commit"
    );
    assert_eq!(session.open_attempts, 0);
    assert_eq!(session.status()["canonical_read_attempts"], 2);
    assert_eq!(session.status()["canonical_reads_completed"], 2);
    assert!(session.status()["reader_epoch"].is_null());
    assert_eq!(session.status()["freshness"], "not_checked");
    Ok(())
}

#[test]
fn corrupt_or_missing_archive_fails_without_creating_or_repairing_it() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("archive.db");
    let request = View {
        source_path: "/source",
        source_id: "local",
        conversation_id: 1,
        message_index: 1,
        context: 0,
    };
    assert!(read(&path, &request).is_err());
    assert!(!path.exists());
    std::fs::write(&path, b"not an archive")?;
    assert!(read(&path, &request).is_err());
    assert_eq!(std::fs::read(&path)?, b"not an archive");
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_archive_is_not_admitted() -> Result<()> {
    let fixture = Fixture::new()?;
    let link = fixture.root.path().join("alias.db");
    std::os::unix::fs::symlink(&fixture.db, &link)?;
    assert!(format!("{:#}", read(&link, &fixture.view(0)).unwrap_err()).contains("not a symlink"));
    Ok(())
}

#[test]
fn expired_budget_is_an_explicit_refusal_before_snapshot_queries() -> Result<()> {
    let fixture = Fixture::new()?;
    let connection = open_archive(&fixture.db)?;
    let error = read_snapshot(
        &connection,
        &fixture.view(0),
        Instant::now() - Duration::from_secs(4),
    )
    .unwrap_err();
    assert_eq!(error_kind(&error), "canonical_deadline");
    Ok(())
}

fn mcp_exchange(session: &mut Session, requests: &[Value]) -> Result<Vec<Value>> {
    let mut frames = vec![
        json!({"jsonrpc":"2.0", "id":"init", "method":"initialize", "params":{
            "protocolVersion":"2025-11-25", "capabilities":{},
            "clientInfo":{"name":"canonical-regression", "version":"1"}
        }}),
        json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
    ];
    frames.extend_from_slice(requests);
    let input = frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut output = Vec::new();
    super::super::mcp::serve_io(session, &mut std::io::Cursor::new(input), &mut output)?;
    std::str::from_utf8(&output)?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

fn mcp_view(fixture: &Fixture, id: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{
        "name":"cass_view", "arguments":{
            "source_path":"/absent/shared.sqlite", "source_id":"local",
            "conversation_id":fixture.conversation, "message_index":13, "context":1
        }
    }})
}

#[test]
fn mcp_catalog_and_dispatch_require_explicit_canonical_permission() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    let list = json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"});
    let replies = mcp_exchange(&mut session, &[list.clone(), mcp_view(&fixture, json!(2))])?;
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 4);
    assert_eq!(replies[2]["error"]["code"], -32602);
    assert_eq!(session.canonical_read_attempts, 0);
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[list])?;
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    let view = tools
        .iter()
        .find(|tool| tool["name"] == "cass_view")
        .unwrap();
    assert_eq!(view["annotations"]["readOnlyHint"], true);
    assert_eq!(view["inputSchema"]["additionalProperties"], false);
    assert_eq!(view["inputSchema"]["required"].as_array().unwrap().len(), 4);
    assert_eq!(
        view["inputSchema"]["properties"]["context"]["maximum"],
        MAX_CONTEXT
    );
    assert_eq!(
        session.canonical_read_attempts, 0,
        "discovery must not open the archive"
    );
    Ok(())
}

#[test]
fn mcp_view_round_trip_preserves_full_evidence_and_rpc_identity() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.content(12, "full evidence: quotes \" and NUL \0 and Unicode δ😀")?;
    let before = archive_image(&fixture.db)?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[mcp_view(&fixture, json!("view-δ"))])?;
    let reply = &replies[1];
    assert_eq!(reply["id"], "view-δ");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let data = &reply["result"]["structuredContent"];
    let text: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(&text, data);
    assert_eq!(
        data["messages"][1]["content"],
        "full evidence: quotes \" and NUL \0 and Unicode δ😀"
    );
    assert!(data["matches_lexical_snapshot"].is_null());
    assert_eq!(session.open_attempts, 0);
    assert_eq!(session.canonical_reads_completed, 1);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn mcp_view_rejects_path_escalation_and_fire_and_forget_database_reads() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let mut notification = mcp_view(&fixture, json!(1));
    notification.as_object_mut().unwrap().remove("id");
    let mut escalation = mcp_view(&fixture, json!(2));
    escalation["params"]["arguments"]["db"] = json!("/different/archive.db");
    let mut invalid = mcp_view(&fixture, json!(3));
    invalid["params"]["arguments"]["context"] = json!(MAX_CONTEXT + 1);
    let replies = mcp_exchange(&mut session, &[notification, escalation, invalid])?;
    assert_eq!(
        replies.len(),
        3,
        "tool notifications must receive no response"
    );
    assert_eq!(replies[1]["error"]["code"], -32602);
    assert_eq!(replies[2]["result"]["isError"], true);
    assert_eq!(
        replies[2]["result"]["structuredContent"]["error"]["kind"],
        "invalid_request"
    );
    assert_eq!(session.canonical_read_attempts, 0);
    Ok(())
}

#[test]
fn mcp_oversized_canonical_body_is_a_tool_error_not_partial_evidence() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.content(12, &"x".repeat(MAX_CONTENT_BYTES + 1))?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[mcp_view(&fixture, json!(-17))])?;
    let reply = &replies[1];
    assert_eq!(reply["id"], -17);
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(
        reply["result"]["structuredContent"]["error"]["kind"],
        "canonical_payload_too_large"
    );
    assert!(
        reply["result"]["structuredContent"]
            .get("messages")
            .is_none()
    );
    assert_eq!(session.canonical_reads_completed, 0);
    Ok(())
}

#[test]
fn retained_read_transaction_cannot_mix_identity_with_a_newer_body() -> Result<()> {
    let fixture = Fixture::new()?;
    let connection = open_archive(&fixture.db)?;
    let snapshot = Snapshot::begin(&connection)?;
    let pinned = connection.query_map_collect(
        "SELECT id FROM conversations WHERE id = ?1",
        params![fixture.conversation],
        |row| row.get_typed::<i64>(0),
    )?;
    assert_eq!(pinned, vec![fixture.conversation]);
    fixture.content(12, "new body from concurrent writer")?;
    let before = archive_image(&fixture.db)?;
    let old = read_snapshot(&connection, &fixture.view(0), Instant::now())?;
    assert_eq!(old["messages"][0]["content"], "canonical content 12");
    snapshot.release()?;
    drop(connection);
    let new = read(&fixture.db, &fixture.view(0))?;
    assert_eq!(
        new["messages"][0]["content"],
        "new body from concurrent writer"
    );
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_connection_enforces_engine_read_only_not_just_query_only() -> Result<()> {
    let fixture = Fixture::new()?;
    let before = archive_image(&fixture.db)?;
    let connection = open_archive(&fixture.db)?;
    assert_eq!(
        connection
            .query_row("PRAGMA query_only")?
            .get_typed::<i64>(0)?,
        1
    );
    let mutation = "CREATE TABLE forbidden_service_write (id INTEGER PRIMARY KEY)";
    assert!(connection.execute(mutation).is_err());
    // Even disabling the SQL policy cannot upgrade the read-only engine open.
    connection.execute("PRAGMA query_only = OFF")?;
    assert!(connection.execute(mutation).is_err());
    connection.close_without_checkpoint()?;
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_reads_share_admission_and_release_temporary_leases() -> Result<()> {
    let fixture = Fixture::new()?;
    let pool = super::super::admission::Pool::new(fixture.root.path().join("pool"), 1)?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    session.admission_pool = Some(pool.clone());
    let before = archive_image(&fixture.db)?;
    let holder = pool.acquire()?;
    let (refused, _) = session.handle(fixture.request(1, 0));
    assert_eq!(refused.error.unwrap().kind, "admission_busy");
    assert_eq!(session.canonical_read_attempts, 0);
    drop(holder);
    for id in [2, 3] {
        let (reply, _) = session.handle(fixture.request(id, 0));
        assert!(reply.ok, "{reply:?}");
        assert_eq!(
            reply.result.unwrap()["messages"][0]["content"],
            "canonical content 12"
        );
        drop(super::super::admission::acquire_after_release(&pool)?);
    }
    assert_eq!(session.open_attempts, 0);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

fn batch_request(fixture: &Fixture, id: u64, indices: &[u64], context: usize) -> Request {
    Request::ViewBatch {
        id,
        views: indices
            .iter()
            .map(|&message_index| super::super::protocol::ViewSelection {
                source_path: "/absent/shared.sqlite".into(),
                source_id: "local".into(),
                conversation_id: fixture.conversation,
                message_index,
                context,
            })
            .collect(),
    }
}

#[test]
fn canonical_batch_returns_ordered_sparse_windows_with_one_reader_admission() -> Result<()> {
    let fixture = Fixture::new()?;
    let pool = super::super::admission::Pool::new(fixture.root.path().join("batch-pool"), 1)?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    session.admission_pool = Some(pool.clone());
    let before = archive_image(&fixture.db)?;
    let holder = pool.acquire()?;
    let (refused, _) = session.handle(batch_request(&fixture, 1, &[1001, 13], 1));
    assert_eq!(refused.error.unwrap().kind, "admission_busy");
    assert_eq!(session.canonical_read_attempts, 0);
    drop(holder);
    let (reply, stop) = session.handle(batch_request(&fixture, 2, &[1001, 13], 1));
    assert!(reply.ok && !stop, "{reply:?}");
    let data = reply.result.unwrap();
    assert_eq!(data["window_count"], 2);
    assert_eq!(data["message_occurrences"], 5);
    assert_eq!(data["windows"][0]["message_index"], 1001);
    assert_eq!(data["windows"][1]["message_index"], 13);
    assert_eq!(
        data["windows"][1]["messages"][1]["content"],
        "canonical content 12"
    );
    let mut bytes = 0;
    for window in data["windows"].as_array().unwrap() {
        assert_eq!(
            window["snapshot_policy"],
            "one_archive_read_transaction_per_batch"
        );
        assert_eq!(window["source_path"], "/absent/shared.sqlite");
        assert!(window["matches_lexical_snapshot"].is_null());
        bytes += window["content_bytes"].as_u64().unwrap();
    }
    assert_eq!(data["content_bytes"], bytes);
    assert_eq!(data["all_or_nothing"], true);
    assert_eq!(session.canonical_read_attempts, 1);
    assert_eq!(session.canonical_reads_completed, 1);
    assert_eq!(session.open_attempts, 0);
    assert!(!session.refiner.loaded());
    drop(super::super::admission::acquire_after_release(&pool)?);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_batch_rejects_all_invalid_work_before_archive_or_pool_access() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = Session::new(root.path().join("absent-index"));
    let db = root.path().join("absent.db");
    let pool_path = root.path().join("absent-pool");
    session.archive = Some(db.clone());
    session.admission_pool = Some(super::super::admission::Pool::new(pool_path.clone(), 1)?);
    let valid = json!({"source_path":"/not-opened", "source_id":"local",
        "conversation_id":1, "message_index":1});
    let mut invalid = valid.clone();
    invalid["message_index"] = json!(0);
    let mut huge_context = valid.clone();
    huge_context["context"] = json!(usize::MAX);
    let mut wide = valid.clone();
    wide["context"] = json!(8);
    for views in [
        vec![],
        vec![valid.clone(); MAX_BATCH_VIEWS + 1],
        vec![valid.clone(), invalid],
        vec![valid.clone(), huge_context],
        vec![wide; MAX_BATCH_VIEWS],
    ] {
        let request = serde_json::from_value(json!({"op":"view_batch", "id":7, "views":views}))?;
        let (reply, stop) = session.handle(request);
        assert!(!stop && !reply.ok);
        assert_eq!(reply.error.unwrap().kind, "invalid_request");
    }
    let mut escalated = valid;
    escalated["db"] = json!("/other/archive");
    assert!(
        serde_json::from_value::<Request>(json!({"op":"view_batch", "id":8,
        "views":[escalated]}))
        .is_err()
    );
    assert_eq!(session.canonical_read_attempts, 0);
    assert_eq!(session.open_attempts, 0);
    assert!(!db.exists());
    assert!(!pool_path.exists());
    Ok(())
}

#[test]
fn canonical_batch_permission_is_not_implied_by_valid_coordinates() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    let (reply, _) = session.handle(batch_request(&fixture, 1, &[13], 0));
    assert_eq!(reply.error.unwrap().kind, "canonical_access_disabled");
    assert_eq!(session.canonical_read_attempts, 0);
    Ok(())
}

#[test]
fn canonical_batch_later_failure_never_publishes_a_successful_prefix() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let before = archive_image(&fixture.db)?;
    for mutate in 0..3 {
        let mut request = batch_request(&fixture, 1, &[13, 100], 0);
        let Request::ViewBatch { views, .. } = &mut request else {
            unreachable!()
        };
        let expected = match mutate {
            0 => {
                views[1].message_index = 12;
                "canonical_not_found"
            }
            1 => {
                views[1].source_id = "wrong-source".into();
                "canonical_identity_mismatch"
            }
            _ => {
                views[1].source_path = "/absent/SHARED.sqlite".into();
                "canonical_identity_mismatch"
            }
        };
        let (reply, _) = session.handle(request);
        assert!(!reply.ok);
        assert!(
            reply.result.is_none(),
            "no prefix or body may accompany the error"
        );
        assert_eq!(reply.error.unwrap().kind, expected);
    }
    assert_eq!(session.canonical_reads_completed, 0);
    assert_eq!(session.canonical_read_attempts, 3);
    let (recovered, _) = session.handle(batch_request(&fixture, 2, &[13, 100], 0));
    assert!(recovered.ok, "{recovered:?}");
    assert_eq!(session.canonical_reads_completed, 1);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_batch_has_one_utf8_byte_budget_even_for_repeated_windows() -> Result<()> {
    let fixture = Fixture::new()?;
    let half = "\0é".repeat((MAX_CONTENT_BYTES / 2) / 3) + "xx";
    assert_eq!(half.len(), MAX_CONTENT_BYTES / 2);
    fixture.content(12, &half)?;
    let before = archive_image(&fixture.db)?;
    let pair = [fixture.view(0), fixture.view(0)];
    let data = read_batch(&fixture.db, &pair)?;
    assert_eq!(data["content_bytes"], MAX_CONTENT_BYTES);
    assert_eq!(data["windows"][0]["messages"][0]["content"], half);
    assert_eq!(data["windows"][1]["messages"][0]["content"], half);
    let error = read_batch(
        &fixture.db,
        &[fixture.view(0), fixture.view(0), fixture.view(0)],
    )
    .unwrap_err();
    assert_eq!(error_kind(&error), "canonical_payload_too_large");
    // A refused batch must release its transaction and preserve later reads.
    assert!(read_batch(&fixture.db, &pair).is_ok());
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_batch_uses_one_pinned_snapshot_and_shared_deadline() -> Result<()> {
    let fixture = Fixture::new()?;
    let connection = open_archive(&fixture.db)?;
    let snapshot = Snapshot::begin(&connection)?;
    let pinned = connection.query_map_collect(
        "SELECT id FROM conversations WHERE id = ?1",
        params![fixture.conversation],
        |row| row.get_typed::<i64>(0),
    )?;
    assert_eq!(pinned, vec![fixture.conversation]);
    fixture.content(12, "a newer committed generation")?;
    let before = archive_image(&fixture.db)?;
    let old = read_batch_snapshot(
        &connection,
        &[fixture.view(0), fixture.view(0)],
        Instant::now(),
    )?;
    for window in old["windows"].as_array().unwrap() {
        assert_eq!(window["messages"][0]["content"], "canonical content 12");
    }
    let error = read_batch_snapshot(
        &connection,
        &[fixture.view(0)],
        Instant::now() - LOOKUP_BUDGET - Duration::from_millis(1),
    )
    .unwrap_err();
    assert_eq!(error_kind(&error), "canonical_deadline");
    snapshot.release()?;
    drop(connection);
    let fresh = read_batch(&fixture.db, &[fixture.view(0)])?;
    assert_eq!(
        fresh["windows"][0]["messages"][0]["content"],
        "a newer committed generation"
    );
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn canonical_batch_boundaries_do_not_reset_for_each_window() -> Result<()> {
    let fixture = Fixture::new()?;
    let at_limit = (0..8).map(|_| fixture.view(7)).collect::<Vec<_>>();
    assert!(validate_batch(&at_limit).is_ok()); // 120 requested occurrences
    let beyond = (0..8).map(|_| fixture.view(8)).collect::<Vec<_>>();
    assert!(validate_batch(&beyond).is_err()); // 136 requested occurrences
    let too_many = (0..9).map(|_| fixture.view(0)).collect::<Vec<_>>();
    assert!(validate_batch(&too_many).is_err());
    assert!(validate_batch(&[]).is_err());
    Ok(())
}

#[test]
fn canonical_batch_json_lines_round_trip_is_a_single_complete_reply() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.content(12, "quotes \" and NUL \0 and Unicode δ😀")?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let request = json!({"op":"view_batch", "id":42, "views":[
        {"source_path":"/absent/shared.sqlite", "source_id":"local",
         "conversation_id":fixture.conversation, "message_index":13},
        {"source_path":"/absent/shared.sqlite", "source_id":"local",
         "conversation_id":fixture.conversation, "message_index":1001}
    ]});
    let mut input = std::io::Cursor::new(format!("{request}\n{{\"op\":\"shutdown\",\"id\":43}}\n"));
    let mut output = Vec::new();
    super::super::serve_io(&mut session, &mut input, &mut output)?;
    let lines = std::str::from_utf8(&output)?.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    let response: Value = serde_json::from_str(lines[0])?;
    assert_eq!(response["id"], 42);
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"]["window_count"], 2);
    assert_eq!(
        response["result"]["windows"][0]["messages"][0]["content"],
        "quotes \" and NUL \0 and Unicode δ😀"
    );
    assert_eq!(session.canonical_read_attempts, 1);
    Ok(())
}

fn mcp_batch(fixture: &Fixture, id: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{
        "name":"cass_view_batch", "arguments":{"views":[
            {"source_path":"/absent/shared.sqlite", "source_id":"local",
             "conversation_id":fixture.conversation, "message_index":13},
            {"source_path":"/absent/shared.sqlite", "source_id":"local",
             "conversation_id":fixture.conversation, "message_index":1001}
        ]}
    }})
}

#[test]
fn mcp_canonical_batch_discovery_is_opt_in_and_reuses_exact_view_schema() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    let list = json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"});
    let replies = mcp_exchange(&mut session, &[list.clone(), mcp_batch(&fixture, json!(2))])?;
    assert!(
        !replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "cass_view_batch")
    );
    assert_eq!(replies[2]["error"]["code"], -32602);
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[list])?;
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let batch = tools
        .iter()
        .find(|t| t["name"] == "cass_view_batch")
        .unwrap();
    let view = tools.iter().find(|t| t["name"] == "cass_view").unwrap();
    let schema = &batch["inputSchema"]["properties"]["views"];
    assert_eq!(schema["items"], view["inputSchema"]);
    assert_eq!(schema["minItems"], 1);
    assert_eq!(schema["maxItems"], MAX_BATCH_VIEWS);
    assert_eq!(batch["annotations"]["readOnlyHint"], true);
    assert_eq!(batch["annotations"]["openWorldHint"], false);
    assert_eq!(batch["inputSchema"]["additionalProperties"], false);
    assert_eq!(session.canonical_read_attempts, 0);
    assert_eq!(session.open_attempts, 0);
    Ok(())
}

#[test]
fn mcp_canonical_batch_preserves_rpc_identity_and_complete_evidence() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.content(12, "Unicode δ😀 and quote \" and NUL \0")?;
    let before = archive_image(&fixture.db)?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[mcp_batch(&fixture, json!("batch-δ"))])?;
    let reply = &replies[1];
    assert_eq!(reply["id"], "batch-δ");
    assert_eq!(reply["result"]["isError"], false);
    let data = &reply["result"]["structuredContent"];
    let text: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(&text, data);
    assert_eq!(data["window_count"], 2);
    assert_eq!(
        data["windows"][0]["messages"][0]["content"],
        "Unicode δ😀 and quote \" and NUL \0"
    );
    assert_eq!(data["windows"][1]["message_index"], 1001);
    assert_eq!(
        data["snapshot_policy"],
        "one_archive_read_transaction_per_batch"
    );
    assert!(data["matches_lexical_snapshot"].is_null());
    assert_eq!(session.canonical_read_attempts, 1);
    assert_eq!(session.canonical_reads_completed, 1);
    assert_eq!(session.open_attempts, 0);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn mcp_canonical_batch_rejects_escalation_invalid_tail_and_notifications() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let mut notification = mcp_batch(&fixture, json!(1));
    notification.as_object_mut().unwrap().remove("id");
    let mut escalation = mcp_batch(&fixture, json!(2));
    escalation["params"]["arguments"]["views"][1]["db"] = json!("/other/archive.db");
    let mut invalid = mcp_batch(&fixture, json!(3));
    invalid["params"]["arguments"]["views"][1]["message_index"] = json!(0);
    let mut empty = mcp_batch(&fixture, json!(4));
    empty["params"]["arguments"]["views"] = json!([]);
    let replies = mcp_exchange(&mut session, &[notification, escalation, invalid, empty])?;
    assert_eq!(replies.len(), 4, "the notification is not a request");
    assert_eq!(replies[1]["error"]["code"], -32602);
    for reply in &replies[2..] {
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(
            reply["result"]["structuredContent"]["error"]["kind"],
            "invalid_request"
        );
    }
    assert_eq!(session.canonical_read_attempts, 0);
    assert_eq!(session.open_attempts, 0);
    Ok(())
}

#[test]
fn mcp_canonical_batch_discards_prefix_on_identity_failure_and_recovers() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let before = archive_image(&fixture.db)?;
    let mut mismatch = mcp_batch(&fixture, json!(-9));
    mismatch["params"]["arguments"]["views"][1]["source_id"] = json!("different-source");
    let replies = mcp_exchange(&mut session, &[mismatch, mcp_batch(&fixture, json!(10))])?;
    assert_eq!(replies[1]["id"], -9);
    assert_eq!(replies[1]["result"]["isError"], true);
    let failure = &replies[1]["result"]["structuredContent"];
    assert_eq!(failure["error"]["kind"], "canonical_identity_mismatch");
    assert!(failure.get("windows").is_none());
    assert!(!replies[1].to_string().contains("canonical content 12"));
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(session.canonical_read_attempts, 2);
    assert_eq!(session.canonical_reads_completed, 1);
    assert_eq!(archive_image(&fixture.db)?, before);
    Ok(())
}

#[test]
fn mcp_canonical_batch_enforces_aggregate_content_before_double_encoding() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.content(12, &"\0".repeat(MAX_CONTENT_BYTES / 2))?;
    fixture.content(1000, &"\0".repeat(MAX_CONTENT_BYTES / 2))?;
    let mut session = Session::new(fixture.root.path().join("absent-index"));
    session.archive = Some(fixture.db.clone());
    let replies = mcp_exchange(&mut session, &[mcp_batch(&fixture, json!(1))])?;
    assert_eq!(replies[1]["result"]["isError"], false);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["content_bytes"],
        MAX_CONTENT_BYTES
    );
    assert!(serde_json::to_vec(&replies[1])?.len() < super::super::protocol::MAX_RESPONSE_BYTES);
    fixture.content(1000, &"\0".repeat(MAX_CONTENT_BYTES / 2 + 1))?;
    let replies = mcp_exchange(&mut session, &[mcp_batch(&fixture, json!(2))])?;
    assert_eq!(replies[1]["result"]["isError"], true);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["error"]["kind"],
        "canonical_payload_too_large"
    );
    assert!(
        replies[1]["result"]["structuredContent"]
            .get("windows")
            .is_none()
    );
    Ok(())
}
