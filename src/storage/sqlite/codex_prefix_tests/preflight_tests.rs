//! Watch admission probes must classify conflicts without canonical writes.
use super::*;

type Snapshot = Vec<(&'static str, Vec<String>)>;

fn persisted_snapshot(storage: &FrankenStorage) -> Result<Snapshot> {
    [
        "conversations",
        "messages",
        "meta",
        "conversation_external_tail_lookup",
        "agents",
        "sources",
    ]
    .into_iter()
    .map(|table| {
        let mut rows: Vec<_> = storage
            .raw()
            .query(&format!("SELECT * FROM {table}"))?
            .into_iter()
            .map(|row| format!("{:?}", row.values()))
            .collect();
        rows.sort();
        Ok((table, rows))
    })
    .collect()
}

fn read_only_probe(
    fixture: &Fixture,
    conversation: &Conversation,
) -> Result<Option<CodexCanonicalRefusal>> {
    let before = persisted_snapshot(&fixture.storage)?;
    fixture.storage.raw().execute("PRAGMA query_only = 1")?;
    let result = fixture
        .storage
        .codex_canonical_preflight_refusal(conversation);
    // Starting another transaction proves even an error/refusal ended the
    // probe's snapshot instead of leaving cleanup to an ignored Drop error.
    let mut next = fixture.storage.raw().transaction()?;
    next.rollback()?;
    let after = persisted_snapshot(&fixture.storage)?;
    fixture.storage.raw().execute("PRAGMA query_only = 0")?;
    assert_eq!(after, before, "preflight changed persisted state");
    result
}

#[test]
fn codex_preflight_preserves_legacy_metadata_and_missing_derived_lookup() -> Result<()> {
    for batched in [false, true] {
        for append in [false, true] {
            for missing_lookup in [false, true] {
                let fixture = Fixture::new(3, false, true)?;
                let id = fixture.seed(&fixture.legacy(if append { 2 } else { 3 }))?;
                if missing_lookup {
                    fixture
                        .storage
                        .raw()
                        .execute("DELETE FROM conversation_external_tail_lookup")?;
                }
                let metadata = fixture.metadata_columns(id)?;
                assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
                assert_eq!(fixture.metadata_columns(id)?, metadata);
                assert!(
                    fixture
                        .metadata(id)?
                        .pointer("/cass/codex_prefix_required")
                        .is_none(),
                    "a read-only compatible result cannot perform a legacy upgrade"
                );
                let lookup_count: i64 = fixture.storage.raw().query_row_map(
                    "SELECT COUNT(*) FROM conversation_external_tail_lookup",
                    fparams![],
                    |row| row.get_typed(0),
                )?;
                assert_eq!(lookup_count, i64::from(!missing_lookup));
                assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());

                // Only the existing authoritative writer may publish the
                // prospective protocol marker and any completion receipt.
                let written = fixture.ingest(&fixture.conversation, batched)?;
                assert_eq!(written.conversation_id, id);
                assert_eq!(written.inserted_indices.len(), usize::from(append));
                assert_eq!(
                    fixture.metadata(id)?.pointer("/cass/codex_prefix_required"),
                    Some(&serde_json::Value::Bool(true))
                );
                assert_eq!(
                    fixture.storage.source_ingest_ledger_entries()?.len(),
                    usize::from(batched)
                );
            }
        }
    }
    Ok(())
}

#[test]
fn codex_preflight_returns_only_typed_exact_history_refusals() -> Result<()> {
    for case in ["projection", "boundary", "protocol"] {
        let fixture = Fixture::new(3, false, true)?;
        let (id, incoming) = match case {
            "projection" => {
                let mut legacy = fixture.legacy(2);
                legacy.messages[0].content = "retained canonical variant".to_owned();
                (fixture.seed(&legacy)?, fixture.conversation.clone())
            }
            "boundary" => {
                let mut legacy = fixture.legacy(3);
                let mut extra = legacy.messages[2].clone();
                extra.idx = 3;
                extra.content = "retained row beyond the parsed boundary".to_owned();
                legacy.messages.push(extra);
                (fixture.seed(&legacy)?, fixture.conversation.clone())
            }
            "protocol" => (fixture.seed(&fixture.conversation)?, fixture.legacy(3)),
            _ => unreachable!(),
        };
        // Known legacy conflicts must also be discoverable without the
        // derived cache; the probe must not populate it as a side effect.
        fixture
            .storage
            .raw()
            .execute("DELETE FROM conversation_external_tail_lookup")?;
        let refusal = read_only_probe(&fixture, &incoming)?
            .with_context(|| format!("{case}: expected a known canonical refusal"))?;
        assert_eq!(refusal.provider, StablePrefixProvider::Codex);
        assert_eq!(refusal.conversation_id, id);
        assert_eq!(refusal.source_path, incoming.source_path);
        assert_eq!(refusal.external_id, incoming.external_id);
        match case {
            "projection" => assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::ProjectionMismatch(0)
            )),
            "boundary" => assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::HistoryBeyondPrefix
            )),
            "protocol" => assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::PrefixRequired
            )),
            _ => unreachable!(),
        }
    }
    Ok(())
}

