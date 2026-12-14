//! Replace an explicitly recovered SQLite projection when its real rollout
//! returns. Recovery and rollout share the ordinary source-scoped external ID;
//! neither a native thread UUID nor a source-path lookup establishes identity.
use super::*;

fn recovered(metadata: &serde_json::Value) -> bool {
    crate::connectors::codex::is_sqlite_recovery(metadata)
}

pub(super) fn snapshot(conv: &Conversation) -> bool {
    conv.agent_slug == "codex" && recovered(&conv.metadata_json)
}

/// Validate a snapshot's own identity even on its first canonical import.
fn snapshot_thread_id(conv: &Conversation) -> Result<&str> {
    let recovery = &conv.metadata_json["recovery"];
    let thread = recovery["thread_id"]
        .as_str()
        .context("Codex recovery snapshot requires its native thread ID")?;
    let history = recovery["history_db"]
        .as_str()
        .context("Codex recovery snapshot requires its history database")?;
    let mut parts = Path::new(thread).components();
    anyhow::ensure!(
        conv.external_id.as_deref().is_some_and(|id| !id.is_empty())
            && matches!(parts.next(), Some(std::path::Component::Normal(_)))
            && parts.next().is_none()
            && conv.metadata_json["session_id"].as_str() == Some(thread)
            && Path::new(history).join(thread) == conv.source_path
            && recovery["rollout_path"]
                .as_str()
                .is_some_and(|path| !path.is_empty()),
        "Codex recovery snapshot disagrees with its virtual source identity"
    );
    Ok(thread)
}

type NativeItemKey = (String, String, String);

fn native_item_key(message: &Message, thread: &str) -> Result<NativeItemKey> {
    let extra = &message.extra_json;
    let native_thread = extra["thread_id"]
        .as_str()
        .context("Codex recovered message requires its native thread ID")?;
    let turn = extra["turn_id"]
        .as_str()
        .context("Codex recovered message requires its native turn ID")?;
    let item = extra["item_id"]
        .as_str()
        .context("Codex recovered message requires its native item ID")?;
    anyhow::ensure!(
        native_thread == thread
            && extra["partial"] == true
            && matches!(
                (&message.role, extra["type"].as_str()),
                (MessageRole::User, Some("userMessage"))
                    | (MessageRole::Agent, Some("agentMessage"))
            ),
        "Codex recovered message disagrees with its thread or item type"
    );
    Ok((native_thread.to_owned(), turn.to_owned(), item.to_owned()))
}

fn native_item_order(message: &Message) -> Result<(i64, i64)> {
    Ok((
        message.extra_json["rollout_ordinal"]
            .as_i64()
            .context("Codex recovered message requires its rollout ordinal")?,
        message.extra_json["source_rowid"]
            .as_i64()
            .context("Codex recovered message requires its source row ID")?,
    ))
}

