//! Canonical semantic replay without retaining whole conversation histories.
//!
//! Parents/envelopes are paged separately from message bodies. Only a bounded
//! message page and one message's canonical packet/passages are retained here.
//! Consumer-owned outputs, large metadata, engine scratch and one oversized
//! message are not bounded by the content budget. Callers still own archive
//! snapshot/maintenance leases; this read-only visitor does not publish or mark
//! coverage durable. All SQL has returned before arbitrary consumer code runs.

use super::engine;
use crate::franken_sync::{
    Connection, SqliteValue,
    compat::{ConnectionExt, OptionalExtension, ParamValue, RowExt},
};
use crate::model::conversation_packet::{ConversationPacket, ConversationPacketProvenance};
use crate::model::types::{Conversation, Message};
use crate::search::tantivy::{
    normalized_index_origin_host, normalized_index_origin_kind, normalized_index_source_id,
};
use crate::storage::sqlite::FrankenStorage;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, btree_map::Entry};
use std::path::PathBuf;

mod pages;
mod progress;
mod selected;

#[cfg(test)]
pub(crate) use progress::packet_embedding_inputs_from_storage_with_progress;
pub(super) use progress::visit_packet_embedding_inputs_from_storage_with_progress;
#[cfg(test)]
pub(crate) use selected::packet_embedding_inputs_from_storage_since;
pub(crate) use selected::{
    SemanticDeltaSelection, SemanticDeltaSelectionLimits,
    packet_embedding_inputs_from_storage_for_message_ids,
    packet_embedding_inputs_from_storage_since_bounded,
};

const PARENT_PAGE_SIZE: usize = 64;

const ENVELOPE_SQL: &str = "SELECT id, agent_id, workspace_id, external_id, title, source_path,
            started_at, ended_at, source_id, origin_host
     FROM conversations WHERE id = ?1";
const ENVELOPE_AGENT_SQL: &str = "SELECT slug FROM agents WHERE id = ?1";
const ENVELOPE_WORKSPACE_SQL: &str = "SELECT path FROM workspaces WHERE id = ?1";

pub(super) struct Envelope {
    pub(super) conversation: Conversation,
    pub(super) context: engine::SemanticPacketContext,
    pub(super) provenance: ConversationPacketProvenance,
}

impl Envelope {
    fn project(&self, message: Message) -> Result<Vec<engine::EmbeddingInput>> {
        let mut conversation = self.conversation.clone();
        conversation.messages.push(message);
        let packet =
            ConversationPacket::from_canonical_replay_owned(conversation, self.provenance.clone());
        engine::semantic_inputs_from_packets(
            std::slice::from_ref(&packet),
            std::slice::from_ref(&self.context),
        )
    }
}

fn cached_envelope_text(
    connection: &Connection,
    sql: &str,
    id: Option<i64>,
    cache: &mut BTreeMap<i64, Option<String>>,
) -> Result<Option<String>> {
    let Some(id) = id else {
        return Ok(None);
    };
    match cache.entry(id) {
        Entry::Occupied(entry) => Ok(entry.get().clone()),
        Entry::Vacant(entry) => {
            let value = connection
                .query_row_map(sql, &[ParamValue::from(id)], |row| row.get_typed(0))
                .optional()?
                .flatten();
            Ok(entry.insert(value).clone())
        }
    }
}

pub(super) fn envelopes(storage: &FrankenStorage, ids: &[i64]) -> Result<Vec<Envelope>> {
    ensure!(
        ids.windows(2).all(|pair| pair[0] < pair[1]),
        "canonical parents changed while loading semantic replay envelopes"
    );
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    // FrankenSQLite's generic two-LEFT-JOIN evaluator materializes every parent
    // before applying the ID filter. Point reads keep hydration scoped to this
    // admitted page, including when old parents have very large metadata.
    // The former single SELECT also observed one metadata snapshot: retain that
    // guarantee across parent/dimension reads without releasing a caller's lease.
    let snapshot = progress::ReadSnapshot::begin(storage.raw())?;
    let mut agents = BTreeMap::new();
    let mut workspaces = BTreeMap::new();
    let mut rows = Vec::with_capacity(ids.len());
    for &id in ids {
        let (mut envelope, agent_id, workspace_id) = storage
            .raw()
            .query_row_map(ENVELOPE_SQL, &[ParamValue::from(id)], |row| {
                let conversation_id: i64 = row.get_typed(0)?;
                let agent_id: Option<i64> = row.get_typed(1)?;
                let workspace_id: Option<i64> = row.get_typed(2)?;
                let source_id: Option<String> = row.get_typed(8)?;
                let origin_host: Option<String> = row.get_typed(9)?;
                let source_id =
                    normalized_index_source_id(source_id.as_deref(), None, origin_host.as_deref());
                let provenance = ConversationPacketProvenance {
                    origin_kind: normalized_index_origin_kind(&source_id, None),
                    origin_host: normalized_index_origin_host(origin_host.as_deref()),
                    source_id,
                };
                Ok((
                    Envelope {
                        context: engine::SemanticPacketContext {
                            conversation_id,
                            agent_id: engine::saturating_u32_from_i64(agent_id.unwrap_or(0)),
                            workspace_id: engine::saturating_u32_from_i64(
                                workspace_id.unwrap_or(0),
                            ),
                        },
                        conversation: Conversation {
                            id: Some(conversation_id),
                            agent_slug: String::new(),
                            workspace: None,
                            external_id: row.get_typed(3)?,
                            title: row.get_typed(4)?,
                            source_path: PathBuf::from(row.get_typed::<String>(5)?),
                            started_at: row.get_typed(6)?,
                            ended_at: row.get_typed(7)?,
                            approx_tokens: None,
                            metadata_json: serde_json::Value::Null,
                            messages: Vec::new(),
                            source_id: provenance.source_id.clone(),
                            origin_host: provenance.origin_host.clone(),
                        },
                        provenance,
                    },
                    agent_id,
                    workspace_id,
                ))
            })
            .optional()
            .context("read canonical semantic replay envelope")?
            .context("canonical parents changed while loading semantic replay envelopes")?;
        envelope.conversation.agent_slug =
            cached_envelope_text(storage.raw(), ENVELOPE_AGENT_SQL, agent_id, &mut agents)
                .context("read canonical semantic replay agent")?
                .unwrap_or_else(|| "unknown".into());
        envelope.conversation.workspace = cached_envelope_text(
            storage.raw(),
            ENVELOPE_WORKSPACE_SQL,
            workspace_id,
            &mut workspaces,
        )
        .context("read canonical semantic replay workspace")?
        .map(PathBuf::from);
        rows.push(envelope);
    }
    ensure!(
        rows.len() == ids.len()
            && rows
                .iter()
                .zip(ids)
                .all(|(row, id)| row.context.conversation_id == *id),
        "canonical parents changed while loading semantic replay envelopes"
    );
    snapshot.release()?;
    Ok(rows)
}