fn scan_compressed(fixture: &Fixture, packed: &Path, decoded: &str) -> Result<Conversation> {
    std::fs::write(packed, zstd::bulk::compress(decoded.as_bytes(), 3)?)?;
    let ctx = ScanContext::with_roots(
        fixture._directory.path().join("cass"),
        vec![ScanRoot::local(packed.to_owned())],
        None,
    );
    let scanned = crate::connectors::codex::CodexConnector::new().scan(&ctx)?;
    assert_eq!(scanned.len(), 1);
    let incoming = crate::indexer::persist::map_to_internal(&scanned[0]);
    assert_eq!(incoming.source_path, packed);
    assert!(
        incoming
            .metadata_json
            .pointer("/cass/codex_compressed_rollout")
            .is_some()
    );
    Ok(incoming)
}

#[test]
fn gh602_compression_refusals_preserve_history_and_publication_state() -> Result<()> {
    use std::fs;

    for case in [
        "rewritten",
        "shorter",
        "wrong-path",
        "plain-returned",
        "dangling-link",
        "missing-proof",
        "canonical-changed",
    ] {
        let fixture = Fixture::new(3, false, true)?;
        let id = fixture.seed(&fixture.conversation)?;
        let plain = &fixture.conversation.source_path;
        let retained = plain.with_extension("retained");
        fs::rename(plain, &retained)?;
        let original = fs::read_to_string(&retained)?;
        let decoded = match case {
            "rewritten" => original.replace("canonical prefix message 2", "changed final turn"),
            "shorter" => original.split_inclusive('\n').take(2).collect(),
            _ => original,
        };
        let packed = if case == "wrong-path" {
            plain.with_file_name("rollout-unrelated.jsonl.zst")
        } else {
            plain.with_extension("jsonl.zst")
        };
        let mut incoming = scan_compressed(&fixture, &packed, &decoded)?;
        assert_eq!(
            incoming.messages.len(),
            if case == "shorter" { 2 } else { 3 }
        );
        if case == "wrong-path" {
            // A different rollout filename must fail even with the same external key.
            incoming
                .external_id
                .clone_from(&fixture.conversation.external_id);
        } else {
            assert_eq!(incoming.external_id, fixture.conversation.external_id);
        }
        if matches!(
            case,
            "plain-returned" | "dangling-link" | "missing-proof" | "canonical-changed"
        ) {
            assert!(read_only_probe(&fixture, &incoming)?.is_none(), "{case}");
            match case {
                "plain-returned" => fs::rename(&retained, plain)?,
                "dangling-link" => std::os::unix::fs::symlink("missing-rollout", plain)?,
                "missing-proof" => {
                    incoming.metadata_json["cass"]
                        .as_object_mut()
                        .unwrap()
                        .remove("codex_compressed_rollout");
                }
                "canonical-changed" => {
                    fixture.storage.raw().execute_compat(
                        "UPDATE messages SET content = 'changed after preflight'
                         WHERE conversation_id = ?1 AND idx = 2",
                        fparams![id],
                    )?;
                }
                _ => unreachable!(),
            }
        }
        let refusal = read_only_probe(&fixture, &incoming)?
            .with_context(|| format!("{case}: preflight missed compressed history conflict"))?;
        let check_refusal = |refusal: &CodexCanonicalRefusal| {
            use CodexCanonicalRefusalReason::{
                HistoryBeyondPrefix, PrefixRequired, ProjectionMismatch,
            };
            assert_eq!(refusal.provider, StablePrefixProvider::Codex);
            assert_eq!(refusal.conversation_id, id);
            assert_eq!(refusal.source_path, packed);
            assert_eq!(refusal.external_id, fixture.conversation.external_id);
            match case {
                "rewritten" | "canonical-changed" => {
                    assert!(matches!(refusal.reason, ProjectionMismatch(2)), "{case}");
                }
                "shorter" => assert!(matches!(refusal.reason, HistoryBeyondPrefix)),
                _ => assert!(matches!(refusal.reason, PrefixRequired), "{case}"),
            }
        };
        check_refusal(&refusal);
        let before = persisted_snapshot(&fixture.storage)?;
        for batched in [false, true] {
            let error = fixture
                .ingest(&incoming, batched)
                .err()
                .with_context(|| format!("{case}: writer accepted invalid compression"))?;
            let rejected = error
                .downcast_ref::<CodexCanonicalRefusal>()
                .with_context(|| format!("{case}: lost typed refusal: {error:#}"))?;
            check_refusal(rejected);
            assert_eq!(persisted_snapshot(&fixture.storage)?, before, "{case}");
        }
    }
    Ok(())
}

