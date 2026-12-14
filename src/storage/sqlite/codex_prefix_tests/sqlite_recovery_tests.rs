//! A restored rollout replaces its explicitly partial SQLite projection.
use super::*;

/// Recovery owns a managed home. Keep the shared legacy-prefix fixtures
/// unchanged, then reparse this fixture at its real dated rollout location.
fn recovery_fixture() -> Result<Fixture> {
    let mut fixture = Fixture::new(3, false, true)?;
    let path = fixture._directory.path().join(
        "sessions/2026/11/23/rollout-2026-11-23T12-00-00-00000000-0000-4000-8000-000000000612.jsonl",
    );
    std::fs::create_dir_all(path.parent().context("dated rollout parent")?)?;
    std::fs::rename(&fixture.conversation.source_path, &path)?;
    let ctx = ScanContext::with_roots(
        fixture._directory.path().join("cass"),
        vec![ScanRoot::local(fixture._directory.path().to_path_buf())],
        None,
    );
    let mut scanned = crate::connectors::codex::CodexConnector::new()
        .with_sqlite_recovery(false)
        .scan(&ctx)?;
    assert_eq!(scanned.len(), 1);
    fixture.conversation = crate::indexer::persist::map_to_internal(&scanned.remove(0));
    assert_eq!(fixture.conversation.source_path, path);
    Ok(fixture)
}

fn recovered(fixture: &Fixture) -> Conversation {
    let mut conv = fixture.legacy(2);
    let history = fixture._directory.path().join("thread_history_1.sqlite");
    let thread_id = "00000000-0000-4000-8000-000000000612";
    conv.source_path = history.join(thread_id);
    conv.title = Some("[Partial SQLite recovery] earlier projection".into());
    conv.metadata_json = serde_json::json!({
        "source": "codex_sqlite",
        "session_id": thread_id,
        "partial": true,
        "recovery": {
            "kind": "codex_sqlite",
            "thread_id": thread_id,
            "rollout_path": fixture.conversation.source_path,
            "history_db": history
        }
    });
    // SQLite omits tools and can retain an earlier text/timestamp projection;
    // matching only the external key cannot make it a rollout prefix.
    conv.messages[0].content = "superseded SQLite projection".into();
    conv.messages[0].created_at = None;
    conv.messages[1].content = "SQLite-only stale last reply".into();
    conv.messages[1].role = MessageRole::Agent;
    for (idx, message) in conv.messages.iter_mut().enumerate() {
        message.extra_json = serde_json::json!({
            "partial": true,
            "type": if message.role == MessageRole::User { "userMessage" } else { "agentMessage" },
            "thread_id": thread_id,
            "turn_id": "turn-fixture",
            "item_id": format!("item-{idx}"),
            "rollout_ordinal": idx as i64,
            "source_rowid": idx as i64 + 1,
        });
    }
    conv
}

fn assert_projection(fixture: &Fixture, id: i64, expected: &Conversation) -> Result<()> {
    let actual = fixture.storage.fetch_messages(id)?;
    assert_eq!(actual.len(), expected.messages.len());
    for (actual, expected) in actual.iter().zip(&expected.messages) {
        assert_eq!(actual.idx, expected.idx);
        assert_eq!(actual.role, expected.role);
        assert_eq!(actual.author, expected.author);
        assert_eq!(actual.created_at, expected.created_at);
        assert_eq!(actual.content, expected.content);
    }
    Ok(())
}

fn compressed(fixture: &Fixture) -> Result<Conversation> {
    let plain = &fixture.conversation.source_path;
    let decoded = std::fs::read(plain)?;
    std::fs::rename(plain, plain.with_extension("retained"))?;
    let packed = plain.with_extension("jsonl.zst");
    std::fs::write(&packed, zstd::bulk::compress(&decoded, 3)?)?;
    let ctx = ScanContext::with_roots(
        fixture._directory.path().join("cass"),
        vec![ScanRoot::local(packed)],
        None,
    );
    let scanned = crate::connectors::codex::CodexConnector::new()
        .with_sqlite_recovery(false)
        .scan(&ctx)?;
    assert_eq!(scanned.len(), 1);
    let incoming = crate::indexer::persist::map_to_internal(&scanned[0]);
    assert_eq!(incoming.external_id, fixture.conversation.external_id);
    Ok(incoming)
}

