//! Reconcile a previously prefix-admitted Codex rollout with its strict,
//! closed-file replacement. No source-path lookup may establish identity.
use super::*;
use crate::connectors::codex::{self, StablePrefixProvider};

const PROOF: &str = "codex_compressed_rollout";
const PROGRESS: &str = "codex_compression_progress";
const PROVIDER: StablePrefixProvider = StablePrefixProvider::Codex;

pub(super) fn has_proof(conv: &Conversation) -> bool {
    conv.agent_slug == "codex" && conv.metadata_json["cass"].get(PROOF).is_some()
}

/// Messages in the complete projection of a compressed rollout, checked
/// against the file as it is now. None when `conv` carries no such proof.
pub(super) fn projected_messages(conv: &Conversation) -> Result<Option<usize>> {
    if !has_proof(conv) {
        return Ok(None);
    }
    codex::compressed_rollout_message_count(&conv.metadata_json, &conv.source_path)
}

pub(super) fn finishes_move(conv: &Conversation, metadata: &serde_json::Value) -> bool {
    has_proof(conv)
        && metadata["cass"].get(PROOF).is_none()
        && prior_slices_complete(conv, metadata)
        && conv.messages.last().is_some_and(|msg| {
            msg.idx.checked_add(1) == conv.metadata_json["cass"][PROOF]["message_count"].as_i64()
        })
}

// Full-source read-only preflight compares all slices before any write. It
// may check a suffix without progress, but cannot authorize moving its path.
fn prior_slices_complete(conv: &Conversation, metadata: &serde_json::Value) -> bool {
    conv.messages.first().is_some_and(|first| {
        first.idx == 0
            || (first.idx > 0
                && metadata["cass"][PROGRESS]["snapshot"] == conv.metadata_json["cass"][PROOF]
                && metadata["cass"][PROGRESS]["next"].as_i64() == Some(first.idx))
    })
}

/// None retains the ordinary typed PrefixRequired refusal. Bad evidence,
/// failed filesystem probes and database errors remain terminal.
pub(super) fn admit(
    tx: &FrankenTransaction<'_>,
    id: i64,
    conv: &Conversation,
    metadata: &serde_json::Value,
) -> Result<Option<usize>> {
    if !has_proof(conv) || conv.external_id.as_deref().is_none_or(str::is_empty) {
        return Ok(None);
    }
    if let Some(required) = metadata["cass"].get(PROVIDER.requirement_key()) {
        anyhow::ensure!(
            required.as_bool() == Some(true),
            "invalid Codex prefix requirement"
        );
    }
    let Some(path): Option<String> = tx.query_row_map(
        "SELECT source_path FROM conversations WHERE id = ?1",
        fparams![id],
        |row| row.get_typed(0),
    )?
    else {
        return Ok(None);
    };
    let plain = conv.source_path.with_extension("");
    let replay = Path::new(&path) == conv.source_path && metadata["cass"].get(PROOF).is_some();
    if !replay && (Path::new(&path) != plain || metadata["cass"].get(PROOF).is_some()) {
        return Ok(None);
    }
    if !replay {
        // try_exists follows links, so it would misclassify a dangling link
        // as an absent sibling. Only an actual ENOENT authorizes a move.
        match fs::symlink_metadata(&plain) {
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("check retired Codex rollout"),
        }
    }
    if let Some(previous) = codex::metadata_receipt(metadata)? {
        previous.validate_shape()?;
        if previous.source_path != plain || previous.provider != PROVIDER || replay {
            return Ok(None);
        }
    }
    let Some(count) =
        codex::compressed_rollout_message_count(&conv.metadata_json, &conv.source_path)?
    else {
        return Ok(None);
    };
    let Some(first) = conv
        .messages
        .first()
        .and_then(|msg| usize::try_from(msg.idx).ok())
    else {
        return Ok(None);
    };
    if first.saturating_add(conv.messages.len()) > count
        || !conv
            .messages
            .iter()
            .enumerate()
            .all(|(offset, msg)| usize::try_from(msg.idx).ok() == Some(first + offset))
    {
        return Ok(None);
    }
    Ok(Some(count))
}

/// A final slice alone cannot authorize a path change. Each earlier write
/// must have compared a contiguous slice from the same opened snapshot.
/// Restarting from zero replaces any interrupted attempt.
pub(super) fn publish(tx: &FrankenTransaction<'_>, id: i64, conv: &Conversation) -> Result<bool> {
    let mut metadata = franken_source_integrity_metadata(tx, id)?;
    let cass = &metadata["cass"];
    if cass.get(PROVIDER.metadata_key()).is_none() && cass.get(PROVIDER.requirement_key()).is_none()
    {
        // Compressed on first import. No prefix protocol to migrate.
        return Ok(false);
    }
    let refused = || {
        CodexCanonicalRefusal::new(
            PROVIDER,
            conv,
            id,
            CodexCanonicalRefusalReason::PrefixRequired,
        )
    };
    let count = admit(tx, id, conv, &metadata)?.ok_or_else(refused)?;
    let first = usize::try_from(conv.messages[0].idx)?;
    let next = first + conv.messages.len();
    let proof = &conv.metadata_json["cass"][PROOF];
    if !prior_slices_complete(conv, &metadata) {
        return Err(refused().into());
    }
    let moved = finishes_move(conv, &metadata);
    if !moved
        && first == 0
        && next == count
        && cass.get(PROOF) == Some(proof)
        && cass.get(PROGRESS).is_none()
    {
        return Ok(false);
    }
    let cass = metadata["cass"]
        .as_object_mut()
        .context("invalid Codex protocol metadata")?;
    if next == count {
        cass.remove(PROGRESS);
        cass.remove(PROVIDER.metadata_key());
        // Keep future replays on the exact overlap path. Ordinary, unproven
        // packets must never acquire append authority through compression.
        cass.insert(PROVIDER.requirement_key().into(), true.into());
        cass.insert(PROOF.into(), proof.clone());
    } else {
        cass.insert(
            PROGRESS.into(),
            serde_json::json!({"snapshot":proof, "next":next}),
        );
    }
    let (json, binary) = franken_metadata_insert_payload(&metadata)?;
    ensure_source_prefix_metadata_budget(json.as_deref(), binary.as_deref())?;
    let updated = tx.execute_compat(
        "UPDATE conversations SET metadata_json = ?1, metadata_bin = ?2,
             source_path = COALESCE(?3, source_path) WHERE id = ?4",
        fparams![
            json.as_deref(),
            binary.as_deref(),
            moved.then(|| path_to_string(&conv.source_path)),
            id
        ],
    )?;
    anyhow::ensure!(updated == 1, "Codex compression target disappeared");
    if moved {
        record_semantic_conversation_changes(tx, &[id], true)?;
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
    }
    Ok(moved)
}