#[test]
fn gh602_compression_requires_contiguous_slices_and_guards_future_replays() -> Result<()> {
    use std::fs;

    let fixture = Fixture::new(3, false, true)?;
    let id = fixture.seed(&fixture.conversation)?;
    let plain = &fixture.conversation.source_path;
    let packed = plain.with_extension("jsonl.zst");
    let mut decoded = fs::read_to_string(plain)?;
    fs::rename(plain, plain.with_extension("retained"))?;
    decoded.push_str(r#"{"type":"response_item","timestamp":"2026-11-23T12:00:03Z","payload":{"role":"user","content":"appended turn"}}
"#);
    let mut first = scan_compressed(&fixture, &packed, &decoded)?;
    assert_eq!(first.external_id, fixture.conversation.external_id);
    assert_eq!(first.messages.len(), 4);
    let whole = first.clone();
    let mut last = first.clone();
    last.messages = first.messages.split_off(2);

    // A final slice that agrees locally cannot attest to the skipped rows.
    // Even its brand-new message and completion must roll back.
    // The read-only overlap pass still needs to check later slices before
    // any write, but must not authorize a lexical checkpoint for this one.
    assert!(read_only_probe(&fixture, &last)?.is_none());
    let (refusal, moving) = fixture.storage.codex_canonical_preflight(&last)?;
    assert!(refusal.is_none());
    assert!(!moving);
    let before = persisted_snapshot(&fixture.storage)?;
    for batched in [false, true] {
        let error = fixture
            .ingest(&last, batched)
            .err()
            .context("final slice alone changed the canonical path")?;
        assert!(matches!(
            error
                .downcast_ref::<CodexCanonicalRefusal>()
                .map(|refusal| &refusal.reason),
            Some(CodexCanonicalRefusalReason::PrefixRequired)
        ));
        assert_eq!(persisted_snapshot(&fixture.storage)?, before);
    }

    let part = fixture.ingest(&first, false)?;
    assert!(!part.workspace_changed);
    assert!(part.inserted_indices.is_empty());
    assert_eq!(
        &fixture.storage.list_conversations(2, 0)?[0].source_path,
        plain
    );
    let (refusal, moving) = fixture.storage.codex_canonical_preflight(&last)?;
    assert!(refusal.is_none());
    assert!(moving);
    let result = fixture
        .storage
        .insert_conversations_batched_with_analytics(&[(fixture.agent, None, &last)], false)?;
    assert!(result[0].workspace_changed);
    assert_eq!(result[0].conversation_id, id);
    assert_eq!(result[0].inserted_indices, [3]);
    assert_eq!(
        fixture.storage.list_conversations(2, 0)?[0].source_path,
        packed
    );
    let metadata = fixture.metadata(id)?;
    assert!(metadata.pointer("/cass/codex_stable_prefix").is_none());
    assert!(
        metadata
            .pointer("/cass/codex_compression_progress")
            .is_none()
    );
    assert_eq!(metadata["cass"]["codex_prefix_required"], true);
    assert_eq!(
        metadata["cass"]["codex_compressed_rollout"],
        last.metadata_json["cass"]["codex_compressed_rollout"]
    );

    let rows = fixture.rows(id)?;
    let write_replay = |conversation: &Conversation, batched: bool| -> Result<InsertOutcome> {
        if batched {
            fixture
                .storage
                .insert_conversations_batched_with_analytics(
                    &[(fixture.agent, None, conversation)],
                    false,
                )?
                .pop()
                .context("compressed replay outcome missing")
        } else {
            fixture.ingest(conversation, false)
        }
    };
    for batched in [false, true] {
        // An interrupted replay can be retried in one packet. Its completed
        // proof is unchanged, but its unfinished slice progress must clear.
        write_replay(&first, batched)?;
        assert_eq!(
            fixture.metadata(id)?["cass"]["codex_compression_progress"]["next"],
            2
        );
        let replayed = write_replay(&whole, batched)?;
        assert!(!replayed.workspace_changed);
        assert!(replayed.inserted_indices.is_empty());
        assert!(
            fixture
                .metadata(id)?
                .pointer("/cass/codex_compression_progress")
                .is_none()
        );

        // Restarting from zero replaces the previous boundary even if the
        // next run uses smaller slices. The matching suffix then completes.
        write_replay(&first, batched)?;
        let mut restart = whole.clone();
        restart.messages.truncate(1);
        write_replay(&restart, batched)?;
        let mut remainder = whole.clone();
        remainder.messages = remainder.messages.split_off(1);
        assert!(read_only_probe(&fixture, &remainder)?.is_none());
        let replayed = write_replay(&remainder, batched)?;
        assert_eq!(replayed.conversation_id, id);
        assert!(!replayed.workspace_changed);
        assert!(replayed.inserted_indices.is_empty());
        assert!(
            fixture
                .metadata(id)?
                .pointer("/cass/codex_compression_progress")
                .is_none()
        );
        assert_eq!(fixture.rows(id)?, rows);
    }

    // Once migrated, compressed scans must still agree with the new tail.
    let changed = scan_compressed(
        &fixture,
        &packed,
        &decoded.replace("appended turn", "rewritten turn"),
    )?;
    let before = persisted_snapshot(&fixture.storage)?;
    let refusal =
        read_only_probe(&fixture, &changed)?.context("rewritten replay passed preflight")?;
    assert!(matches!(
        refusal.reason,
        CodexCanonicalRefusalReason::ProjectionMismatch(3)
    ));
    for batched in [false, true] {
        let error = fixture
            .ingest(&changed, batched)
            .err()
            .context("rewritten compressed transcript was accepted")?;
        assert!(matches!(
            error
                .downcast_ref::<CodexCanonicalRefusal>()
                .map(|refusal| &refusal.reason),
            Some(CodexCanonicalRefusalReason::ProjectionMismatch(3))
        ));
        assert_eq!(persisted_snapshot(&fixture.storage)?, before);
    }
    Ok(())
}

#[test]
fn gh593_explicit_reconciliation_accepts_a_compressed_rollout() -> Result<()> {
    use std::fs;

    let needed = |fixture: &Fixture, incoming: &Conversation| {
        with_source_prefix_reconciliation_authorized(true, || {
            fixture
                .storage
                .source_prefix_reconciliation_needed(incoming)
        })
    };
    // The file was compressed after its projection changed: it now has fewer
    // messages than the archive, or a different one.
    for (case, batched) in [
        ("shorter", false),
        ("shorter", true),
        ("rewritten", false),
        ("rewritten", true),
    ] {
        let fixture = Fixture::new(3, false, true)?;
        let id = fixture.seed(&fixture.conversation)?;
        let plain = &fixture.conversation.source_path;
        let retained = plain.with_extension("retained");
        fs::rename(plain, &retained)?;
        let original = fs::read_to_string(&retained)?;
        let decoded: String = match case {
            "shorter" => original.split_inclusive('\n').take(2).collect(),
            _ => original.replace("canonical prefix message 2", "changed final turn"),
        };
        let packed = plain.with_extension("jsonl.zst");
        let incoming = scan_compressed(&fixture, &packed, &decoded)?;
        let before = persisted_snapshot(&fixture.storage)?;

        // Without the flag the archive keeps its rows.
        assert!(
            !fixture
                .storage
                .source_prefix_reconciliation_needed(&incoming)?
        );
        assert!(fixture.ingest(&incoming, batched).is_err());
        // The plain rollout came back: which file is current is not settled.
        fs::rename(&retained, plain)?;
        assert!(!needed(&fixture, &incoming)?);
        let refused = with_source_prefix_reconciliation_authorized(true, || {
            fixture.ingest(&incoming, batched)
        });
        assert!(matches!(
            refused
                .err()
                .context("a returned plain rollout was replaced")?
                .downcast_ref::<CodexCanonicalRefusal>()
                .map(|refusal| &refusal.reason),
            Some(CodexCanonicalRefusalReason::PrefixRequired)
        ));
        fs::rename(plain, &retained)?;
        // The compressed file changed after it was parsed.
        let packed_bytes = fs::read(&packed)?;
        fs::write(&packed, b"another file")?;
        assert!(needed(&fixture, &incoming).is_err());
        fs::write(&packed, packed_bytes)?;
        assert_eq!(persisted_snapshot(&fixture.storage)?, before, "{case}");

        let incoming = scan_compressed(&fixture, &packed, &decoded)?;
        assert!(needed(&fixture, &incoming)?);
        let outcome = with_source_prefix_reconciliation_authorized(true, || {
            fixture.ingest(&incoming, batched)
        })?;
        assert_eq!(outcome.conversation_id, id);
        assert!(!outcome.conversation_inserted);
        assert!(outcome.source_prefix_reconciled);
        let rows = fixture.storage.fetch_messages(id)?;
        assert_eq!(
            rows.iter().map(|row| &row.content).collect::<Vec<_>>(),
            incoming
                .messages
                .iter()
                .map(|message| &message.content)
                .collect::<Vec<_>>(),
            "{case}"
        );
        assert_eq!(
            fixture.storage.list_conversations(2, 0)?[0].source_path,
            packed
        );
        let metadata = fixture.metadata(id)?;
        assert!(metadata.pointer("/cass/codex_stable_prefix").is_none());
        assert_eq!(metadata["cass"]["codex_prefix_required"], true);
        assert_eq!(
            metadata["cass"]["codex_compressed_rollout"],
            incoming.metadata_json["cass"]["codex_compressed_rollout"]
        );

        // From now on an ordinary run accepts the file and changes nothing.
        let settled = persisted_snapshot(&fixture.storage)?;
        assert!(read_only_probe(&fixture, &incoming)?.is_none());
        assert!(!needed(&fixture, &incoming)?);
        let repeat = fixture.ingest(&incoming, batched)?;
        assert!(!repeat.source_prefix_reconciled);
        assert!(repeat.inserted_indices.is_empty() && repeat.updated_indices.is_empty());
        assert_eq!(persisted_snapshot(&fixture.storage)?, settled, "{case}");
    }
    Ok(())
}

#[test]
fn gh593_a_compressed_rollout_reconciles_when_only_a_later_slice_differs() -> Result<()> {
    let fixture = Fixture::new(4, false, true)?;
    let id = fixture.seed(&fixture.conversation)?;
    let plain = &fixture.conversation.source_path;
    let decoded =
        std::fs::read_to_string(plain)?.replace("canonical prefix message 3", "changed final turn");
    std::fs::rename(plain, plain.with_extension("retained"))?;
    let packed = plain.with_extension("jsonl.zst");
    let mut first = scan_compressed(&fixture, &packed, &decoded)?;
    let whole = first.clone();
    let mut last = first.clone();
    last.messages = first.messages.split_off(2);
    let write = |slice: &Conversation| -> Result<InsertOutcome> {
        fixture
            .storage
            .insert_conversations_batched_with_analytics(&[(fixture.agent, None, slice)], false)?
            .pop()
            .context("slice outcome")
    };
    with_source_prefix_reconciliation_authorized(true, || -> Result<()> {
        assert!(
            !fixture
                .storage
                .source_prefix_has_reconcilable_conflict(&first)?
        );
        assert!(
            fixture
                .storage
                .source_prefix_has_reconcilable_conflict(&last)?
        );
        let outcome = with_source_prefix_late_slice_conflict_proven(true, || write(&first))?;
        assert!(outcome.source_prefix_reconciled);
        // An interruption here must not look like a finished rollout.
        assert_eq!(
            fixture.metadata(id)?["cass"]["codex_compression_progress"]["next"],
            2
        );
        let outcome = write(&last)?;
        assert!(!outcome.source_prefix_reconciled);
        assert_eq!(outcome.inserted_indices, [2, 3]);
        Ok(())
    })?;
    let rows = fixture.storage.fetch_messages(id)?;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].content, whole.messages[3].content);
    assert!(
        fixture
            .metadata(id)?
            .pointer("/cass/codex_compression_progress")
            .is_none()
    );
    assert!(read_only_probe(&fixture, &whole)?.is_none());
    Ok(())
}

