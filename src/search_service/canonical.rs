//! Explicit canonical follow-up for a fixed, operator-selected archive.
//!
//! Metadata selection and bounded body reads share one read transaction. This
//! is a new archive snapshot, NOT a certificate for the retained lexical index.
//! Source paths are compared as identity strings and are never opened as files.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use coding_agent_search::franken_sync::compat::{
    ConnectionExt, OpenFlags, RowExt, open_with_flags,
};
use coding_agent_search::franken_sync::{Connection, params};
use coding_agent_search::indexer::redact_secrets::redact_archived_json;
use serde_json::{Value, json};

use super::protocol::MAX_IDENTITY_BYTES;

#[path = "transcript.rs"]
pub(super) mod transcript;

pub(super) const MAX_CONTEXT: usize = 20;
pub(super) const MAX_CONTENT_BYTES: usize = 64 * 1024;
pub(super) const MAX_BATCH_VIEWS: usize = 8;
pub(super) const MAX_BATCH_MESSAGES: usize = 128;
const MAX_ROLE_BYTES: usize = 128;
const LOOKUP_BUDGET: Duration = Duration::from_secs(3);

pub(super) struct View<'a> {
    pub source_path: &'a str,
    pub source_id: &'a str,
    pub conversation_id: i64,
    pub message_index: u64,
    pub context: usize,
}

impl View<'_> {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if self.source_path.trim().is_empty() || self.source_path.len() > MAX_IDENTITY_BYTES {
            return Err("source_path must be nonempty and at most 4096 UTF-8 bytes");
        }
        if self.source_id.is_empty()
            || self.source_id.trim() != self.source_id
            || self.source_id.len() > MAX_IDENTITY_BYTES
        {
            return Err("source_id must be an unpadded, nonempty exact ID of at most 4096 bytes");
        }
        if self.conversation_id <= 0 {
            return Err("conversation_id must be a positive canonical database ID");
        }
        if self
            .message_index
            .checked_sub(1)
            .and_then(|idx| i64::try_from(idx).ok())
            .is_none()
        {
            return Err(
                "message_index must be a one-based canonical index representable by the archive",
            );
        }
        if self.context > MAX_CONTEXT {
            return Err("context must be between 0 and 20 actual messages on each side");
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
enum Refusal {
    #[error(
        "the requested canonical conversation or message no longer exists; no neighbour was substituted"
    )]
    NotFound,
    #[error("source_path or source_id does not exactly match the requested canonical conversation")]
    IdentityMismatch,
    #[error("canonical message coordinates are ambiguous or invalid; no message was selected")]
    InvalidCoordinates,
    #[error(
        "the complete canonical request exceeds 64 KiB of message content; narrow context or split the batch"
    )]
    PayloadTooLarge,
    #[error(
        "the current credential policy protects a requested message; use cass view with --message-index for a protected rendering, or request a different window"
    )]
    ProtectedContent,
    #[error(
        "canonical lookup exceeded its cooperative 3-second budget; no partial window was returned"
    )]
    Deadline,
}

pub(super) fn error_kind(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<Refusal>() {
        Some(Refusal::NotFound) => "canonical_not_found",
        Some(Refusal::IdentityMismatch) => "canonical_identity_mismatch",
        Some(Refusal::InvalidCoordinates) => "canonical_invalid_coordinates",
        Some(Refusal::PayloadTooLarge) => "canonical_payload_too_large",
        Some(Refusal::ProtectedContent) => "canonical_protected_content",
        Some(Refusal::Deadline) => "canonical_deadline",
        None => "canonical_lookup_failed",
    }
}

/// Service callers rely on exact archive bytes, including cursor offsets.
/// Inspect the entire original string, including JSON encoded inside prose.
/// Returning rewritten bytes here would make those coordinates misleading.
fn admit_exact_text(text: String) -> Result<String> {
    let original = Value::String(text);
    match redact_archived_json(&original) {
        Value::String(checked) if original == checked => Ok(checked),
        _ => Err(Refusal::ProtectedContent.into()),
    }
}

fn admit_role(role: Option<String>) -> Result<String> {
    let role = role.context("canonical role must be text of at most 128 bytes")?;
    if role.eq_ignore_ascii_case("agent") {
        Ok("assistant".into())
    } else {
        admit_exact_text(role)
    }
}

