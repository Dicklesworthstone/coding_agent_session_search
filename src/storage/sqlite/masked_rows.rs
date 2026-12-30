//! Bring stored messages up to the current redaction policy (GH #622).
//!
//! Every change of the policy leaves rows in the archive that differ from the
//! text the same source produces today: either they still show something the
//! new policy hides, or an older policy hid more than it had to. Compared as
//! they are, such a row looks like rewritten history, and its session is
//! refused from then on.
//!
//! A row may be replaced in place, keeping its ID, when everything it still
//! shows appears, in order, in the raw text the source has at that position,
//! and role, author, time and position agree. Nothing the row says can be
//! lost then, and an edited source is still a conflict.
//!
//! The raw text exists only before the write. So the indexer asks for an
//! approval first, which names exact rows by the hash of their old and new
//! text, and the write transaction carries out what was approved, if the row
//! still holds that text.
use super::*;
use crate::connectors::NormalizedConversation;
use crate::connectors::codex::StablePrefixProvider;
use crate::indexer::redact_secrets::{
    REDACTED, project_v012_for_archive_proof, redact_content, redact_json, redaction_enabled,
};
use std::sync::{LazyLock, Mutex, PoisonError};

/// The packets of one source: source ID, agent and path.
type SourceKey = (String, String, PathBuf);

static APPROVALS: LazyLock<Mutex<HashMap<SourceKey, Vec<Arc<Approval>>>>> =
    LazyLock::new(Mutex::default);

struct ApprovedRow {
    message_id: i64,
    stored: blake3::Hash,
    current: blake3::Hash,
}

struct Approval {
    conversation_id: i64,
    external_id: Option<String>,
    rows: HashMap<i64, ApprovedRow>,
    title: Option<(blake3::Hash, String)>,
    exposed: bool,
}

/// Permission to replace the outdated rows of one conversation. It ends when
/// this value is dropped, so hold it until the packet has been written.
pub(crate) struct MaskedRowApproval {
    key: SourceKey,
    approval: Arc<Approval>,
}

impl MaskedRowApproval {
    pub(crate) fn conversation_id(&self) -> i64 {
        self.approval.conversation_id
    }

    /// A stored row shows something the current policy hides.
    pub(crate) fn exposed(&self) -> bool {
        self.approval.exposed
    }

    /// The title is part of every search document of the conversation.
    pub(crate) fn changes_title(&self) -> bool {
        self.approval.title.is_some()
    }
}

impl Drop for MaskedRowApproval {
    fn drop(&mut self) {
        let mut approvals = APPROVALS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = approvals.get_mut(&self.key) {
            active.retain(|approval| !Arc::ptr_eq(approval, &self.approval));
            if active.is_empty() {
                approvals.remove(&self.key);
            }
        }
    }
}

fn source_key(conv: &Conversation) -> SourceKey {
    (
        conv.source_id.clone(),
        conv.agent_slug.clone(),
        conv.source_path.clone(),
    )
}

fn approvals_for(conv: &Conversation) -> Vec<Arc<Approval>> {
    let approvals = APPROVALS.lock().unwrap_or_else(PoisonError::into_inner);
    if approvals.is_empty() {
        return Vec::new();
    }
    approvals
        .get(&source_key(conv))
        .cloned()
        .unwrap_or_default()
}

pub(super) fn has_approval(conv: &Conversation) -> bool {
    !approvals_for(normalized_conversation_for_storage(conv).as_ref()).is_empty()
}

/// These compare and revise their stored messages by native identity.
fn revises_its_own_messages(conv: &Conversation) -> bool {
    matches!(conv.agent_slug.as_str(), "codebuff" | "chatgpt" | "aider")
        || opencode_v2_snapshot(conv)
        || codex_recovery::snapshot(conv)
}

/// Does everything `stored` shows appear, in order, in `source`? Without a
/// mask this is equality. Linear in both lengths.
fn appears_in(stored: &str, source: &str) -> bool {
    let Some((shown, last)) = stored.rsplit_once(REDACTED) else {
        return stored == source;
    };
    let mut shown = shown.split(REDACTED);
    let Some(mut rest) = source
        .strip_suffix(last)
        .and_then(|rest| rest.strip_prefix(shown.next().unwrap_or_default()))
    else {
        return false;
    };
    for piece in shown {
        let Some(at) = rest.find(piece) else {
            return false;
        };
        rest = &rest[at + piece.len()..];
    }
    true
}

