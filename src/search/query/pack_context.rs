//! Bounded canonical follow-ups for answer packs.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use super::{
    FieldMask, MatchType, RankedMessageHydrationCandidate, SearchClient, SearchFilters, SearchHit,
    SearchReadTransaction, project_hit_content, protect_hit_text, semantic_message_id_from_db,
};
use crate::franken_sync::compat::{ParamValue, RowExt};

const MAX_CONTEXT_ANCHORS: usize = 32;
const FOLLOWING_MESSAGE_WINDOW: usize = 8;
const MAX_CONTEXT_BODY_BYTES: i64 = 128 * 1024;
const MAX_CONTEXT_HYDRATED_BYTES: i64 = 512 * 1024;

#[derive(Debug)]
pub(crate) struct PackAnswerContext {
    pub hit: SearchHit,
    pub role: String,
    pub anchor_message_index: usize,
    pub anchor_content_hash: u64,
}

struct ContextRow {
    message_id: u64,
    index: i64,
    role: Option<String>,
    content_bytes: i64,
}

pub(crate) struct PackSearchHits {
    pub hits: Vec<SearchHit>,
    pub context: Result<Vec<PackAnswerContext>>,
}

impl SearchClient {
    /// Search with original bodies for exact verification only. A protected
    /// display and a whitespace-normalized hash cannot prove byte identity.
    /// Protect all ranked hits even if the optional context reader fails.
    pub(crate) fn search_pack_hits<E>(
        &self,
        filters: &SearchFilters,
        search: impl FnOnce(FieldMask) -> Result<Vec<SearchHit>, E>,
    ) -> Result<PackSearchHits, E> {
        let mut hits = search(FieldMask::VERIFY_PACK)?;
        let context = self.pack_answer_context(&hits, filters);
        for hit in &mut hits {
            protect_hit_text(hit, FieldMask::FULL);
        }
        Ok(PackSearchHits { hits, context })
    }