#[test]
fn codex_preflight_uses_exact_external_identity_and_allows_path_aliases() -> Result<()> {
    let fixture = Fixture::new(3, false, true)?;
    let id = fixture.seed(&fixture.legacy(2))?;
    let mut alias = fixture.conversation.clone();
    alias.source_path = fixture._directory.path().join("same-session-alias.jsonl");
    alias.metadata_json["cass"]["codex_stable_prefix"]["source_path"] =
        serde_json::to_value(&alias.source_path)?;
    assert!(read_only_probe(&fixture, &alias)?.is_none());
    let append = fixture.ingest(&alias, true)?;
    assert_eq!(append.conversation_id, id);
    assert_eq!(append.inserted_indices, [2]);

    // A genuinely differing retained message is a known refusal only for
    // this source+agent+external identity, even if another packet shares path.
    fixture.storage.raw().execute_compat(
        "UPDATE messages SET content = 'retained differing row'
         WHERE conversation_id = ?1 AND idx = 0",
        fparams![id],
    )?;
    let refusal = read_only_probe(&fixture, &alias)?.context("alias lost exact identity")?;
    assert_eq!(refusal.conversation_id, id);
    assert_eq!(refusal.source_path, alias.source_path);
    for field in ["source", "agent", "external", "missing-external"] {
        let mut other = fixture.conversation.clone();
        match field {
            "source" => {
                other.source_id = "remote-preflight-fixture".to_owned();
                other.origin_host = Some("remote-preflight-fixture".to_owned());
                other.metadata_json["cass"]["origin"] =
                    serde_json::json!({"kind": "ssh", "host": "remote-preflight-fixture"});
                assert_ne!(
                    normalized_conversation_for_storage(&other).source_id,
                    fixture.conversation.source_id
                );
            }
            "agent" => other.agent_slug = "claude_code".to_owned(),
            "external" => other.external_id = Some("different-session".to_owned()),
            "missing-external" => other.external_id = None,
            _ => unreachable!(),
        }
        assert!(read_only_probe(&fixture, &other)?.is_none(), "{field}");
    }
    Ok(())
}