/// Could an earlier policy have stored `stored` for the source text `source`?
pub(super) fn is_projection_of(stored: &str, source: &str) -> bool {
    // Earlier builds of main wrote the mark as a JSON string also where the
    // text had none, as for `true` or a table: those quotes are the policy's,
    // and inside JSON-encoded text so are their escapes. A build that masked
    // an assignment twice left the first mark's `]` behind it (GH #622).
    let policy_forms = [
        format!("\\\"{REDACTED}\\\""),
        format!("\"{REDACTED}\""),
        format!("{REDACTED}]"),
    ];
    let unquoted = policy_forms
        .iter()
        .any(|form| stored.contains(form.as_str()))
        .then(|| {
            policy_forms.iter().fold(stored.to_owned(), |text, form| {
                text.replace(form.as_str(), REDACTED)
            })
        });
    let shown = || std::iter::once(stored).chain(unquoted.as_deref());
    if shown().any(|stored| appears_in(stored, source)) {
        return true;
    }
    if !source.contains(['{', '[']) {
        return false;
    }
    // JSON was written out again without its spacing.
    let compact = |text: &str| -> String {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    };
    let source_compact = compact(source);
    if shown().any(|stored| appears_in(&compact(stored), &source_compact)) {
        return true;
    }
    // A document inside a JSON string has its line breaks and tabs as escapes,
    // and writing that document out compact drops them as well (GH #622).
    let flat = |text: &str| -> String {
        let mut flat = String::with_capacity(text.len());
        let mut characters = text.chars();
        while let Some(character) = characters.next() {
            if character == '\\' {
                match characters.next() {
                    Some('n' | 'r' | 't') => {}
                    Some(escaped) => {
                        flat.push(character);
                        if !escaped.is_whitespace() {
                            flat.push(escaped);
                        }
                    }
                    None => flat.push(character),
                }
            } else if !character.is_whitespace() {
                flat.push(character);
            }
        }
        flat
    };
    let source_flat = flat(source);
    if shown().any(|stored| appears_in(&flat(stored), &source_flat)) {
        return true;
    }
    // Escapes and numbers can change as well. The last released policy can
    // be repeated exactly.
    let mut released = source.to_owned();
    project_v012_for_archive_proof(&mut released);
    released == stored
}

/// Keep archived annotations: apply the current policy to the stored value,
/// and take back text only where an older policy had masked the same place.
fn current_extra(stored: &serde_json::Value, incoming: &serde_json::Value) -> serde_json::Value {
    fn restore(stored: &mut serde_json::Value, incoming: &serde_json::Value) {
        use serde_json::Value;
        match (stored, incoming) {
            (Value::String(old), Value::String(new)) => {
                if old != new && appears_in(old, new) {
                    old.clone_from(new);
                }
            }
            (Value::Object(old), Value::Object(new)) => {
                for (key, value) in old {
                    if let Some(new) = new.get(key) {
                        restore(value, new);
                    }
                }
            }
            (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
                for (old, new) in old.iter_mut().zip(new) {
                    restore(old, new);
                }
            }
            _ => {}
        }
    }
    let mut extra = redact_json(stored);
    restore(&mut extra, incoming);
    extra
}

pub(super) fn decode_extra(json: Option<&str>, bin: Option<&[u8]>) -> Result<serde_json::Value> {
    if let Some(bytes) = bin.filter(|bytes| !bytes.is_empty()) {
        rmp_serde::from_slice(bytes).context("invalid message MessagePack")
    } else if let Some(text) = json {
        serde_json::from_str(text).context("invalid message JSON")
    } else {
        Ok(serde_json::Value::Null)
    }
}

struct StoredRow {
    message_id: i64,
    content: String,
    extra: serde_json::Value,
}

/// ID, text, and the extras as JSON text or as packed bytes.
type RowColumns = (i64, String, Option<String>, Option<Vec<u8>>);

