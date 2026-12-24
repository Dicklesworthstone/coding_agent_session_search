//! Keep the text that omp removes from its own session files (GH #593).
//!
//! To save context, omp replaces old tool results with a placeholder and
//! writes the session file again. Older versions did the same to long blocks
//! and tool calls in other messages, and removed the thinking of assistant
//! messages. The archive still has the text. Compared as it is, such a message
//! looks like rewritten history: its session was refused from then on, and
//! `--reconcile-sources` stored the placeholder over the archived text.
//!
//! So a shortened message gets its archived text back before its session is
//! redacted, compared, sliced or stored. It must be the same omp entry, with
//! the same role, author and time. The file must mark it as shortened, or the
//! texts must show that it only lost something. An edited message is still a
//! conflict.
use super::*;
use crate::connectors::{NormalizedConversation, NormalizedMessage};
use crate::indexer::redact_secrets::{redact_content, redaction_enabled};

/// omp sets these fields on a tool result and on an assistant message.
const MARKERS: [&str; 3] = [
    "/message/prunedAt",
    "/message/compactedAt",
    "/message/elidedOutputTokens",
];

/// How the parser begins the text of a thinking block and of a tool call.
const THINKING: &str = "[Thinking] ";
const TOOL_CALL: &str = "[Tool: ";

/// What omp writes in place of a block, or of lines inside one.
fn is_placeholder_line(line: &str) -> bool {
    let line = line.trim_end();
    line.ends_with(']')
        && (line.starts_with("[shaken ~")
            || line.starts_with("[collapsed ")
            || line.starts_with("… [")
            || (line.starts_with("[… ") && line.contains(" compacted (~")))
}