#[test]
fn codex_preflight_preserves_ordinary_packets_and_rejects_malformed_unknown_prefixes() -> Result<()>
{
    let fixture = Fixture::new(3, false, true)?;
    fixture.seed(&fixture.legacy(2))?;
    assert!(read_only_probe(&fixture, &fixture.legacy(3))?.is_none());
    for case in [
        "proof",
        "schema",
        "provider",
        "path",
        "ambiguous-providers",
        "repeated-index",
        "outside-index",
    ] {
        for unknown_identity in [false, true] {
            let mut malformed = fixture.conversation.clone();
            if unknown_identity {
                malformed.external_id = None;
            }
            match case {
                "proof" => {
                    malformed.metadata_json["cass"]["codex_stable_prefix"] =
                        serde_json::json!("not a receipt");
                }
                "schema" => {
                    malformed.metadata_json["cass"]["codex_stable_prefix"]["schema_version"] =
                        serde_json::json!(2);
                }
                "provider" => {
                    malformed.metadata_json["cass"]["codex_stable_prefix"]["provider"] =
                        serde_json::json!("claude_code");
                }
                "path" => {
                    malformed.metadata_json["cass"]["codex_stable_prefix"]["source_path"] =
                        serde_json::json!("/foreign/prefix-source.jsonl");
                }
                "ambiguous-providers" => {
                    let mut foreign =
                        malformed.metadata_json["cass"]["codex_stable_prefix"].clone();
                    foreign["provider"] = serde_json::json!("claude_code");
                    malformed.metadata_json["cass"]["claude_stable_prefix"] = foreign;
                }
                "repeated-index" => malformed.messages[1].idx = malformed.messages[0].idx,
                "outside-index" => malformed.messages[2].idx = 3,
                _ => unreachable!(),
            }
            let error = read_only_probe(&fixture, &malformed)
                .err()
                .context("malformed prefix became a no-known-conflict result")?;
            assert!(
                error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
                "{case}"
            );
        }
    }
    Ok(())
}