#[test]
fn sqlite_recovery_restoration_replaces_one_canonical_conversation() -> Result<()> {
    for batched in [false, true] {
        let fixture = recovery_fixture()?;
        let id = fixture.seed(&recovered(&fixture))?;
        let before = fixture.rows(id)?;
        let before_metadata = fixture.metadata_columns(id)?;
        fixture.storage.raw().execute("PRAGMA query_only = 1")?;
        assert!(
            fixture
                .storage
                .codex_canonical_preflight_refusal(&fixture.conversation)?
                .is_none()
        );
        assert!(
            fixture
                .storage
                .codex_sqlite_recovery_promotion_needed(&fixture.conversation)?
        );
        fixture.storage.raw().execute("PRAGMA query_only = 0")?;
        assert_eq!(fixture.rows(id)?, before);
        assert_eq!(fixture.metadata_columns(id)?, before_metadata);

        let restored = fixture.ingest(&fixture.conversation, batched)?;
        assert_eq!(restored.conversation_id, id);
        assert!(!restored.conversation_inserted);
        assert!(restored.inserted_indices.is_empty());
        assert_eq!(restored.updated_indices, [0, 1, 2]);
        assert_projection(&fixture, id, &fixture.conversation)?;
        let (count, path, title): (i64, String, Option<String>) =
            fixture.storage.raw().query_row_map(
                "SELECT (SELECT COUNT(*) FROM conversations), source_path, title
                 FROM conversations WHERE id = ?1",
                fparams![id],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
            )?;
        assert_eq!(count, 1);
        assert_eq!(Path::new(&path), fixture.conversation.source_path);
        assert_eq!(title, fixture.conversation.title);
        let metadata = fixture.metadata(id)?;
        assert!(metadata.get("partial").is_none());
        assert!(metadata.get("recovery").is_none());
        assert_eq!(metadata["cass"]["codex_prefix_required"], true);
        assert!(fixture.storage.daily_stats_content_repair_required()?);
        assert!(
            !fixture
                .storage
                .codex_sqlite_recovery_promotion_needed(&fixture.conversation)?
        );
        let replay = fixture.ingest(&fixture.conversation, batched)?;
        assert!(replay.inserted_indices.is_empty());
        assert!(replay.updated_indices.is_empty());
        assert_projection(&fixture, id, &fixture.conversation)?;
    }
    Ok(())
}

#[test]
fn sqlite_recovery_restoration_allows_later_bounded_slices() -> Result<()> {
    for packed in [false, true] {
        let fixture = recovery_fixture()?;
        let id = fixture.seed(&recovered(&fixture))?;
        let complete = if packed {
            compressed(&fixture)?
        } else {
            fixture.conversation.clone()
        };
        let mut first = complete.clone();
        first.messages.truncate(2);
        let mut last = complete.clone();
        last.messages.drain(..2);
        let before = fixture.rows(id)?;
        let metadata = fixture.metadata_columns(id)?;
        // Source preflight inspects every slice before persistence starts.
        // A suffix is compatible but cannot itself authorize replacement.
        assert!(
            fixture
                .storage
                .codex_canonical_preflight_refusal(&last)?
                .is_none()
        );
        assert!(
            fixture
                .storage
                .codex_sqlite_recovery_promotion_needed(&last)
                .is_err()
        );
        for batched in [false, true] {
            let error = fixture.ingest(&last, batched).unwrap_err();
            assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_some());
        }
        assert_eq!(fixture.rows(id)?, before);
        assert_eq!(fixture.metadata_columns(id)?, metadata);
        assert_eq!(fixture.ingest(&first, true)?.updated_indices, [0, 1]);
        let outcome = fixture.ingest(&last, true)?;
        assert_eq!(outcome.conversation_id, id);
        assert_eq!(outcome.inserted_indices, [2]);
        assert!(outcome.updated_indices.is_empty());
        assert_projection(&fixture, id, &complete)?;
    }
    Ok(())
}