/// The stored row at the position of `message` if only its text differs. An
/// undecodable payload is left alone, with its row.
fn outdated_row(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    message: &Message,
) -> Result<Option<StoredRow>> {
    let row: Option<RowColumns> = tx
        .query_row_map(
            "SELECT id, content, extra_json, extra_bin
             FROM messages INDEXED BY sqlite_autoindex_messages_1
             WHERE conversation_id = ?1 AND idx = ?2
               AND (CASE WHEN role = 'assistant' THEN 'agent' ELSE role END) IS ?3
               AND author IS ?4 AND created_at IS ?5
               AND typeof(content) = 'text' AND content IS NOT ?6",
            fparams![
                conversation_id,
                message.idx,
                role_as_str(&message.role),
                message.author.as_deref(),
                message.created_at,
                message.content.as_str()
            ],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                ))
            },
        )
        .optional()?;
    let Some((message_id, content, json, bin)) = row else {
        return Ok(None);
    };
    match decode_extra(json.as_deref(), bin.as_deref()) {
        Ok(extra) => Ok(Some(StoredRow {
            message_id,
            content,
            extra,
        })),
        Err(error) => {
            tracing::warn!(message_id, %error, "stored message keeps its older redaction");
            Ok(None)
        }
    }
}

fn plan(
    tx: &FrankenTransaction<'_>,
    raw: &NormalizedConversation,
    conv: &Conversation,
    preview: bool,
) -> Result<Option<MaskedRowApproval>> {
    let agent_id: Option<i64> = tx
        .query_row_map(
            "SELECT id FROM agents WHERE slug = ?1 LIMIT 1",
            fparams![conv.agent_slug.as_str()],
            |row| row.get_typed(0),
        )
        .optional()?;
    let Some(agent_id) = agent_id else {
        return Ok(None);
    };
    let resolved = franken_resolve_pi_family_project_collision(tx, agent_id, conv)?;
    let conv = resolved.as_ref();
    let conversation_id = match conversation_merge_key(agent_id, conv) {
        // The ordinary lookup may re-key an old Hermes profile. Read only.
        PendingConversationKey::External {
            source_id,
            agent_id,
            external_id,
        } => tx
            .query_row_map(
                "SELECT id FROM conversations
                 WHERE source_id = ?1 AND agent_id = ?2 AND external_id = ?3 LIMIT 1",
                fparams![source_id.as_str(), agent_id, external_id.as_str()],
                |row| row.get_typed(0),
            )
            .optional()?,
        key @ PendingConversationKey::SourcePath { .. } => {
            franken_find_existing_conversation_by_key(tx, &key, Some(conv))?
        }
    };
    let Some(conversation_id) = conversation_id else {
        return Ok(None);
    };

    // Rows can only be outdated where a mask is or was. One pass over the
    // stored positions finds the old masks; the new ones are at hand.
    let (first, last) = conv
        .messages
        .iter()
        .fold((i64::MAX, i64::MIN), |(first, last), message| {
            (first.min(message.idx), last.max(message.idx))
        });
    let masked: HashSet<i64> = tx
        .query_map_collect(
            "SELECT idx FROM messages INDEXED BY sqlite_autoindex_messages_1
             WHERE conversation_id = ?1 AND idx >= ?2 AND idx <= ?3
               AND instr(content, ?4) > 0",
            fparams![conversation_id, first, last, REDACTED],
            |row| row.get_typed(0),
        )?
        .into_iter()
        .collect();
    let mut exposed = false;
    let mut rows = HashMap::new();
    for (source, message) in raw.messages.iter().zip(&conv.messages) {
        if source.content == message.content && !masked.contains(&message.idx) {
            continue;
        }
        let Some(row) = outdated_row(tx, conversation_id, message)? else {
            continue;
        };
        if !is_projection_of(&row.content, &source.content) {
            continue;
        }
        exposed |=
            redact_content(&row.content) != row.content || redact_json(&row.extra) != row.extra;
        rows.insert(
            message.idx,
            ApprovedRow {
                message_id: row.message_id,
                stored: blake3::hash(row.content.as_bytes()),
                current: blake3::hash(message.content.as_bytes()),
            },
        );
    }

    let stored_title: Option<String> = tx
        .query_row_map(
            "SELECT title FROM conversations WHERE id = ?1
               AND typeof(title) = 'text' AND length(CAST(title AS BLOB)) <= ?2",
            fparams![conversation_id, MAX_SOURCE_PREFIX_METADATA_BYTES as i64],
            |row| row.get_typed(0),
        )
        .optional()?;
    let title = stored_title
        .filter(|stored| conv.title.as_ref() != Some(stored))
        .and_then(|stored| {
            let protected = redact_content(&stored);
            exposed |= protected != stored;
            let title = match (&conv.title, &raw.title) {
                (Some(current), Some(source)) if is_projection_of(&stored, source) => {
                    current.clone()
                }
                _ => protected,
            };
            (title != stored).then(|| (blake3::hash(stored.as_bytes()), title))
        });
    if rows.is_empty() && title.is_none() {
        return Ok(None);
    }

    let approval = Arc::new(Approval {
        conversation_id,
        external_id: conv.external_id.clone(),
        rows,
        title,
        exposed,
    });
    let key = source_key(conv);
    APPROVALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key.clone())
        .or_default()
        .push(Arc::clone(&approval));
    let approved = MaskedRowApproval { key, approval };
    // A session that is refused for another reason writes nothing. Without
    // this, every run would announce a repair that never happens. The preview
    // is about just these sessions and announces nothing.
    if !preview && StablePrefixProvider::from_slug(&conv.agent_slug).is_some() {
        let metadata = franken_source_integrity_metadata(tx, conversation_id)?;
        if let Err(error) = franken_plan_source_prefix_overlap(tx, conversation_id, conv, &metadata)
        {
            if error.downcast_ref::<CodexCanonicalRefusal>().is_some() {
                return Ok(None);
            }
            return Err(error);
        }
    }
    Ok(Some(approved))
}