    /// Load a bounded following turn for each admitted user message.
    /// This supplies context, not additional text-search matches: callers
    /// must not attach lexical/semantic scores or search ranks to these rows.
    ///
    /// Exact anchor identity and content are rechecked in the same read
    /// transaction as follow-up hydration. A stale index row, a shared provider
    /// pathname, or a reused message ordinal cannot attach another session's
    /// answer. Every result also passes the original search filters and carries
    /// the verified prompt identity, rather than assuming adjacent ordinals.
    pub(super) fn pack_answer_context(
        &self,
        anchors: &[SearchHit],
        filters: &SearchFilters,
    ) -> Result<Vec<PackAnswerContext>> {
        let privacy = self.lexical_admission_snapshot()?;
        let outcome = (|| {
            if anchors.is_empty() {
                return Ok(Vec::new());
            }
            let guard = self.sqlite_guard()?;
            let Some(connection) = guard.as_ref() else {
                return Ok(Vec::new());
            };
            let mut snapshot = SearchReadTransaction::begin(connection)?;
            let mut seen_anchors = HashSet::new();
            let mut seen_messages = HashSet::new();
            let mut context = Vec::new();
            let mut remaining_bytes = MAX_CONTEXT_HYDRATED_BYTES;

            for anchor in anchors.iter().take(MAX_CONTEXT_ANCHORS) {
                let Some(conversation_id) = anchor.conversation_id else {
                    continue;
                };
                let Some(anchor_message_index) = anchor.line_number.filter(|line| *line > 0) else {
                    continue;
                };
                let Ok(index) = i64::try_from(anchor_message_index - 1) else {
                    continue;
                };
                if anchor.content.is_empty()
                    || anchor.content.len() > MAX_CONTEXT_BODY_BYTES as usize
                    || anchor.content.len() as i64 > remaining_bytes
                    || seen_anchors.contains(&(conversation_id, index))
                    || !Self::sqlite_fts5_hit_matches_filters(anchor, filters)
                {
                    continue;
                }

                // Read metadata before bodies so an oversized tool result
                // cannot materialize unbounded context. Retain oversized user
                // rows here: they still terminate the originating turn.
                let rows: Vec<ContextRow> = snapshot.query_map_collect(
                    "SELECT id, idx,
                            CASE WHEN typeof(role) = 'text' AND length(CAST(role AS BLOB)) <= 128
                                 THEN role ELSE NULL END,
                            COALESCE(length(CAST(content AS BLOB)), 0)
                     FROM messages INDEXED BY sqlite_autoindex_messages_1
                     WHERE conversation_id = ? AND idx >= ?
                     ORDER BY idx LIMIT ?",
                    &[
                        ParamValue::from(conversation_id),
                        ParamValue::from(index),
                        ParamValue::from((FOLLOWING_MESSAGE_WINDOW + 1) as i64),
                    ],
                    |row| {
                        Ok(ContextRow {
                            message_id: semantic_message_id_from_db(row.get_typed(0)?)?,
                            index: row.get_typed(1)?,
                            role: row.get_typed(2)?,
                            content_bytes: row.get_typed(3)?,
                        })
                    },
                )?;
                let Some(first) = rows.first().filter(|row| {
                    row.index == index
                        && (0..=MAX_CONTEXT_BODY_BYTES).contains(&row.content_bytes)
                        && row.content_bytes <= remaining_bytes
                        && row
                            .role
                            .as_deref()
                            .is_some_and(|role| role.trim().eq_ignore_ascii_case("user"))
                }) else {
                    continue;
                };
                let anchor_message_id = first.message_id;
                let mut wanted = Vec::with_capacity(rows.len());
                let mut roles = HashMap::new();
                let mut latest_assistant_message_id = None;
                for row in rows {
                    // An unknown/oversized role cannot prove that this is still
                    // the same turn. Stop before it, even when its body is small.
                    let Some(role) = row.role else {
                        break;
                    };
                    let role = role.trim().to_ascii_lowercase();
                    if !matches!(
                        role.as_str(),
                        "user"
                            | "assistant"
                            | "agent"
                            | "system"
                            | "developer"
                            | "tool"
                            | "tool_result"
                            | "tool-result"
                            | "tool_call"
                            | "tool-call"
                    ) {
                        break;
                    }
                    if row.index > index && role == "user" {
                        break;
                    }
                    if matches!(role.as_str(), "assistant" | "agent") {
                        latest_assistant_message_id = Some(row.message_id);
                    }
                    if !(0..=MAX_CONTEXT_BODY_BYTES).contains(&row.content_bytes)
                        || row.content_bytes > remaining_bytes
                    {
                        continue;
                    }
                    // Charge before hydration, including rejected/stale anchors
                    // and repeated bodies. Skipping a row never resets this cap.
                    remaining_bytes -= row.content_bytes;
                    wanted.push(RankedMessageHydrationCandidate {
                        message_id: row.message_id,
                        score: 0.0,
                    });
                    roles.insert(row.message_id, role);
                }
                let hydrated = self.hydrate_ranked_message_hits_in_transaction(
                    &snapshot,
                    &wanted,
                    FieldMask::FULL,
                    MatchType::Exact,
                )?;
                let Some((_, current_anchor)) = hydrated
                    .iter()
                    .find(|(message_id, _)| *message_id == anchor_message_id)
                else {
                    continue;
                };
                if !same_pack_anchor(anchor, current_anchor) {
                    continue;
                }
                // A body limit or empty reply must not hide a later deferral
                // and make an earlier choice look current. Keep all incurred
                // hydration charges even when this anchor yields no context.
                // Per-hit filters below still allow an explicitly requested
                // historical time window to select its own latest reply.
                if latest_assistant_message_id.is_some_and(|latest| {
                    !hydrated.iter().any(|(message_id, hit)| {
                        *message_id == latest && !hit.content.trim().is_empty()
                    })
                }) {
                    continue;
                }
                seen_anchors.insert((conversation_id, index));

                for (message_id, hit) in hydrated {
                    if message_id == anchor_message_id
                        || !Self::sqlite_fts5_hit_matches_filters(&hit, filters)
                        || !seen_messages.insert(message_id)
                    {
                        continue;
                    }
                    if let Some(role) = roles.remove(&message_id) {
                        // These neighbors bypass search pagination. Apply the same
                        // protection to their full bodies before pack selects excerpts.
                        context.push(PackAnswerContext {
                            hit: project_hit_content(hit, FieldMask::FULL),
                            role,
                            anchor_message_index,
                            anchor_content_hash: anchor.content_hash,
                        });
                    }
                }
            }
            snapshot.rollback()?;
            Ok(context)
        })();
        // A concurrent forget must remain an authoritative refusal even if
        // archive hydration failed or no bounded follow-ups were available.
        Self::validate_lexical_privacy(&privacy)?;
        outcome
    }
}

fn same_pack_anchor(expected: &SearchHit, current: &SearchHit) -> bool {
    expected.conversation_id == current.conversation_id
        && expected.line_number == current.line_number
        && expected.source_id == current.source_id
        && expected.source_path == current.source_path
        && expected.agent == current.agent
        && expected.workspace == current.workspace
        && expected.origin_kind == current.origin_kind
        && expected.origin_host == current.origin_host
        && expected.created_at == current.created_at
        && expected.title == current.title
        && expected.content_hash == current.content_hash
        && expected.content == current.content
}