/// Is `text` all that omp leaves of a tool result?
fn is_placeholder(text: &str) -> bool {
    matches!(
        text,
        "[Superseded by a newer read of this file]" | "[Uneventful result elided]"
    ) || text
        .strip_prefix("[Output truncated - ")
        .and_then(|rest| rest.strip_suffix(" tokens]"))
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Apart from the placeholders, does every line of `shortened` appear in
/// `original`, in this order? omp ends a line it has cut with an ellipsis.
fn shows_lines_of(shortened: &str, original: &str) -> bool {
    let mut placeholders = 0;
    let mut original = original.lines();
    shortened.lines().all(|line| {
        if is_placeholder_line(line) {
            placeholders += 1;
            return true;
        }
        original.any(|candidate| {
            candidate == line
                || line
                    .strip_suffix('…')
                    .is_some_and(|start| candidate.starts_with(start))
        })
    }) && placeholders > 0
}

/// Is `shortened` what remains of `original` without its thinking blocks? omp
/// leaves no mark for these. A block ends at a line that is still there or at a
/// tool call, so follow every way to read the lines.
fn lacks_only_thinking(shortened: &str, original: &str) -> bool {
    const MAX_READINGS: usize = 64;
    let rest: Vec<&str> = shortened.lines().collect();
    // How many lines were found so far, and whether a block is being skipped.
    let mut readings = BTreeSet::from([(0, false)]);
    let mut skipped = false;
    for line in original.lines() {
        let thinks = line.starts_with(THINKING);
        skipped |= thinks;
        let mut next = BTreeSet::new();
        for (found, skipping) in readings {
            if rest.get(found) == Some(&line) {
                next.insert((found + 1, false));
            }
            if thinks || (skipping && !line.starts_with(TOOL_CALL)) {
                next.insert((found, true));
            }
        }
        if next.is_empty() || next.len() > MAX_READINGS {
            return false;
        }
        readings = next;
    }
    skipped && shortened != original && readings.iter().any(|(found, _)| *found == rest.len())
}

/// Do the two texts show that something was only left out?
fn only_lost_text(shortened: &str, original: &str) -> bool {
    shows_lines_of(shortened, original) || lacks_only_thinking(shortened, original)
}

fn is_marked(message: &NormalizedMessage) -> bool {
    MARKERS
        .iter()
        .any(|marker| message.extra.pointer(marker).is_some())
}

/// Can omp have shortened this message? Either it says so, or this is an
/// assistant message without thinking.
pub(crate) fn may_be_shortened(message: &NormalizedMessage) -> bool {
    is_marked(message)
        || message.content.lines().any(is_placeholder_line)
        || (message.role == "assistant"
            && !message
                .content
                .lines()
                .any(|line| line.starts_with(THINKING)))
}

fn entry_id(extra: &serde_json::Value) -> Option<&str> {
    extra
        .pointer("/cass/entry_id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

struct Archived {
    content: String,
    extra: serde_json::Value,
}

enum Row {
    /// Another message, or none.
    Other,
    /// The archive has the same text.
    Same,
    Differs(Archived),
}

/// Text, and the extras as JSON text or as packed bytes. No text: it is equal.
type RowColumns = (Option<String>, Option<String>, Option<Vec<u8>>);

/// The archived version of `message`, if the row at `idx` is the same entry.
fn archived_at(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    idx: i64,
    message: &NormalizedMessage,
) -> Result<Row> {
    let role = match message.role.as_str() {
        "assistant" => "agent",
        role => role,
    };
    let row: Option<RowColumns> = tx
        .query_row_map(
            "SELECT CASE WHEN content IS ?6 THEN NULL ELSE content END,
                    CASE WHEN content IS ?6 THEN NULL ELSE extra_json END,
                    CASE WHEN content IS ?6 THEN NULL ELSE extra_bin END
             FROM messages INDEXED BY sqlite_autoindex_messages_1
             WHERE conversation_id = ?1 AND idx = ?2
               AND (CASE WHEN role = 'assistant' THEN 'agent' ELSE role END) IS ?3
               AND author IS ?4 AND created_at IS ?5
               AND typeof(content) = 'text'",
            fparams![
                conversation_id,
                idx,
                role,
                message.author.as_deref(),
                message.created_at,
                message.content.as_str()
            ],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .optional()?;
    let Some((content, json, bin)) = row else {
        return Ok(Row::Other);
    };
    let Some(content) = content else {
        return Ok(Row::Same);
    };
    // Without its extras a row does not say which entry it is.
    let Ok(extra) = masked_rows::decode_extra(json.as_deref(), bin.as_deref()) else {
        return Ok(Row::Other);
    };
    if entry_id(&extra).is_some() && entry_id(&extra) == entry_id(&message.extra) {
        Ok(Row::Differs(Archived { content, extra }))
    } else {
        Ok(Row::Other)
    }
}

fn positions_by_time(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
) -> Result<HashMap<i64, Vec<i64>>> {
    let rows: Vec<(i64, i64)> = tx.query_map_collect(
        "SELECT created_at, idx FROM messages INDEXED BY sqlite_autoindex_messages_1
         WHERE conversation_id = ?1 AND created_at IS NOT NULL ORDER BY idx",
        fparams![conversation_id],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    let mut positions = HashMap::<i64, Vec<i64>>::new();
    for (created_at, idx) in rows {
        positions.entry(created_at).or_default().push(idx);
    }
    Ok(positions)
}

/// Take back the text, and the copy of it in the extras.
fn put_back(message: &mut NormalizedMessage, mut archived: Archived) {
    const CONTENT: &str = "/message/content";
    message.content = archived.content;
    if let Some(shortened) = message.extra.pointer_mut(CONTENT)
        && let Some(content) = archived.extra.pointer_mut(CONTENT)
    {
        std::mem::swap(shortened, content);
    }
}

fn restore(
    tx: &FrankenTransaction<'_>,
    source_id: &str,
    conv: &mut NormalizedConversation,
) -> Result<()> {
    let conversation_id: Option<i64> = tx
        .query_row_map(
            "SELECT c.id FROM conversations c JOIN agents a ON a.id = c.agent_id
             WHERE c.source_id = ?1 AND a.slug = ?2 AND c.external_id = ?3",
            fparams![
                source_id,
                conv.agent_slug.as_str(),
                conv.external_id.as_deref()
            ],
            |row| row.get_typed(0),
        )
        .optional()?;
    let Some(conversation_id) = conversation_id else {
        return Ok(());
    };
    let mut by_time = None;
    for message in &mut conv.messages {
        if !may_be_shortened(message) {
            continue;
        }
        let mut row = archived_at(tx, conversation_id, message.idx, message)?;
        // An older cass version may have counted the messages differently.
        if matches!(row, Row::Other)
            && let Some(created_at) = message.created_at
        {
            if by_time.is_none() {
                by_time = Some(positions_by_time(tx, conversation_id)?);
            }
            let positions = by_time.as_ref().and_then(|times| times.get(&created_at));
            for idx in positions.into_iter().flatten() {
                row = archived_at(tx, conversation_id, *idx, message)?;
                if !matches!(row, Row::Other) {
                    break;
                }
            }
        }
        let Row::Differs(archived) = row else {
            continue;
        };
        // The archive holds the masked text.
        let shown = if redaction_enabled() {
            redact_content(&message.content)
        } else {
            message.content.clone()
        };
        if shown != archived.content
            && (is_marked(message) || only_lost_text(&shown, &archived.content))
        {
            put_back(message, archived);
        }
    }
    Ok(())
}

impl FrankenStorage {
    /// Give the messages that omp has shortened in this session file their
    /// archived text back. The archive is only read. `conv` must be a whole
    /// file under its final external ID: a repair clears the archived rows
    /// with the first slice, and the later ones would find nothing.
    pub(crate) fn restore_shortened_messages(
        &self,
        source_id: &str,
        conv: &mut NormalizedConversation,
    ) -> Result<()> {
        if conv.agent_slug != "omp" || !conv.messages.iter().any(may_be_shortened) {
            return Ok(());
        }
        let mut tx = self.conn.transaction()?;
        let result = restore(&tx, source_id, conv);
        let rollback = tx.rollback();
        result?;
        rollback.context("roll back the search for shortened messages")?;
        Ok(())
    }
}

/// Is `text` what omp left of the stored message at this position? Only the
/// text is compared, so this never permits a change of the row.
pub(super) fn shows_shortened(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    idx: i64,
    text: &str,
) -> Result<bool> {
    let stored: Option<(String, String)> = tx
        .query_row_map(
            "SELECT role, content FROM messages INDEXED BY sqlite_autoindex_messages_1
             WHERE conversation_id = ?1 AND idx = ?2 AND typeof(content) = 'text'",
            fparams![conversation_id, idx],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .optional()?;
    Ok(stored.is_some_and(|(role, stored)| {
        (is_placeholder(text) && role == "tool") || only_lost_text(text, &stored)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortened_text_shows_only_lines_of_its_original() {
        let original = "look at this\n```\none\ntwo\nthree\n```\nand fix it";
        for shortened in [
            "look at this\n[shaken ~42 tokens]\nand fix it",
            "look at this\n[shaken ~42 tokens — recover: local://7.log (region 1)]\nand fix it",
            "look at this\n```\none\n… [2 lines omitted]\n[… 2 lines compacted (~42 tokens)]\nand fix it",
            "look at th…\n[shaken ~42 tokens]",
            "look at this\n[collapsed 2 tool calls (edit, bash) — recover: local://28.log]",
            // Forms omp 19.8.10 wrote into a reporter's sessions.
            "[collapsed 1 tool call (bash) — recover: local://18.log]",
            "look at th…\n[… 0 lines compacted (~831 tokens) — recover: local://18.log (region 1)]",
        ] {
            assert!(shows_lines_of(shortened, original), "{shortened}");
        }
        for other in [
            // Nothing was left out, so nothing explains the difference.
            "look at this\nand fix it",
            "look at that\n[shaken ~42 tokens]\nand fix it",
            "and fix it\n[shaken ~42 tokens]\nlook at this",
            "look at this\n[shaken ~42 tokens]\nand fix it\nplease",
            // A cut line must begin a line of the original, and something
            // must say that text was left out.
            "look at thus…\n[… 0 lines compacted (~831 tokens) — recover: local://18.log (region 1)]",
            "look at th…",
        ] {
            assert!(!shows_lines_of(other, original), "{other}");
        }
    }

    #[test]
    fn only_whole_thinking_blocks_may_be_missing_without_a_mark() {
        let call = "[Tool: bash] command=ls";
        // The line `answer` is also part of the second block.
        let original =
            format!("[Thinking] first\nand more\n\nanswer\n[Thinking] again\nanswer\n{call}");
        assert!(lacks_only_thinking(&format!("answer\n{call}"), &original));
        assert!(lacks_only_thinking("", "[Thinking] nothing else"));
        for other in [
            original.clone(),
            "answer".to_owned(),
            "answer\n[Tool: bash] command=rm".to_owned(),
            format!("answer\n{call}\nmore"),
            format!("{call}\nanswer"),
        ] {
            assert!(!lacks_only_thinking(&other, &original), "{other}");
        }
        assert!(!lacks_only_thinking("answer", "answer\nand more"));
        assert!(!lacks_only_thinking("answer", "answer"));
    }

    #[test]
    fn only_the_exact_placeholders_stand_for_a_tool_result() {
        for text in [
            "[Output truncated - 420 tokens]",
            "[Superseded by a newer read of this file]",
            "[Uneventful result elided]",
        ] {
            assert!(is_placeholder(text), "{text}");
        }
        for text in [
            "[Output truncated - many tokens]",
            "[Output truncated -  tokens]",
            "ok\n[Uneventful result elided]",
            "",
        ] {
            assert!(!is_placeholder(text), "{text}");
        }
    }
}