fn check_budget(started: Instant) -> Result<()> {
    if started.elapsed() >= LOOKUP_BUDGET {
        return Err(Refusal::Deadline.into());
    }
    Ok(())
}

struct Snapshot<'a> {
    connection: &'a Connection,
    active: bool,
}

impl<'a> Snapshot<'a> {
    fn begin(connection: &'a Connection) -> Result<Self> {
        connection
            .execute("BEGIN DEFERRED")
            .context("begin canonical read snapshot")?;
        Ok(Self {
            connection,
            active: true,
        })
    }

    fn release(mut self) -> Result<()> {
        self.connection
            .execute("ROLLBACK")
            .context("release canonical read snapshot")?;
        self.active = false;
        Ok(())
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        if self.active
            && let Err(error) = self.connection.execute("ROLLBACK")
        {
            tracing::warn!(%error, "failed to release canonical service read snapshot");
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Anchor {
    id: i64,
    idx: i64,
}

/// The binary is a separate crate from the storage library. Use its public
/// engine API, not the library's crate-private storage constructor, and never
/// substitute a read/write initializer to resolve that visibility boundary.
fn open_archive(db: &Path) -> Result<Connection> {
    let metadata = std::fs::symlink_metadata(db).context("inspect configured canonical archive")?;
    ensure!(
        metadata.file_type().is_file(),
        "configured canonical archive must be a regular file, not a symlink"
    );
    let path = db
        .to_str()
        .context("canonical archive path must be valid UTF-8")?;
    let connection = open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open configured archive strictly read-only")?;
    connection.execute("PRAGMA query_only = ON")?;
    Ok(connection)
}

/// Read only through the strict engine connection above. Admission and one
/// native SQL call are not preemptible here; deadlines are checked between
/// calls. The host continues to own the process-level deadline and memory cap.
pub(super) fn read(db: &Path, request: &View<'_>) -> Result<Value> {
    request.validate().map_err(anyhow::Error::msg)?;
    with_snapshot(db, |connection, started| {
        read_snapshot(connection, request, started)
    })
}

/// Validate every coordinate and the worst-case aggregate work before opening
/// the archive. Repeated/overlapping windows count again: they are repeated
/// output, not permission to evade the content or message budget.
pub(super) fn validate_batch(requests: &[View<'_>]) -> Result<(), &'static str> {
    if requests.is_empty() || requests.len() > MAX_BATCH_VIEWS {
        return Err("views must contain between 1 and 8 canonical windows");
    }
    let mut messages = 0_usize;
    for request in requests {
        request.validate()?;
        messages = messages
            .checked_add(2 * request.context + 1)
            .ok_or("canonical batch message budget overflow")?;
        if messages > MAX_BATCH_MESSAGES {
            return Err("the batch may request at most 128 message occurrences in total");
        }
    }
    Ok(())
}

/// Retrieve an ordered batch using one open, one read transaction and one
/// cooperative deadline. Any failure discards the entire result, including
/// previously read windows. Transport code publishes only a complete frame.
pub(super) fn read_batch(db: &Path, requests: &[View<'_>]) -> Result<Value> {
    validate_batch(requests).map_err(anyhow::Error::msg)?;
    with_snapshot(db, |connection, started| {
        read_batch_snapshot(connection, requests, started)
    })
}

fn with_snapshot(
    db: &Path,
    read: impl FnOnce(&Connection, Instant) -> Result<Value>,
) -> Result<Value> {
    let started = Instant::now();
    let connection = open_archive(db)?;
    check_budget(started)?;
    let snapshot = Snapshot::begin(&connection)?;
    let result = read(&connection, started);
    let released = snapshot.release();
    // Preserve the primary typed failure, including its original storage cause.
    match result {
        Err(error) => Err(error),
        Ok(value) => {
            released?;
            Ok(value)
        }
    }
}

fn read_batch_snapshot(
    connection: &Connection,
    requests: &[View<'_>],
    started: Instant,
) -> Result<Value> {
    // Keep this boundary safe for internal callers as well as the wire route.
    validate_batch(requests).map_err(anyhow::Error::msg)?;
    let mut remaining_bytes = MAX_CONTENT_BYTES;
    let mut windows = Vec::with_capacity(requests.len());
    let mut message_occurrences = 0_usize;
    for request in requests {
        let mut window = read_window(connection, request, started, &mut remaining_bytes)?;
        message_occurrences += window["messages"]
            .as_array()
            .context("canonical window has no messages")?
            .len();
        window["snapshot_policy"] = json!("one_archive_read_transaction_per_batch");
        windows.push(window);
    }
    check_budget(started)?;
    ensure!(
        message_occurrences <= MAX_BATCH_MESSAGES,
        "canonical batch exceeded its message budget"
    );
    Ok(json!({
        "windows": windows,
        "window_count": requests.len(),
        "message_occurrences": message_occurrences,
        "content_bytes": MAX_CONTENT_BYTES - remaining_bytes,
        "snapshot_policy": "one_archive_read_transaction_per_batch",
        "all_or_nothing": true,
        "matches_lexical_snapshot": null,
        "lexical_freshness": "not_checked",
        "preview_only": false,
        "maintenance_performed": false,
    }))
}

fn read_snapshot(connection: &Connection, request: &View<'_>, started: Instant) -> Result<Value> {
    let mut remaining_bytes = MAX_CONTENT_BYTES;
    read_window(connection, request, started, &mut remaining_bytes)
}

fn require_conversation_identity(
    connection: &Connection,
    source_path: &str,
    source_id: &str,
    conversation_id: i64,
) -> Result<()> {
    // A fixed primary-key lookup cannot resolve an identically named session
    // in another source. Compare literal path/source BEFORE any body read.
    let identities = connection
        .query_map_collect(
            "SELECT source_path, source_id FROM conversations WHERE id = ?1 LIMIT 2",
            params![conversation_id],
            |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
        )
        .context("read canonical conversation identity")?;
    let Some((path, source)) = identities.first() else {
        return Err(Refusal::NotFound.into());
    };
    if identities.len() != 1 {
        return Err(Refusal::InvalidCoordinates.into());
    }
    if path != source_path || source != source_id {
        return Err(Refusal::IdentityMismatch.into());
    }
    Ok(())
}

fn read_window(
    connection: &Connection,
    request: &View<'_>,
    started: Instant,
    remaining_bytes: &mut usize,
) -> Result<Value> {
    check_budget(started)?;
    require_conversation_identity(
        connection,
        request.source_path,
        request.source_id,
        request.conversation_id,
    )?;
    let idx = i64::try_from(request.message_index - 1)?;
    check_budget(started)?;
    let targets = connection
        .query_map_collect(
            "SELECT id, idx FROM messages WHERE conversation_id = ?1 AND idx = ?2 LIMIT 2",
            params![request.conversation_id, idx],
            |row| {
                Ok(Anchor {
                    id: row.get_typed(0)?,
                    idx: row.get_typed(1)?,
                })
            },
        )
        .context("select exact canonical message")?;
    let Some(target) = targets.first().copied() else {
        return Err(Refusal::NotFound.into());
    };
    if targets.len() != 1 || target.id <= 0 || target.idx != idx {
        return Err(Refusal::InvalidCoordinates.into());
    }
    let mut anchors = Vec::new();
    let mut more_before = None;
    let mut more_after = None;
    if request.context > 0 {
        // LIMIT bounds metadata retained across the engine boundary. Sparse
        // canonical indices count as actual messages, not idx +/- context.
        let count = i64::try_from(request.context + 1)?;
        check_budget(started)?;
        let mut before = connection.query_map_collect(
            "SELECT id, idx FROM messages WHERE conversation_id = ?1 AND idx < ?2 ORDER BY idx DESC LIMIT ?3",
            params![request.conversation_id, idx, count],
            |row| Ok(Anchor { id: row.get_typed(0)?, idx: row.get_typed(1)? }),
        ).context("select preceding canonical message IDs")?;
        if before.len() > request.context + 1
            || before
                .iter()
                .any(|anchor| anchor.id <= 0 || anchor.idx < 0 || anchor.idx >= idx)
            || before.windows(2).any(|pair| pair[0].idx <= pair[1].idx)
        {
            return Err(Refusal::InvalidCoordinates.into());
        }
        more_before = Some(before.len() > request.context);
        before.truncate(request.context);
        before.reverse();
        anchors.extend(before);
        anchors.push(target);
        check_budget(started)?;
        let mut after = connection.query_map_collect(
            "SELECT id, idx FROM messages WHERE conversation_id = ?1 AND idx > ?2 ORDER BY idx LIMIT ?3",
            params![request.conversation_id, idx, count],
            |row| Ok(Anchor { id: row.get_typed(0)?, idx: row.get_typed(1)? }),
        ).context("select following canonical message IDs")?;
        if after.len() > request.context + 1
            || after
                .iter()
                .any(|anchor| anchor.id <= 0 || anchor.idx <= idx)
            || after.windows(2).any(|pair| pair[0].idx >= pair[1].idx)
        {
            return Err(Refusal::InvalidCoordinates.into());
        }
        more_after = Some(after.len() > request.context);
        after.truncate(request.context);
        anchors.extend(after);
    } else {
        anchors.push(target);
    }
    ensure!(
        anchors.len() <= 2 * request.context + 1,
        "canonical metadata exceeded the requested window"
    );
    if anchors
        .iter()
        .any(|anchor| anchor.id <= 0 || anchor.idx < 0)
        || anchors.windows(2).any(|pair| pair[0].idx >= pair[1].idx)
    {
        return Err(Refusal::InvalidCoordinates.into());
    }
    let mut content_bytes = 0_usize;
    let mut messages = Vec::with_capacity(anchors.len());
    for anchor in anchors {
        check_budget(started)?;
        let remaining = i64::try_from(*remaining_bytes)?;
        // Check byte lengths inside SQL BEFORE transferring bodies to the host.
        // An oversized/invalid body is never shortened into successful evidence.
        // This is not a guarantee about the engine's internal page allocations.
        let rows = connection.query_map_collect(
            "SELECT id, idx, typeof(content), length(CAST(content AS BLOB)),
             CASE WHEN typeof(content) = 'text' AND length(CAST(content AS BLOB)) <= ?4 THEN content ELSE NULL END,
             CASE WHEN typeof(role) = 'text' AND length(CAST(role AS BLOB)) <= ?5 THEN role ELSE NULL END
             FROM messages WHERE conversation_id = ?1 AND id = ?2 AND idx = ?3 LIMIT 2",
            params![request.conversation_id, anchor.id, anchor.idx, remaining, MAX_ROLE_BYTES as i64],
            |row| Ok((
                row.get_typed::<i64>(0)?, row.get_typed::<i64>(1)?,
                row.get_typed::<String>(2)?, row.get_typed::<Option<i64>>(3)?,
                row.get_typed::<Option<String>>(4)?, row.get_typed::<Option<String>>(5)?,
            )),
        ).context("hydrate bounded canonical message")?;
        ensure!(
            rows.len() == 1,
            "canonical message identity changed within the read snapshot"
        );
        let (id, index, kind, length, content, role) =
            rows.into_iter().next().context("missing canonical body")?;
        ensure!(
            id == anchor.id && index == anchor.idx,
            "canonical hydration returned a different message"
        );
        ensure!(
            kind == "text",
            "canonical message content must be text, not {kind}"
        );
        let length = usize::try_from(length.context("canonical content has no byte length")?)?;
        if length > *remaining_bytes {
            return Err(Refusal::PayloadTooLarge.into());
        }
        let content = content.context("canonical content was refused by the bounded projection")?;
        ensure!(
            content.len() == length,
            "canonical byte length differs from its complete content"
        );
        let role = admit_role(role)?;
        let content = admit_exact_text(content)?;
        content_bytes += length;
        *remaining_bytes -= length;
        messages.push(json!({
            "message_id": id, "message_index": (index as u64) + 1,
            "role": role, "content": content, "is_target": id == target.id,
        }));
    }
    check_budget(started)?;
    Ok(json!({
        "source_path": request.source_path, "source_id": request.source_id,
        "conversation_id": request.conversation_id,
        "message_index": request.message_index, "context": request.context,
        "coordinate_space": "message_index", "content_source": "canonical_archive",
        "messages": messages, "content_bytes": content_bytes,
        "more_before": more_before, "more_after": more_after,
        "snapshot_policy": "one_archive_read_transaction_per_view",
        "matches_lexical_snapshot": null, "lexical_freshness": "not_checked",
        "preview_only": false, "maintenance_performed": false,
    }))
}

#[cfg(test)]
#[path = "canonical_tests.rs"]
mod tests;