#[test]
fn codex_preflight_metadata_checks_keep_binary_precedence_and_output_budget() -> Result<()> {
    let mut at_limit = serde_json::json!({"padding": ""});
    let overhead = at_limit.to_string().len();
    at_limit["padding"] =
        serde_json::json!("x".repeat(MAX_SOURCE_PREFIX_METADATA_BYTES - overhead));
    let at_limit = at_limit.to_string();
    assert_eq!(at_limit.len(), MAX_SOURCE_PREFIX_METADATA_BYTES);
    let cases = [
        (
            "json-invalid",
            Some("INVALID_CANONICAL_JSON".to_owned()),
            None,
        ),
        (
            "binary-invalid",
            Some("{\"legacy_archive\":true}".to_owned()),
            Some(vec![0xc1]),
        ),
        (
            "combined-oversize",
            Some(" ".repeat(MAX_SOURCE_PREFIX_METADATA_BYTES / 2)),
            Some(vec![0; MAX_SOURCE_PREFIX_METADATA_BYTES / 2 + 1]),
        ),
        ("root-array", Some("[]".to_owned()), None),
        ("output-budget", Some(at_limit), None),
    ];
    for (case, json, binary) in cases {
        for divergent in [false, true] {
            let fixture = Fixture::new(3, false, true)?;
            let mut legacy = fixture.legacy(2);
            if divergent {
                legacy.messages[0].content = "also differs from the incoming projection".to_owned();
            }
            let id = fixture.seed(&legacy)?;
            fixture.replace_metadata(id, json.as_deref(), binary.as_deref())?;
            let error = read_only_probe(&fixture, &fixture.conversation)
                .err()
                .with_context(|| format!("{case}: invalid metadata became compatible"))?;
            assert!(
                error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
                "{case}"
            );
            let expected = match case {
                "json-invalid" => "JSON metadata",
                "binary-invalid" => "MessagePack metadata",
                "root-array" => "non-object",
                _ => "byte budget",
            };
            assert!(error.to_string().contains(expected), "{case}: {error:#}");
        }
    }
    // Valid binary metadata remains authoritative even when JSON disagrees.
    let fixture = Fixture::new(3, false, true)?;
    let id = fixture.seed(&fixture.legacy(2))?;
    let binary = rmp_serde::to_vec(&serde_json::json!({"legacy_archive": true}))?;
    fixture.replace_metadata(id, Some("INVALID_CANONICAL_JSON"), Some(&binary))?;
    assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
    Ok(())
}