/// Projected items are mutable snapshots. Native tuples bind rows; source
/// ordinals and row IDs order them. Missing items remain archived, and edits
/// preserve the first archived timestamp and the existing canonical row ID.
pub(super) fn plan_snapshot(
    existing: &[Message],
    conv: &Conversation,
) -> Result<Option<Vec<Message>>> {
    if !snapshot(conv) {
        return Ok(None);
    }
    let thread = snapshot_thread_id(conv)?;
    let mut messages = existing.to_vec();
    let mut native = HashMap::new();
    for (position, message) in messages.iter().enumerate() {
        anyhow::ensure!(
            message.idx >= 0,
            "Codex recovered message has a negative position"
        );
        let key = native_item_key(message, thread)?;
        native_item_order(message)?;
        anyhow::ensure!(
            native.insert(key, position).is_none(),
            "Codex recovered canonical history contains duplicate native item IDs"
        );
    }
    let mut packet = HashSet::new();
    for incoming in &conv.messages {
        let key = native_item_key(incoming, thread)?;
        native_item_order(incoming)?;
        anyhow::ensure!(
            packet.insert(key.clone()),
            "Codex recovered snapshot contains duplicate native item IDs"
        );
        let mut replacement = incoming.clone();
        if let Some(&position) = native.get(&key) {
            let old = &messages[position];
            anyhow::ensure!(
                old.role == incoming.role && old.author == incoming.author,
                "Codex recovered native item changed immutable role or author"
            );
            replacement.id = old.id;
            replacement.created_at = old.created_at;
            messages[position] = replacement;
        } else {
            replacement.id = None;
            native.insert(key, messages.len());
            messages.push(replacement);
        }
    }
    let mut ordered = messages
        .into_iter()
        .map(|message| {
            Ok((
                native_item_order(&message)?,
                native_item_key(&message, thread)?,
                message,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    ordered.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut messages = Vec::with_capacity(ordered.len());
    for (idx, (_, _, mut message)) in ordered.into_iter().enumerate() {
        message.idx = i64::try_from(idx).context("Codex recovered canonical position exhausted")?;
        messages.push(message);
    }
    Ok(Some(messages))
}

/// Run before the native writer can change positions, content or snippets.
pub(super) fn validate_snapshot_identity(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
) -> Result<()> {
    if snapshot(conv) {
        snapshot_thread_id(conv)?;
        franken_check_source_canonical_identity(
            tx,
            id,
            conv,
            crate::connectors::codex::StablePrefixProvider::Codex,
        )?;
        let metadata = franken_source_integrity_metadata(tx, id)?;
        validate_recovered_packet(tx, id, conv, &metadata)?;
    }
    Ok(())
}

/// A partial projection may only replay its own virtual source. A real
/// canonical rollout retains precedence even when it was imported before
/// prefix receipts, or was compressed on its first import.
pub(super) fn validate_recovered_packet(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
    metadata: &serde_json::Value,
) -> Result<()> {
    if conv.agent_slug != "codex" || !recovered(&conv.metadata_json) {
        return Ok(());
    }
    let refused = |reason| {
        CodexCanonicalRefusal::new(
            crate::connectors::codex::StablePrefixProvider::Codex,
            conv,
            id,
            reason,
        )
    };
    if !recovered(metadata) {
        return Err(refused(CodexCanonicalRefusalReason::RecoveryCannotReplaceRollout).into());
    }
    let previous = &metadata["recovery"];
    let incoming = &conv.metadata_json["recovery"];
    let stored_path: Option<String> = tx.query_row_map(
        "SELECT source_path FROM conversations WHERE id = ?1",
        fparams![id],
        |row| row.get_typed(0),
    )?;
    let thread = incoming["thread_id"].as_str();
    let history = incoming["history_db"].as_str();
    let virtual_source = thread.zip(history).is_some_and(|(thread, history)| {
        let mut parts = Path::new(thread).components();
        matches!(parts.next(), Some(std::path::Component::Normal(_)))
            && parts.next().is_none()
            && Path::new(history).join(thread) == conv.source_path
    });
    if !virtual_source
        || stored_path.as_deref().map(Path::new) != Some(conv.source_path.as_path())
        || thread.is_none()
        || thread != previous["thread_id"].as_str()
        || thread != metadata["session_id"].as_str()
        || thread != conv.metadata_json["session_id"].as_str()
        || history != previous["history_db"].as_str()
        || incoming["rollout_path"].as_str().is_none_or(str::is_empty)
        || incoming["rollout_path"].as_str().map(Path::new)
            != previous["rollout_path"].as_str().map(Path::new)
    {
        return Err(refused(CodexCanonicalRefusalReason::RecoveryIdentityMismatch).into());
    }
    Ok(())
}

/// Writer admission must begin at zero. Later bounded slices use the ordinary
/// rollout protocol after the first transaction replaces the partial metadata.
pub(super) fn admit(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
    metadata: &serde_json::Value,
) -> Result<bool> {
    admit_slice(tx, id, conv, metadata, true)
}

/// Full-source read preflight probes all bounded slices before any writes.
/// A valid suffix has no known conflict, but never authorizes replacement.
pub(super) fn preflight(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
    metadata: &serde_json::Value,
) -> Result<bool> {
    admit_slice(tx, id, conv, metadata, false)
}

fn admit_slice(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
    metadata: &serde_json::Value,
    require_first_slice: bool,
) -> Result<bool> {
    let receipt = source_prefix_receipt(conv)?;
    validate_recovered_packet(tx, id, conv, metadata)?;
    if conv.agent_slug != "codex"
        || conv.external_id.as_deref().is_none_or(str::is_empty)
        || !recovered(metadata)
        || recovered(&conv.metadata_json)
    {
        return Ok(false);
    }
    let refused = || {
        CodexCanonicalRefusal::new(
            crate::connectors::codex::StablePrefixProvider::Codex,
            conv,
            id,
            CodexCanonicalRefusalReason::RecoveryRolloutRequired,
        )
    };
    let recovery = &metadata["recovery"];
    let plain = recovery["rollout_path"].as_str().ok_or_else(refused)?;
    let plain = Path::new(plain);
    let matches_path =
        crate::connectors::codex::sqlite_recovery_rollout_matches(metadata, &conv.source_path);
    let thread_id = recovery["thread_id"].as_str().ok_or_else(refused)?;
    let history = recovery["history_db"].as_str().ok_or_else(refused)?;
    let stored_path: Option<String> = tx.query_row_map(
        "SELECT source_path FROM conversations WHERE id = ?1",
        fparams![id],
        |row| row.get_typed(0),
    )?;
    let mut components = Path::new(thread_id).components();
    if !matches_path
        || plain.extension().is_none_or(|ext| ext != "jsonl")
        || metadata["session_id"].as_str() != Some(thread_id)
        || !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
        || stored_path.as_deref().map(Path::new)
            != Some(Path::new(history).join(thread_id).as_path())
    {
        return Err(refused().into());
    }
    let count = if let Some(receipt) = receipt {
        receipt.message_count
    } else if let Some(count) = crate::connectors::codex::compressed_rollout_message_count(
        &conv.metadata_json,
        &conv.source_path,
    )? {
        count
    } else {
        return Err(refused().into());
    };
    let Some(first) = conv
        .messages
        .first()
        .and_then(|message| usize::try_from(message.idx).ok())
    else {
        return Err(refused().into());
    };
    if (require_first_slice && first != 0)
        || first
            .checked_add(conv.messages.len())
            .is_none_or(|end| end > count)
        || !conv
            .messages
            .iter()
            .enumerate()
            .all(|(idx, message)| usize::try_from(message.idx).ok() == Some(first + idx))
    {
        return Err(refused().into());
    }
    Ok(true)
}

pub(super) fn promote(
    storage: &FrankenStorage,
    tx: &FrankenTransaction<'_>,
    agent_id: i64,
    workspace_id: Option<i64>,
    conv: &Conversation,
    defer_lexical_updates: bool,
    previously_written_in_batch: bool,
) -> Result<Option<i64>> {
    if conv.agent_slug != "codex" || conv.external_id.as_deref().is_none_or(str::is_empty) {
        return Ok(None);
    }
    let Some(id) = franken_find_existing_conversation_by_key(
        tx,
        &conversation_merge_key(agent_id, conv),
        Some(conv),
    )?
    else {
        return Ok(None);
    };
    franken_check_source_canonical_identity(
        tx,
        id,
        conv,
        crate::connectors::codex::StablePrefixProvider::Codex,
    )?;
    let metadata = franken_source_integrity_metadata(tx, id)?;
    if !admit(tx, id, conv, &metadata)? {
        return Ok(None);
    }
    if previously_written_in_batch {
        // Earlier messages may still be buffered for FTS and analytics. A
        // SQL-only cleanup cannot remove those buffers. Refuse the whole
        // transaction rather than publish a mixture of the two projections.
        return Err(CodexCanonicalRefusal::new(
            crate::connectors::codex::StablePrefixProvider::Codex,
            conv,
            id,
            CodexCanonicalRefusalReason::RecoveryBatchBoundaryRequired,
        )
        .into());
    }
    let mut metadata = conv.metadata_json.clone();
    // Both plain and compressed restorations must retain exact overlap
    // checks. A later SQLite projection cannot downgrade a real rollout.
    set_source_prefix_requirement(
        &mut metadata,
        crate::connectors::codex::StablePrefixProvider::Codex,
    )?;
    let (json, binary) = franken_metadata_insert_payload(&metadata)?;
    ensure_source_prefix_metadata_budget(json.as_deref(), binary.as_deref())?;
    subtract_recovered_session(tx, id, conv)?;
    franken_clear_conversation_for_resegmentation(storage, tx, id, conv, defer_lexical_updates)?;
    let updated = tx.execute_compat(
        "UPDATE conversations SET source_path = ?1, title = ?2, workspace_id = ?3,
             started_at = ?4, ended_at = ?5, approx_tokens = ?6, origin_host = ?7,
             metadata_json = ?8, metadata_bin = ?9 WHERE id = ?10",
        fparams![
            path_to_string(&conv.source_path),
            conv.title.as_deref(),
            workspace_id,
            conv.started_at,
            conv.ended_at,
            conv.approx_tokens,
            conv.origin_host.as_deref(),
            json.as_deref(),
            binary.as_deref(),
            id
        ],
    )?;
    anyhow::ensure!(updated == 1, "Codex SQLite recovery target disappeared");
    tx.execute_compat(
        "UPDATE conversation_external_tail_lookup SET ended_at = ?1
         WHERE conversation_id = ?2",
        fparams![conv.ended_at, id],
    )?;
    Ok(Some(id))
}

/// The recovered projection has no provider model/usage metadata, and its session day
/// can differ from the restored rollout's day. Remove its materialized session
/// contribution before the writer records the restored session once. Message
/// rollups are handled by the shared resegmentation cleanup.
fn subtract_recovered_session(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
) -> Result<()> {
    let (started_at, materialized): (Option<i64>, i64) = tx.query_row_map(
        "SELECT COALESCE(c.started_at,
             (SELECT MIN(created_at) FROM messages WHERE conversation_id = c.id)),
             EXISTS(SELECT 1 FROM token_usage WHERE conversation_id = c.id)
         FROM conversations c WHERE c.id = ?1",
        fparams![id],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    if materialized == 0 {
        return Ok(());
    }
    let day = started_at
        .map(FrankenStorage::day_id_from_millis)
        .unwrap_or(0);
    let mut session = TokenStatsAggregator::new();
    session.record_session(&conv.agent_slug, &conv.source_id, day, "unknown");
    for (day, agent, source, model, _) in session.expand() {
        tx.execute_compat(
            "UPDATE token_daily_stats SET session_count = session_count - 1
             WHERE day_id = ?1 AND agent_slug = ?2 AND source_id = ?3
               AND model_family = ?4 AND session_count > 0",
            fparams![day, agent.as_str(), source.as_str(), model.as_str()],
        )?;
    }
    Ok(())
}