impl FrankenStorage {
    /// Find the stored messages of `convs` that only show an older redaction
    /// of `raw`, the same packets before redaction. Reads only.
    pub(crate) fn approve_masked_rows(
        &self,
        raw: &[NormalizedConversation],
        convs: &[Conversation],
    ) -> Result<Vec<MaskedRowApproval>> {
        self.find_masked_rows(raw, convs, false)
    }

    /// The same rows for the preview of `--reconcile-sources`, also those of a
    /// session that has a real conflict as well. Never hold them for a write.
    pub(crate) fn preview_masked_rows(
        &self,
        raw: &NormalizedConversation,
        conv: &Conversation,
    ) -> Result<Vec<MaskedRowApproval>> {
        self.find_masked_rows(std::slice::from_ref(raw), std::slice::from_ref(conv), true)
    }

    fn find_masked_rows(
        &self,
        raw: &[NormalizedConversation],
        convs: &[Conversation],
        preview: bool,
    ) -> Result<Vec<MaskedRowApproval>> {
        if !redaction_enabled() {
            // Never put a secret back because one run was started without
            // redaction.
            return Ok(Vec::new());
        }
        let mut tx = self.conn.transaction()?;
        let result = (|| -> Result<Vec<MaskedRowApproval>> {
            let mut approvals = Vec::new();
            for (raw, conv) in raw.iter().zip(convs) {
                if conv.messages.is_empty()
                    || raw.messages.len() != conv.messages.len()
                    || revises_its_own_messages(conv)
                {
                    continue;
                }
                approvals.extend(plan(
                    &tx,
                    raw,
                    normalized_conversation_for_storage(conv).as_ref(),
                    preview,
                )?);
            }
            Ok(approvals)
        })();
        tx.rollback()
            .context("roll back the comparison of stored redactions")?;
        result
    }
}

/// Does the stored message differ from `text`, which follows the current
/// policy, only by its older redaction? Without the raw text this can say yes
/// too often, so it never permits a change of the row.
pub(super) fn shows_older_redaction(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    idx: i64,
    text: &str,
) -> Result<bool> {
    let stored: Option<String> = tx
        .query_row_map(
            "SELECT content FROM messages INDEXED BY sqlite_autoindex_messages_1
             WHERE conversation_id = ?1 AND idx = ?2 AND typeof(content) = 'text'",
            fparams![conversation_id, idx],
            |row| row.get_typed(0),
        )
        .optional()?;
    Ok(stored.is_some_and(|stored| is_projection_of(&redact_content(&stored), text)))
}

