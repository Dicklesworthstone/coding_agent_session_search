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
    /// A credential in the archived text was masked for this pack.
    pub masked: bool,
}

struct ContextRow {
    message_id: u64,
    index: i64,
    role: Option<String>,
    content_bytes: i64,
}

pub(crate) struct PackSearchHits {
    /// Each hit, and whether a credential in its archived text was masked.
    pub hits: Vec<(SearchHit, bool)>,
    pub context: Result<Vec<PackAnswerContext>>,
}

#[derive(Default)]
pub(crate) struct ScopedContextHits {
    pub hits: Vec<SearchHit>,
    pub unverified: usize,
    pub limit_reached: bool,
}

impl SearchClient {
    /// Verify only the matched messages for a scoped handoff. Never expand to
    /// neighboring turns or open the original session files. The result count
    /// before verification lets the caller distinguish omissions from no hits.
    pub(crate) fn search_scoped_context(
        &self,
        query: &str,
        filters: &SearchFilters,
    ) -> Result<ScopedContextHits> {
        if !self.has_tantivy() {
            anyhow::bail!("lexical index unavailable");
        }
        let privacy = self.lexical_admission_snapshot()?;
        let anchors = self.search(
            query,
            filters.clone(),
            MAX_CONTEXT_ANCHORS,
            0,
            FieldMask::VERIFY_PACK,
        )?;
        if anchors.is_empty() {
            Self::validate_lexical_privacy(&privacy)?;
            return Ok(ScopedContextHits::default());
        }
        let guard = self.sqlite_guard()?;
        let Some(connection) = guard.as_ref() else {
            anyhow::bail!("canonical archive unavailable");
        };
        let mut snapshot = SearchReadTransaction::begin(connection)?;
        let mut remaining = MAX_CONTEXT_HYDRATED_BYTES;
        let mut expected = HashMap::new();
        let mut wanted = Vec::new();
        for hit in &anchors {
            let (Some(conversation), Some(line)) = (hit.conversation_id, hit.line_number) else {
                continue;
            };
            if conversation <= 0
                || line == 0
                || hit.content.len() > MAX_CONTEXT_BODY_BYTES as usize
                || hit.content.is_empty()
                || !Self::sqlite_fts5_hit_matches_filters(hit, filters)
            {
                continue;
            }
            let rows = snapshot.query_map_collect(
                "SELECT id, length(CAST(content AS BLOB))
                 FROM messages INDEXED BY sqlite_autoindex_messages_1
                 WHERE conversation_id = ? AND idx = ? LIMIT 2",
                &[
                    ParamValue::from(conversation),
                    ParamValue::from(i64::try_from(line - 1)?),
                ],
                |row| {
                    Ok((
                        semantic_message_id_from_db(row.get_typed(0)?)?,
                        row.get_typed::<i64>(1)?,
                    ))
                },
            )?;
            let &[(message_id, bytes)] = rows.as_slice() else {
                continue;
            };
            if bytes != hit.content.len() as i64
                || bytes > remaining
                || expected.contains_key(&message_id)
            {
                continue;
            }
            remaining -= bytes;
            expected.insert(message_id, hit);
            wanted.push(RankedMessageHydrationCandidate {
                message_id,
                score: hit.score,
            });
        }
        let verified = self.hydrate_ranked_message_hits_in_transaction(
            &snapshot,
            &wanted,
            FieldMask::FULL,
            MatchType::Exact,
        )?;
        snapshot.rollback()?;
        let hits = verified
            .into_iter()
            .filter(|(id, hit)| {
                expected
                    .get(id)
                    .is_some_and(|anchor| same_pack_anchor(anchor, hit))
            })
            .map(|(_, hit)| project_hit_content(hit, FieldMask::FULL))
            .collect::<Vec<_>>();
        Self::validate_lexical_privacy(&privacy)?;
        Ok(ScopedContextHits {
            unverified: anchors.len().saturating_sub(hits.len()),
            limit_reached: anchors.len() >= MAX_CONTEXT_ANCHORS,
            hits,
        })
    }

    /// Search with original bodies for exact verification only. A protected
    /// display and a whitespace-normalized hash cannot prove byte identity.
    /// Protect all ranked hits even if the optional context reader fails.
    pub(crate) fn search_pack_hits<E>(
        &self,
        filters: &SearchFilters,
        search: impl FnOnce(FieldMask) -> Result<Vec<SearchHit>, E>,
    ) -> Result<PackSearchHits, E> {
        let hits = search(FieldMask::VERIFY_PACK)?;
        let context = self.pack_answer_context(&hits, filters);
        let hits = hits
            .into_iter()
            .map(|mut hit| {
                let masked = protect_hit_text(&mut hit, FieldMask::FULL);
                (hit, masked)
            })
            .collect();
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

                for (message_id, mut hit) in hydrated {
                    if message_id == anchor_message_id
                        || !Self::sqlite_fts5_hit_matches_filters(&hit, filters)
                        || !seen_messages.insert(message_id)
                    {
                        continue;
                    }
                    if let Some(role) = roles.remove(&message_id) {
                        // These neighbors bypass search pagination. Apply the same
                        // protection to their full bodies before pack selects excerpts.
                        let masked = protect_hit_text(&mut hit, FieldMask::FULL);
                        context.push(PackAnswerContext {
                            hit: project_hit_content(hit, FieldMask::FULL),
                            masked,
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