#[test]
fn sqlite_recovery_restoration_moves_the_materialized_session_day() -> Result<()> {
    let fixture = recovery_fixture()?;
    let mut partial = recovered(&fixture);
    partial.started_at = Some(0);
    let id = fixture.seed(&partial)?;
    fixture.ingest(&fixture.conversation, true)?;
    let sessions: Vec<(i64, i64)> = fixture.storage.raw().query_map_collect(
        "SELECT day_id, session_count FROM token_daily_stats
         WHERE agent_slug = 'codex' AND source_id = 'local'
           AND model_family = 'unknown' AND session_count > 0 ORDER BY day_id",
        fparams![],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    let day = conversation_effective_started_at(&fixture.conversation)
        .map(FrankenStorage::day_id_from_millis)
        .context("fixture timestamp")?;
    assert_eq!(sessions, vec![(day, 1)]);
    assert_projection(&fixture, id, &fixture.conversation)?;
    Ok(())
}

#[test]
fn sqlite_recovery_restoration_requires_path_proof_and_first_slice() -> Result<()> {
    for case in ["wrong-rollout", "wrong-virtual", "no-proof"] {
        for batched in [false, true] {
            let fixture = recovery_fixture()?;
            let mut partial = recovered(&fixture);
            if case == "wrong-rollout" {
                partial.metadata_json["recovery"]["rollout_path"] =
                    serde_json::json!("/different/sessions/rollout-unrelated.jsonl");
            }
            let id = fixture.seed(&partial)?;
            if case == "wrong-virtual" {
                fixture.storage.raw().execute_compat(
                    "UPDATE conversations SET source_path = ?1 WHERE id = ?2",
                    fparams!["/different/unrelated.jsonl", id],
                )?;
            }
            let before = fixture.rows(id)?;
            let metadata = fixture.metadata_columns(id)?;
            let mut incoming = fixture.conversation.clone();
            if case == "no-proof" {
                incoming.metadata_json = serde_json::json!({});
            }
            let refusal = fixture
                .storage
                .codex_canonical_preflight_refusal(&incoming)?
                .with_context(|| format!("{case}: missing recovery restoration refusal"))?;
            assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::RecoveryRolloutRequired
            ));
            let error = fixture.ingest(&incoming, batched).unwrap_err();
            assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_some());
            assert_eq!(fixture.rows(id)?, before);
            assert_eq!(fixture.metadata_columns(id)?, metadata);
            assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn sqlite_recovery_restores_a_proved_compressed_rollout() -> Result<()> {
    for batched in [false, true] {
        let fixture = recovery_fixture()?;
        let id = fixture.seed(&recovered(&fixture))?;
        let incoming = compressed(&fixture)?;
        assert!(
            fixture
                .storage
                .codex_canonical_preflight_refusal(&incoming)?
                .is_none()
        );
        let outcome = fixture.ingest(&incoming, batched)?;
        assert_eq!(outcome.conversation_id, id);
        assert_eq!(outcome.updated_indices, [0, 1, 2]);
        assert_projection(&fixture, id, &incoming)?;
        assert!(fixture.metadata(id)?.get("partial").is_none());
        let replay = fixture.ingest(&incoming, batched)?;
        assert!(replay.inserted_indices.is_empty());
        assert!(replay.updated_indices.is_empty());
    }
    Ok(())
}

#[test]
fn sqlite_recovery_restoration_follows_a_native_rollout_into_the_archive() -> Result<()> {
    for packed in [false, true] {
        let fixture = recovery_fixture()?;
        let id = fixture.seed(&recovered(&fixture))?;
        let plain = &fixture.conversation.source_path;
        let archive = fixture._directory.path().join("archived_sessions");
        std::fs::create_dir_all(&archive)?;
        let mut archived = archive.join(plain.file_name().context("native rollout filename")?);
        if packed {
            let bytes = std::fs::read(plain)?;
            std::fs::rename(plain, plain.with_extension("retained"))?;
            archived = archived.with_extension("jsonl.zst");
            std::fs::write(&archived, zstd::bulk::compress(&bytes, 3)?)?;
        } else {
            std::fs::rename(plain, &archived)?;
        }
        let ctx = ScanContext::with_roots(
            fixture._directory.path().join("cass"),
            vec![ScanRoot::local(fixture._directory.path().to_path_buf())],
            None,
        );
        let scanned = crate::connectors::codex::CodexConnector::new()
            .with_sqlite_recovery(false)
            .scan(&ctx)?;
        assert_eq!(scanned.len(), 1);
        let incoming = crate::indexer::persist::map_to_internal(&scanned[0]);
        assert_eq!(incoming.source_path, archived);
        assert_eq!(incoming.external_id, fixture.conversation.external_id);
        assert!(
            fixture
                .storage
                .codex_canonical_preflight_refusal(&incoming)?
                .is_none()
        );
        let outcome = fixture.ingest(&incoming, true)?;
        assert_eq!(outcome.conversation_id, id);
        assert!(!outcome.conversation_inserted);
        assert_eq!(outcome.updated_indices, [0, 1, 2]);
        assert_projection(&fixture, id, &incoming)?;
        assert!(fixture.metadata(id)?.get("partial").is_none());
        let path: String = fixture.storage.raw().query_row_map(
            "SELECT source_path FROM conversations WHERE id = ?1",
            fparams![id],
            |row| row.get_typed(0),
        )?;
        assert_eq!(Path::new(&path), archived);
    }
    Ok(())
}

#[test]
fn sqlite_recovery_never_modifies_a_real_canonical_rollout() -> Result<()> {
    for mode in ["prefix", "legacy", "compressed-first"] {
        for batched in [false, true] {
            let fixture = recovery_fixture()?;
            let canonical = match mode {
                "legacy" => fixture.legacy(1),
                "compressed-first" => compressed(&fixture)?,
                _ => fixture.conversation.clone(),
            };
            let id = fixture.seed(&canonical)?;
            let before = fixture.rows(id)?;
            let metadata = fixture.metadata_columns(id)?;
            let mut partial = recovered(&fixture);
            // Sparse recovered positions must not obtain append authority
            // merely because old canonical rows have no receipt.
            partial.messages[0].idx = 10;
            partial.messages[1].idx = 11;
            let refusal = fixture
                .storage
                .codex_canonical_preflight_refusal(&partial)?
                .with_context(|| format!("{mode}: recovery replaced real history"))?;
            assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::RecoveryCannotReplaceRollout
            ));
            let error = fixture.ingest(&partial, batched).unwrap_err();
            assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_some());
            assert_eq!(fixture.rows(id)?, before);
            assert_eq!(fixture.metadata_columns(id)?, metadata);
            assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn sqlite_recovery_replay_requires_the_same_virtual_identity() -> Result<()> {
    for field in ["thread_id", "rollout_path", "history_db"] {
        let fixture = recovery_fixture()?;
        let partial = recovered(&fixture);
        let id = fixture.seed(&partial)?;
        let before = fixture.rows(id)?;
        let mut foreign = partial.clone();
        foreign.metadata_json["recovery"][field] = serde_json::json!("different");
        let refusal = fixture
            .storage
            .codex_canonical_preflight_refusal(&foreign)?
            .context("foreign recovery identity was accepted")?;
        assert!(matches!(
            refusal.reason,
            CodexCanonicalRefusalReason::RecoveryIdentityMismatch
        ));
        assert!(fixture.ingest(&foreign, true).is_err());
        assert_eq!(fixture.rows(id)?, before);
    }
    Ok(())
}

#[test]
fn sqlite_recovery_seed_and_restoration_in_one_batch_roll_back() -> Result<()> {
    for existing in [false, true] {
        let fixture = recovery_fixture()?;
        let partial = recovered(&fixture);
        let archived = if existing {
            let id = fixture.seed(&partial)?;
            Some((id, fixture.rows(id)?, fixture.metadata_columns(id)?))
        } else {
            None
        };
        let error = fixture
            .storage
            .insert_conversations_batched_with_analytics(
                &[
                    (fixture.agent, None, &partial),
                    (fixture.agent, None, &fixture.conversation),
                ],
                false,
            )
            .unwrap_err();
        let refusal = error
            .downcast_ref::<CodexCanonicalRefusal>()
            .context("mixed recovery batch lost its typed refusal")?;
        assert!(matches!(
            refusal.reason,
            CodexCanonicalRefusalReason::RecoveryBatchBoundaryRequired
        ));
        let count: i64 = fixture.storage.raw().query_row_map(
            "SELECT COUNT(*) FROM conversations",
            fparams![],
            |row| row.get_typed(0),
        )?;
        assert_eq!(count, i64::from(existing));
        if let Some((id, rows, metadata)) = archived {
            assert_eq!(fixture.rows(id)?, rows);
            assert_eq!(fixture.metadata_columns(id)?, metadata);
        }
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    }
    Ok(())
}

fn native_snapshot(fixture: &Fixture) -> Conversation {
    let mut conv = recovered(fixture);
    for (idx, message) in conv.messages.iter_mut().enumerate() {
        message.idx = idx as i64;
        message.role = MessageRole::User;
        message.author = None;
        message.created_at = Some(1_700_000_000_000);
        message.content = "identical words at the same instant".into();
        message.extra_json["type"] = serde_json::json!("userMessage");
        message.extra_json["turn_id"] = serde_json::json!(format!("turn-{idx}"));
        // The item ID alone is insufficient: distinct turns can reuse it.
        message.extra_json["item_id"] = serde_json::json!("shared-item-id");
        message.extra_json["rollout_ordinal"] = serde_json::json!(20);
        message.extra_json["source_rowid"] = serde_json::json!(idx as i64 + 1);
    }
    conv
}

fn ingest_snapshot(fixture: &Fixture, conv: &Conversation, batched: bool) -> Result<InsertOutcome> {
    if batched {
        fixture
            .storage
            .insert_conversations_batched_with_analytics(&[(fixture.agent, None, conv)], false)?
            .pop()
            .context("missing snapshot insert outcome")
    } else {
        fixture
            .storage
            .insert_conversation_tree_with_analytics(fixture.agent, None, conv, false)
    }
}

#[test]
fn sqlite_recovery_native_ids_preserve_distinct_identical_items() -> Result<()> {
    for batched in [false, true] {
        let fixture = recovery_fixture()?;
        let snapshot = native_snapshot(&fixture);
        let inserted = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert_eq!(inserted.inserted_indices, [0, 1]);
        let rows = fixture.storage.fetch_messages(inserted.conversation_id)?;
        assert_eq!(
            rows.len(),
            2,
            "distinct native tuples must not be content-deduplicated"
        );
        assert_ne!(rows[0].id, rows[1].id);
        assert_eq!(rows[0].content, rows[1].content);
        assert_eq!(rows[0].created_at, rows[1].created_at);
        assert_eq!(rows[0].extra_json["turn_id"], "turn-0");
        assert_eq!(rows[1].extra_json["turn_id"], "turn-1");
        assert!(
            !fixture
                .storage
                .snapshot_message_revisions_needed(&snapshot)?
        );
        let replay = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert!(replay.inserted_indices.is_empty() && replay.updated_indices.is_empty());
        assert_eq!(
            fixture.rows(inserted.conversation_id)?,
            serde_json::to_value(&rows)?
        );
    }
    Ok(())
}

#[test]
fn sqlite_recovery_native_item_revisions_keep_rows_timestamps_and_analytics() -> Result<()> {
    for batched in [false, true] {
        let fixture = recovery_fixture()?;
        let mut snapshot = native_snapshot(&fixture);
        let first = ingest_snapshot(&fixture, &snapshot, batched)?;
        let before = fixture.storage.fetch_messages(first.conversation_id)?;
        snapshot.messages[1].content = "revised projected text with a completed answer".into();
        snapshot.messages[1].created_at = Some(1_800_000_000_000);
        assert!(
            fixture
                .storage
                .snapshot_message_revisions_needed(&snapshot)?
        );
        let revised = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert_eq!(revised.conversation_id, first.conversation_id);
        assert!(revised.inserted_indices.is_empty());
        assert_eq!(revised.updated_indices, [1]);
        let after = fixture.storage.fetch_messages(first.conversation_id)?;
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].id, before[1].id);
        assert_eq!(after[1].created_at, before[1].created_at);
        assert_eq!(after[1].content, snapshot.messages[1].content);
        assert_eq!(after[0].id, before[0].id);
        let message_id = after[1].id.context("revised row ID")?;
        for table in ["token_usage", "message_metrics"] {
            let chars: i64 = fixture.storage.raw().query_row_map(
                &format!("SELECT content_chars FROM {table} WHERE message_id = ?1"),
                fparams![message_id],
                |row| row.get_typed(0),
            )?;
            assert_eq!(chars, snapshot.messages[1].content.len() as i64, "{table}");
        }
        assert!(
            !fixture
                .storage
                .snapshot_message_revisions_needed(&snapshot)?
        );
        let replay = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert!(replay.inserted_indices.is_empty() && replay.updated_indices.is_empty());
    }
    Ok(())
}