pub(super) fn unique_conversation_index(storage: &FrankenStorage) -> bool {
    pages::unique_conversation_index(storage.raw())
}

pub(super) fn visit_packet_embedding_inputs_for_envelope<F, C>(
    storage: &FrankenStorage,
    envelope: &Envelope,
    indexed: &mut bool,
    mut consume: F,
    mut check_cancelled: C,
) -> Result<()>
where
    F: FnMut(engine::EmbeddingInput) -> Result<()>,
    C: FnMut() -> Result<()>,
{
    check_cancelled()?;
    pages::messages_with_indexed(
        storage.raw(),
        envelope.context.conversation_id,
        indexed,
        &mut |message: Message| {
            check_cancelled()?;
            for input in envelope.project(message)? {
                check_cancelled()?;
                consume(input)?;
                check_cancelled()?;
            }
            check_cancelled()
        },
    )?;
    check_cancelled()
}

/// Stream one canonical conversation through the same bounded body pager used
/// by full replay. No conversation-sized body vector is retained here, and a
/// cancellation check runs before/after every decoded message and emitted input.
pub(crate) fn visit_packet_embedding_inputs_for_conversation<F, C>(
    storage: &FrankenStorage,
    conversation_id: i64,
    consume: F,
    mut check_cancelled: C,
) -> Result<()>
where
    F: FnMut(engine::EmbeddingInput) -> Result<()>,
    C: FnMut() -> Result<()>,
{
    check_cancelled()?;
    let mut rows = envelopes(storage, &[conversation_id])?;
    let envelope = rows
        .pop()
        .context("canonical semantic replay parent disappeared")?;
    ensure!(
        rows.is_empty(),
        "single-parent semantic replay returned extra envelopes"
    );
    let mut indexed = pages::unique_conversation_index(storage.raw());
    visit_packet_embedding_inputs_for_envelope(
        storage,
        &envelope,
        &mut indexed,
        consume,
        check_cancelled,
    )
}

/// Existing reconciliation entry point. Explicit facade re-export replaces the
/// conversation-sized engine visitor without changing its signature. Set
/// CASS_SEMANTIC_STREAM_REPLAY=0 for the retained legacy path when diagnosing
/// a native-engine regression. No optimization is allowed to truncate content.
pub(crate) fn visit_packet_embedding_inputs_from_storage<F>(
    storage: &FrankenStorage,
    consume: F,
) -> Result<()>
where
    F: FnMut(engine::EmbeddingInput) -> Result<()>,
{
    if matches!(
        dotenvy::var("CASS_SEMANTIC_STREAM_REPLAY").as_deref(),
        Ok("0")
    ) {
        return engine::visit_packet_embedding_inputs_from_storage(storage, consume);
    }
    visit(storage, consume, || Ok(()))
}

fn visit(
    storage: &FrankenStorage,
    mut consume: impl FnMut(engine::EmbeddingInput) -> Result<()>,
    mut check_cancelled: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut cursor = None;
    let mut indexed = pages::unique_conversation_index(storage.raw());
    loop {
        check_cancelled()?;
        let (sql, params) = match cursor {
            None => (
                "SELECT id FROM conversations ORDER BY id ASC LIMIT ?1",
                vec![SqliteValue::from(PARENT_PAGE_SIZE as i64)],
            ),
            Some(id) => (
                "SELECT id FROM conversations WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
                vec![
                    SqliteValue::from(id),
                    SqliteValue::from(PARENT_PAGE_SIZE as i64),
                ],
            ),
        };
        let mut ids = Vec::with_capacity(PARENT_PAGE_SIZE);
        storage
            .raw()
            .query_with_params_for_each(sql, &params, |row| {
                ids.push(row.get_typed::<i64>(0)?);
                Ok(())
            })
            .context("page canonical semantic replay parents")?;
        if ids.is_empty() {
            return check_cancelled();
        }
        ensure!(
            ids.windows(2).all(|pair| pair[0] < pair[1])
                && cursor.is_none_or(|previous| ids[0] > previous),
            "canonical semantic replay parent page did not advance"
        );
        check_cancelled()?;
        for envelope in envelopes(storage, &ids)? {
            check_cancelled()?;
            visit_packet_embedding_inputs_for_envelope(
                storage,
                &envelope,
                &mut indexed,
                &mut consume,
                &mut check_cancelled,
            )?;
            check_cancelled()?;
        }
        cursor = ids.last().copied();
        if ids.len() < PARENT_PAGE_SIZE {
            return check_cancelled();
        }
    }
}

#[cfg(test)]
mod tests;