/// Is the stored row at the position of `message` approved for replacement?
pub(super) fn is_approved(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    conv: &Conversation,
    message: &Message,
) -> Result<bool> {
    for approval in approvals_for(conv) {
        if approval.conversation_id != conversation_id || approval.external_id != conv.external_id {
            continue;
        }
        if let Some(approved) = approval.rows.get(&message.idx)
            && approved.current == blake3::hash(message.content.as_bytes())
            && let Some(row) = outdated_row(tx, conversation_id, message)?
            && row.message_id == approved.message_id
            && blake3::hash(row.content.as_bytes()) == approved.stored
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Replace the approved rows of `conv` and return its ID if any changed. The
/// ordinary checks still see the whole packet afterwards, and their refusal
/// rolls all of this back.
pub(super) fn replace_approved(
    tx: &FrankenTransaction<'_>,
    agent_id: i64,
    conv: &Conversation,
    revisions: &mut Vec<NativeMessageRevision>,
) -> Result<Option<i64>> {
    let mut changed = None;
    for approval in approvals_for(conv) {
        if approval.external_id != conv.external_id {
            continue;
        }
        let id = approval.conversation_id;
        let conversation: Option<(Option<i64>, Option<String>)> = tx
            .query_row_map(
                "SELECT started_at, title FROM conversations
                 WHERE id = ?1 AND source_id = ?2 AND agent_id = ?3 AND external_id IS ?4",
                fparams![
                    id,
                    conv.source_id.as_str(),
                    agent_id,
                    conv.external_id.as_deref()
                ],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .optional()?;
        let Some((started_at, title)) = conversation else {
            continue;
        };
        if let Some((stored, current)) = &approval.title
            && title.is_some_and(|title| blake3::hash(title.as_bytes()) == *stored)
        {
            replace_title(tx, id, current)?;
            changed = Some(id);
        }
        for message in &conv.messages {
            let Some(approved) = approval.rows.get(&message.idx) else {
                continue;
            };
            if approved.current != blake3::hash(message.content.as_bytes()) {
                continue;
            }
            // Another writer may have been here since. The ordinary check
            // then decides about the row as it is.
            let Some(row) = outdated_row(tx, id, message)?.filter(|row| {
                row.message_id == approved.message_id
                    && blake3::hash(row.content.as_bytes()) == approved.stored
            }) else {
                continue;
            };
            let mut message = message.clone();
            message.extra_json = current_extra(&row.extra, &message.extra_json);
            let (json, bin) = franken_message_insert_payload(&message)?;
            let updated = tx.execute_compat(
                "UPDATE messages SET content = ?1, extra_json = ?2, extra_bin = ?3
                 WHERE id = ?4 AND conversation_id = ?5 AND idx = ?6",
                fparams![
                    message.content.as_str(),
                    json.as_deref(),
                    bin.as_deref(),
                    row.message_id,
                    id,
                    message.idx
                ],
            )?;
            anyhow::ensure!(updated == 1, "message disappeared while it was replaced");
            if approval.exposed {
                // An excerpt can be the bare value, without its field name.
                tx.execute_compat(
                    "UPDATE snippets SET snippet_text = NULL WHERE message_id = ?1",
                    fparams![row.message_id],
                )?;
            }
            revisions.push(NativeMessageRevision {
                agent_slug: conv.agent_slug.clone(),
                projection_needed: true,
                conversation_id: id,
                started_at,
                source_id: conv.source_id.clone(),
                previous_content_chars: i64::try_from(row.content.len())?,
                fts: FtsEntry::from_message(row.message_id, &message, conv),
                message,
            });
            changed = Some(id);
        }
    }
    if let Some(id) = changed {
        record_semantic_conversation_changes(tx, &[id], true)?;
    }
    Ok(changed)
}

fn replace_title(tx: &FrankenTransaction<'_>, id: i64, title: &str) -> Result<()> {
    tx.execute_compat(
        "UPDATE conversations SET title = ?1 WHERE id = ?2",
        fparams![title, id],
    )?;
    // The title is repeated on the fallback search rows of every message.
    tx.execute_compat(
        "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
        fparams![
            FTS_FRANKEN_REBUILD_META_KEY,
            FTS_FRANKEN_CONTENT_REVISION_PENDING.to_string()
        ],
    )?;
    tx.execute_compat(
        "DELETE FROM meta WHERE key = ?1",
        fparams![FTS_FRANKEN_REBUILD_FINGERPRINT_META_KEY],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projection_shows_nothing_the_source_does_not_say_in_that_order() {
        for (stored, source) in [
            ("plain", "plain"),
            ("[REDACTED]", "anything at all"),
            ("[REDACTED]", ""),
            ("a [REDACTED] c", "a b c"),
            ("a [REDACTED] c [REDACTED]", "a b c d c e"),
            ("[REDACTED][REDACTED]", "ab"),
            (
                r#"{"a":1,"pin":"[REDACTED]"}"#,
                "{\n  \"a\": 1,\n  \"pin\": 7319\n}",
            ),
            (r#"{"a":1}"#, "{ \"a\": 1 }"),
            // Earlier builds of main quoted the mark where the text had no
            // quotes: an unquoted value, and a table hidden to the end.
            (
                "  55: prefersReducedMotion\": \"[REDACTED]\",\n  56: \"a\": 1,\n",
                "  55: prefersReducedMotion\": true,\n  56: \"a\": 1,\n",
            ),
            (
                "a.py:10:    expected_token = \"[REDACTED]\"\n",
                "a.py:10:    expected_token = {\na.py:12:        \"note\": \"walrus\",\na.py:40:    ]\n",
            ),
            // The same inside JSON-encoded text, where the quotes are escaped.
            (
                r#"{"output":"  55: \"password\": \"[REDACTED]\",\n  56: \"a\": 1"}"#,
                r#"{"output":"  55: \"password\": true,\n  56: \"a\": 1"}"#,
            ),
            // A build that masked the key and then its assignment.
            (
                "export [REDACTED]]\nother line stays",
                "export API_KEY=sk-ant-abc0123456789\nother line stays",
            ),
            (
                "| `    > [REDACTED]] / next` |",
                "| `    > authorization: Bearer abc.def.ghi / next` |",
            ),
        ] {
            assert!(is_projection_of(stored, source), "{stored} from {source}");
        }
        for (stored, source) in [
            ("plain", "plain text"),
            ("plain text", "plain"),
            ("a [REDACTED] c", "a b d"),
            ("a [REDACTED] c", "x a b c"),
            ("a [REDACTED] c", "a b c x"),
            ("[REDACTED] one [REDACTED] two", "x two y one"),
            // The end may not reuse text that an earlier piece has matched.
            ("ab[REDACTED]b", "ab"),
            ("a [REDACTED]b", "a  b c"),
            // Without JSON, spacing belongs to the text.
            ("a[REDACTED]", " a b"),
            (r#"{"a":1,"pin":"[REDACTED]"}"#, r#"{"a":2,"pin":7319}"#),
            // Only the quotes that enclose a mark are the policy's.
            ("say \"hi\" [REDACTED]", "say hi x"),
            ("k = \"[REDACTED]\" x", "k = 1 y"),
            ("k = \"[REDACTED]\"\n", "j = true\n"),
            (r#"{"a":"[REDACTED]","b":2}"#, r#"{"a":1,"b":3}"#),
            (
                r#"{"output":"\"password\": \"[REDACTED]\", \"a\": 1"}"#,
                r#"{"output":"\"password\": true, \"a\": 2"}"#,
            ),
            // Only a bracket behind a mark is the policy's, and nothing else.
            (
                "export [REDACTED]]\nother line changed",
                "export API_KEY=sk-ant-abc0123456789\nother line stays",
            ),
            ("a ]b [REDACTED]", "a b c"),
        ] {
            assert!(!is_projection_of(stored, source), "{stored} from {source}");
        }
    }

    /// GH #622: what this build stores must pass the check that a later
    /// masking change applies to it, or that change would refuse the session.
    /// Its marks stand in quotes, also escaped ones, where the text had none.
    #[test]
    fn this_builds_own_masks_are_projections_of_their_source() {
        let failing: Vec<(String, String)> = [
            "export API_KEY=sk-ant-abcdefghijklmnopqrstuvwxyz0123456789\nother line stays",
            "password: hunter2hunter2\nnext line",
            r#"{"type":"function_call_output","output":"  55: \"password\": 12345678,\n  56: \"a\": 1,\n"}"#,
            r#"{"output":"{\"a\": 1, \"note\": \"walrus\", \"pin\": 7319}"}"#,
            r#"{"output":"     1\t{\n     2\t  \"note\": \"walrus\",\n     3\t  \"password\": \"pw9\"\n"}"#,
            "  12\t{\"password\":\n  13\t  \"pw9\",\n  14\t \"note\": 1",
            r#"{"note": "walrus", "body": "{\"password\": \"pw9\", \"pin\": 7}", "b": [1"#,
            // A credential behind an escaped line break (GH #622).
            r#"{"doc":"Reply.\npassword=hunter2hunter2\nend"}"#,
            r#"{"output":"Args:\n    sender_token : Optional[str]\n    password=hunter2hunter2\n"}"#,
            GH622_DOCUMENT_IN_A_STRING,
        ]
        .into_iter()
        .filter_map(|source| {
            let stored = redact_content(source);
            assert_ne!(stored, source, "nothing to mask in {source}");
            (!is_projection_of(&stored, source)).then(|| (stored, source.to_owned()))
        })
        .collect();
        assert!(failing.is_empty(), "stored, source: {failing:#?}");
    }

    /// A Codex tool output holding an indented JSON document inside a JSON
    /// string, beside text that a later build masks differently (GH #622).
    const GH622_DOCUMENT_IN_A_STRING: &str = concat!(
        "Output:\n",
        r#"{"a":{"output":"{\n  \"hashed_secret\": \"0123456789abcdef0123456789abcdef01234567\",\n  \"line_number\": 12\n}\n"},"#,
        r#""b":{"output":"Note: `\"password\": \"...\"` was not recognized, so it stayed.\n"}}"#,
    );

    /// GH #622: an earlier build wrote the document back on one line and hid
    /// the rest of the note. Like spacing, the escaped line breaks and tabs it
    /// dropped are no text of the row; a changed value or word still is.
    #[test]
    fn gh622_a_document_written_back_compact_inside_a_string_is_a_projection() {
        let stored = concat!(
            "Output:\n",
            r#"{"a":{"output":"{\"hashed_secret\":\"[REDACTED]\",\"line_number\":12}"},"#,
            r#""b":{"output":"Note: `\"password\": \"[REDACTED]\", so it stayed.\n"}}"#,
        );
        assert!(is_projection_of(stored, GH622_DOCUMENT_IN_A_STRING));
        for changed in [
            GH622_DOCUMENT_IN_A_STRING.replace("12", "13"),
            GH622_DOCUMENT_IN_A_STRING.replace("stayed", "went"),
        ] {
            assert!(!is_projection_of(stored, &changed), "{changed}");
        }
        for (stored, source) in [
            (r#"{"doc":"ab"}"#, r#"{"doc":"a\nc"}"#),
            (r#"{"doc":"a\\b"}"#, r#"{"doc":"a\\nb"}"#),
        ] {
            assert!(!is_projection_of(stored, source), "{stored} from {source}");
        }
        assert!(is_projection_of(r#"{"doc":"ab"}"#, r#"{"doc":"a\n\tb"}"#));
    }

    /// GH #622: rows that earlier builds stored for a type annotation, or with
    /// a mark that began on the letter of an escaped line break, are replaced
    /// in place by a build that stores them differently. Changed text is not.
    #[test]
    fn gh622_annotation_and_escape_rows_of_earlier_builds_are_projections() {
        for (stored, source) in [
            (
                "Parameters\n[REDACTED]]\n    Token issued at registration.\n",
                "Parameters\nsender_token : Optional[str]\n    Token issued at registration.\n",
            ),
            (
                r#"{"output":"Thread to reply in.\[REDACTED]]\n    Token issued at registration.\n"}"#,
                r#"{"output":"Thread to reply in.\nsender_token : Optional[str]\n    Token issued at registration.\n"}"#,
            ),
            (
                "def send(thread_id: Optional[str] = None, [REDACTED]] = None) -> None:",
                "def send(thread_id: Optional[str] = None, sender_token: Optional[str] = None) -> None:",
            ),
            (
                r#"{"doc":"Reply.\[REDACTED]\nend"}"#,
                r#"{"doc":"Reply.\npassword=hunter2hunter2\nend"}"#,
            ),
        ] {
            assert!(is_projection_of(stored, source), "{stored} from {source}");
            let changed = source
                .replace("Reply.", "Answer.")
                .replace("issued", "made");
            let changed = changed.replace("send(", "post(");
            assert!(
                !is_projection_of(stored, &changed),
                "{stored} from {changed}"
            );
        }
    }

    #[test]
    fn extras_keep_annotations_and_take_back_only_masked_text() {
        let stored = serde_json::json!({
            "text": "[REDACTED]", "note": "[REDACTED] kept", "archived": "annotation",
            "list": ["[REDACTED]", "same"], "short": ["[REDACTED]"], "count": 1,
        });
        let incoming = serde_json::json!({
            "text": "restored", "note": "something else", "added": "not archived",
            "list": ["back", "same"], "short": ["a", "b"], "count": 2,
        });
        assert_eq!(
            current_extra(&stored, &incoming),
            serde_json::json!({
                "text": "restored", "note": "[REDACTED] kept", "archived": "annotation",
                "list": ["back", "same"], "short": ["[REDACTED]"], "count": 1,
            })
        );
    }
}