#[test]
fn sqlite_recovery_native_order_inserts_before_archived_and_retains_missing_items() -> Result<()> {
    for batched in [false, true] {
        let fixture = recovery_fixture()?;
        let mut snapshot = native_snapshot(&fixture);
        let first = ingest_snapshot(&fixture, &snapshot, batched)?;
        let before = fixture.storage.fetch_messages(first.conversation_id)?;
        let retained = snapshot.messages[0].clone();
        let mut earlier = retained.clone();
        earlier.extra_json["turn_id"] = serde_json::json!("turn-earlier");
        earlier.extra_json["rollout_ordinal"] = serde_json::json!(10);
        earlier.extra_json["source_rowid"] = serde_json::json!(3);
        earlier.content = "newly available earlier item".into();
        // Omit the first archived native item and send a deliberately unsorted
        // packet. Ordering comes from SQLite coordinates, not packet positions.
        snapshot.messages = vec![snapshot.messages[1].clone(), earlier];
        assert!(
            fixture
                .storage
                .snapshot_message_revisions_needed(&snapshot)?
        );
        let restored = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert_eq!(restored.inserted_indices, [0]);
        assert_eq!(restored.updated_indices, [1, 2]);
        let after = fixture.storage.fetch_messages(first.conversation_id)?;
        assert_eq!(after.len(), 3);
        assert_eq!(after[0].extra_json["turn_id"], "turn-earlier");
        assert_eq!(after[1].id, before[0].id, "omitted item remains archived");
        assert_eq!(after[2].id, before[1].id);
        assert_eq!(
            after.iter().map(|message| message.idx).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(
            !fixture
                .storage
                .snapshot_message_revisions_needed(&snapshot)?
        );
        snapshot.messages = vec![retained];
        let replay = ingest_snapshot(&fixture, &snapshot, batched)?;
        assert!(replay.inserted_indices.is_empty() && replay.updated_indices.is_empty());
        assert_eq!(
            fixture.rows(first.conversation_id)?,
            serde_json::to_value(&after)?
        );
    }
    Ok(())
}

#[test]
fn sqlite_recovery_native_conflicts_refuse_before_mutating_canonical_rows() -> Result<()> {
    for case in ["role", "thread", "duplicate", "missing-order"] {
        let fixture = recovery_fixture()?;
        let snapshot = native_snapshot(&fixture);
        let first = ingest_snapshot(&fixture, &snapshot, true)?;
        let before = fixture.rows(first.conversation_id)?;
        let mut invalid = snapshot;
        match case {
            "role" => {
                invalid.messages[0].role = MessageRole::Agent;
                invalid.messages[0].extra_json["type"] = serde_json::json!("agentMessage");
            }
            "thread" => invalid.messages[0].extra_json["thread_id"] = serde_json::json!("foreign"),
            "duplicate" => invalid.messages.push(invalid.messages[0].clone()),
            _ => invalid.messages[0].extra_json["source_rowid"] = serde_json::Value::Null,
        }
        assert!(
            fixture
                .storage
                .snapshot_message_revisions_needed(&invalid)
                .is_err(),
            "{case}"
        );
        for batched in [false, true] {
            assert!(
                ingest_snapshot(&fixture, &invalid, batched).is_err(),
                "{case}"
            );
            assert_eq!(fixture.rows(first.conversation_id)?, before, "{case}");
        }
    }
    Ok(())
}