#[test]
fn codex_preflight_success_cannot_bypass_a_later_canonical_conflict() -> Result<()> {
    for batched in [false, true] {
        let fixture = Fixture::new(3, false, true)?;
        let id = fixture.seed(&fixture.legacy(2))?;
        assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
        fixture.storage.raw().execute_compat(
            "UPDATE messages SET content = 'changed after the read-only snapshot'
             WHERE conversation_id = ?1 AND idx = 0",
            fparams![id],
        )?;
        let before = persisted_snapshot(&fixture.storage)?;
        let error = fixture
            .ingest(&fixture.conversation, batched)
            .err()
            .context("an earlier compatible probe bypassed the write guard")?;
        assert!(matches!(
            error
                .downcast_ref::<CodexCanonicalRefusal>()
                .map(|refusal| &refusal.reason),
            Some(CodexCanonicalRefusalReason::ProjectionMismatch(0))
        ));
        assert_eq!(persisted_snapshot(&fixture.storage)?, before);
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    }
    Ok(())
}

#[test]
fn codex_preflight_and_writers_reject_a_raced_foreign_derived_lookup() -> Result<()> {
    for provider in StablePrefixProvider::ALL {
        for batched in [false, true] {
            for foreign_dimension in ["source", "agent", "external", "stale-external"] {
                let fixture = Fixture::for_provider(3, false, true, provider)?;
                let id = fixture.seed(&fixture.legacy(2))?;
                let mut foreign = fixture.legacy(2);
                foreign.source_path = fixture._directory.path().join("foreign-session.jsonl");
                foreign.messages[0].content = "foreign retained canonical data".to_owned();
                let mut foreign_agent = fixture.agent;
                match foreign_dimension {
                    "source" => {
                        foreign.source_id = "remote-foreign-fixture".to_owned();
                        foreign.origin_host = Some("remote-foreign-fixture".to_owned());
                    }
                    "agent" => {
                        let foreign_slug = match provider {
                            StablePrefixProvider::Codex => "claude_code",
                            _ => "codex",
                        };
                        foreign.agent_slug = foreign_slug.to_owned();
                        foreign_agent = fixture.storage.ensure_agent(&Agent {
                            id: None,
                            slug: foreign_slug.to_owned(),
                            name: foreign_slug.to_owned(),
                            version: None,
                            kind: AgentKind::Cli,
                        })?;
                    }
                    "external" | "stale-external" => {
                        foreign.external_id = Some("foreign-external".to_owned());
                    }
                    _ => unreachable!(),
                }
                let foreign_id = fixture
                    .storage
                    .insert_conversation_tree_with_analytics(foreign_agent, None, &foreign, false)?
                    .conversation_id;
                assert_ne!(foreign_id, id);
                assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
                let lookup_key = conversation_external_lookup_key(
                    &fixture.conversation.source_id,
                    fixture.agent,
                    fixture.conversation.external_id.as_deref().unwrap(),
                );
                if foreign_dimension == "stale-external" {
                    fixture.storage.raw().execute_compat(
                        "UPDATE conversations SET external_id = 'rekeyed-session' WHERE id = ?1",
                        fparams![id],
                    )?;
                } else {
                    fixture.storage.raw().execute_compat(
                        "UPDATE conversation_external_tail_lookup
                         SET conversation_id = ?1 WHERE lookup_key = ?2",
                        fparams![foreign_id, lookup_key.as_str()],
                    )?;
                }
                let before = persisted_snapshot(&fixture.storage)?;
                // The last preflight succeeded. The actual writer must still
                // reject an ID that no longer represents the exact canonical key.
                let error = fixture
                    .ingest(&fixture.conversation, batched)
                    .err()
                    .context("a stale preflight admitted a foreign canonical target")?;
                assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_none());
                assert!(
                    error.to_string().contains("exact external identity"),
                    "{error:#}"
                );
                assert_eq!(persisted_snapshot(&fixture.storage)?, before);

                if provider == StablePrefixProvider::Codex {
                    let error = read_only_probe(&fixture, &fixture.conversation)
                        .err()
                        .context("a misbound cache became an isolatable history conflict")?;
                    assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_none());
                    assert!(
                        error.to_string().contains("exact canonical identity"),
                        "{error:#}"
                    );
                } else {
                    // This Codex-only probe makes no conclusion for other providers,
                    // including after its generalized write guard rejected.
                    assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
                }
                assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
            }
        }
    }
    Ok(())
}

#[test]
fn codex_preflight_query_failure_is_terminal_and_ends_the_snapshot() -> Result<()> {
    let fixture = Fixture::new(3, false, true)?;
    fixture.seed(&fixture.legacy(2))?;
    fixture.storage.raw().execute(
        "ALTER TABLE conversation_external_tail_lookup RENAME TO preflight_missing_lookup",
    )?;
    let error = fixture
        .storage
        .codex_canonical_preflight_refusal(&fixture.conversation)
        .err()
        .context("a missing canonical lookup table was silently ignored")?;
    assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_none());
    let mut next = fixture.storage.raw().transaction()?;
    next.rollback()?;
    fixture.storage.raw().execute(
        "ALTER TABLE preflight_missing_lookup RENAME TO conversation_external_tail_lookup",
    )?;
    assert!(read_only_probe(&fixture, &fixture.conversation)?.is_none());
    Ok(())
}

#[test]
fn codex_preflight_preserves_foreign_provider_error_precedence() -> Result<()> {
    for batched in [false, true] {
        for prefix in [false, true] {
            let fixture = Fixture::new(3, false, true)?;
            let mut legacy = fixture.legacy(2);
            legacy.messages[0].content = "also conflicts with the source projection".to_owned();
            let id = fixture.seed(&legacy)?;
            fixture.replace_metadata(
                id,
                Some(r#"{"cass":{"codex_prefix_required":true,"claude_prefix_required":true}}"#),
                None,
            )?;
            let incoming = if prefix {
                fixture.conversation.clone()
            } else {
                fixture.legacy(3)
            };
            let error = read_only_probe(&fixture, &incoming)
                .err()
                .context("foreign canonical provider became a known refusal")?;
            assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_none());
            assert!(
                error.to_string().contains("prefix provider differs"),
                "{error:#}"
            );
            let before = persisted_snapshot(&fixture.storage)?;
            let error = fixture
                .ingest(&incoming, batched)
                .err()
                .context("writer accepted another provider's canonical requirement")?;
            assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_none());
            assert!(
                error.to_string().contains("prefix provider differs"),
                "{error:#}"
            );
            assert_eq!(persisted_snapshot(&fixture.storage)?, before);
        }
    }
    Ok(())
}

#[test]
fn codex_preflight_does_not_certify_claude_or_weaken_its_write_guard() -> Result<()> {
    for batched in [false, true] {
        let fixture = Fixture::for_provider(3, false, true, StablePrefixProvider::ClaudeCode)?;
        let id = fixture.seed(&fixture.legacy(2))?;
        let mut alias = fixture.conversation.clone();
        alias.source_path = fixture
            ._directory
            .path()
            .join("same-claude-session-alias.jsonl");
        alias.metadata_json["cass"]["claude_stable_prefix"]["source_path"] =
            serde_json::to_value(&alias.source_path)?;
        assert!(read_only_probe(&fixture, &alias)?.is_none());
        let append = fixture.ingest(&alias, batched)?;
        assert_eq!(append.conversation_id, id);
        assert_eq!(append.inserted_indices, [2]);
        let metadata = fixture.metadata(id)?;
        assert_eq!(
            metadata.pointer("/cass/claude_prefix_required"),
            Some(&serde_json::Value::Bool(true))
        );
        assert!(metadata.pointer("/cass/codex_prefix_required").is_none());

        for case in ["divergent", "ordinary", "substituted", "unsupported-agent"] {
            let mut incoming = alias.clone();
            match case {
                "divergent" => {
                    incoming.messages[0].content = "a different Claude canonical turn".to_owned();
                }
                "ordinary" => incoming = fixture.legacy(3),
                "substituted" => {
                    incoming.metadata_json["cass"]["claude_stable_prefix"]["provider"] =
                        serde_json::json!("codex");
                }
                "unsupported-agent" => incoming.agent_slug = "unsupported-prefix-agent".to_owned(),
                _ => unreachable!(),
            }
            // A Codex-scoped probe must not claim authority for Claude or
            // another agent, even when the authoritative writer will reject.
            assert!(read_only_probe(&fixture, &incoming)?.is_none(), "{case}");
            let before = persisted_snapshot(&fixture.storage)?;
            let error = fixture
                .ingest(&incoming, batched)
                .err()
                .with_context(|| format!("{case}: Claude write guard was bypassed"))?;
            if case == "divergent" || case == "ordinary" {
                let refusal = error
                    .downcast_ref::<CodexCanonicalRefusal>()
                    .context("Claude canonical refusal lost its provider")?;
                assert_eq!(refusal.provider, StablePrefixProvider::ClaudeCode);
                assert_eq!(refusal.conversation_id, id);
                assert_eq!(refusal.source_path, incoming.source_path);
                match case {
                    "divergent" => assert!(matches!(
                        refusal.reason,
                        CodexCanonicalRefusalReason::ProjectionMismatch(0)
                    )),
                    "ordinary" => assert!(matches!(
                        refusal.reason,
                        CodexCanonicalRefusalReason::PrefixRequired
                    )),
                    _ => unreachable!(),
                }
            } else {
                assert!(
                    error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
                    "{case}"
                );
            }
            assert_eq!(persisted_snapshot(&fixture.storage)?, before, "{case}");
        }
    }
    Ok(())
}
