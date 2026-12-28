//! GH #559: receipt admission must agree with actual legacy canonical rows.
#![cfg(unix)]

use super::*;
use crate::connectors::codex::StablePrefixProvider;
use crate::connectors::{Connector, ScanContext, ScanRoot};

struct Fixture {
    _directory: tempfile::TempDir,
    storage: FrankenStorage,
    agent: i64,
    /// What the connector read, before redaction.
    raw: crate::connectors::NormalizedConversation,
    conversation: Conversation,
}

impl Fixture {
    fn new(count: usize, repeated: bool, timestamps: bool) -> Result<Self> {
        Self::for_provider(
            count,
            repeated,
            timestamps,
            crate::connectors::codex::StablePrefixProvider::Codex,
        )
    }

    fn for_provider(
        count: usize,
        repeated: bool,
        timestamps: bool,
        provider: crate::connectors::codex::StablePrefixProvider,
    ) -> Result<Self> {
        Self::with_first_message(count, repeated, timestamps, provider, None)
    }

    fn with_first_message(
        count: usize,
        repeated: bool,
        timestamps: bool,
        provider: StablePrefixProvider,
        first: Option<&str>,
    ) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join(match provider {
            StablePrefixProvider::Codex => "rollout-legacy-admission.jsonl",
            StablePrefixProvider::ClaudeCode => "claude-legacy-admission.jsonl",
            StablePrefixProvider::PiAgent => ".pi/agent/sessions/project/legacy_admission.jsonl",
            StablePrefixProvider::Omp => ".omp/agent/sessions/project/legacy_admission.jsonl",
        });
        std::fs::create_dir_all(source.parent().unwrap())?;
        let mut bytes = String::new();
        if matches!(
            provider,
            StablePrefixProvider::PiAgent | StablePrefixProvider::Omp
        ) {
            bytes.push_str(
                &serde_json::json!({
                    "type":"session", "id":"pi-family-canonical-prefix", "version":3
                })
                .to_string(),
            );
            bytes.push('\n');
        }
        for idx in 0..count {
            let content = if let Some(text) = first.filter(|_| idx == 0) {
                text.to_owned()
            } else if repeated {
                "repeat the same legitimate record".to_owned()
            } else {
                format!("canonical prefix message {idx}")
            };
            let mut record = match provider {
                StablePrefixProvider::Codex => serde_json::json!({
                    "type": "response_item",
                    "payload": {"role": "user", "content": content}
                }),
                StablePrefixProvider::ClaudeCode => serde_json::json!({
                    "type": "user", "uuid": format!("claude-prefix-{idx}"),
                    "message": {"role": "user", "content": content}
                }),
                StablePrefixProvider::PiAgent | StablePrefixProvider::Omp => serde_json::json!({
                    "type": "message", "id": format!("pi-prefix-{idx}"),
                    "message": {"role": "user", "content": content}
                }),
            };
            if first.is_some() && provider == StablePrefixProvider::ClaudeCode {
                record["sessionId"] = serde_json::json!("legacy-redaction");
                if idx == 1 {
                    record["type"] = serde_json::json!("assistant");
                    record["message"]["role"] = serde_json::json!("assistant");
                }
            }
            if timestamps {
                let second = if repeated { 0 } else { idx };
                record["timestamp"] = serde_json::json!(format!("2026-11-23T12:00:{second:02}Z"));
            }
            bytes.push_str(&record.to_string());
            bytes.push('\n');
        }
        std::fs::write(&source, bytes)?;
        if first.is_some() && provider == StablePrefixProvider::ClaudeCode {
            // Only inactive sources can prove EOF. A freshly written input
            // would make even the positive cases exercise partial refusal.
            let idle = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
            fs::File::options()
                .write(true)
                .open(&source)?
                .set_modified(idle)?;
        }
        let ctx = ScanContext::with_roots(
            directory.path().join("cass"),
            vec![ScanRoot::local(source)],
            None,
        );
        let mut normalized = match provider {
            StablePrefixProvider::Codex => {
                crate::connectors::codex::CodexConnector::new().scan(&ctx)?
            }
            StablePrefixProvider::ClaudeCode => {
                crate::connectors::claude_code::ClaudeCodeConnector::new().scan(&ctx)?
            }
            StablePrefixProvider::PiAgent => {
                crate::connectors::pi_agent::PiAgentConnector::new().scan(&ctx)?
            }
            StablePrefixProvider::Omp => crate::connectors::omp::OmpConnector::new().scan(&ctx)?,
        };
        assert_eq!(normalized.len(), 1);
        let raw = normalized.remove(0);
        let conversation = crate::indexer::persist::map_to_internal(&raw);
        assert_eq!(conversation.messages.len(), count);
        assert!(source_prefix_packet(&conversation));
        let storage = FrankenStorage::open(&directory.path().join("archive.db"))?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: provider.slug().to_owned(),
            name: provider.slug().to_owned(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        Ok(Self {
            _directory: directory,
            storage,
            agent,
            raw,
            conversation,
        })
    }

    /// The indexer asks before every write and holds the answer until the
    /// packet is stored.
    fn approve(&self, incoming: &Conversation) -> Result<Vec<MaskedRowApproval>> {
        let mut raw = self.raw.clone();
        raw.messages.truncate(incoming.messages.len());
        self.storage
            .approve_masked_rows(std::slice::from_ref(&raw), std::slice::from_ref(incoming))
    }

    fn legacy(&self, count: usize) -> Conversation {
        let mut conversation = self.conversation.clone();
        conversation.messages.truncate(count);
        conversation.metadata_json = serde_json::json!({"legacy_archive": true});
        conversation.ended_at = conversation
            .messages
            .last()
            .and_then(|message| message.created_at);
        conversation
    }

    fn claude_legacy(raw: &str) -> Result<(Self, Conversation)> {
        let fixture =
            Self::with_first_message(2, false, true, StablePrefixProvider::ClaudeCode, Some(raw))?;
        let receipt = source_prefix_receipt(&fixture.conversation)?.context("Claude receipt")?;
        assert!(!receipt.partial);
        assert_eq!(receipt.committed_bytes, receipt.admitted_bytes);
        let mut legacy = fixture.legacy(2);
        legacy.metadata_json["cass"] = serde_json::json!({
            "raw_mirror": {
                "schema_version": 1,
                "source_size_bytes": receipt.committed_bytes,
                "source_content_blake3": receipt.blake3,
            }
        });
        legacy.messages[0].content = raw.to_owned();
        legacy.messages[0].extra_json = serde_json::json!({
            "message": {"role": "user", "content": raw},
            "archive_note": "keep this annotation"
        });
        Ok((fixture, legacy))
    }

    fn seed(&self, conversation: &Conversation) -> Result<i64> {
        let outcome = self.storage.insert_conversation_tree_with_analytics(
            self.agent,
            None,
            conversation,
            false,
        )?;
        assert!(outcome.conversation_inserted);
        assert!(self.storage.source_ingest_ledger_entries()?.is_empty());
        Ok(outcome.conversation_id)
    }

    fn completion(&self) -> SourceIngestLedgerEntry {
        let provider = crate::connectors::codex::StablePrefixProvider::from_slug(
            &self.conversation.agent_slug,
        )
        .expect("fixture provider");
        let mut observation = serde_json::json!({});
        observation[provider.observation_key()] =
            self.conversation.metadata_json["cass"][provider.metadata_key()].clone();
        SourceIngestLedgerEntry {
            key: format!("source_ingest_v1:{}-prefix-regression", provider.slug()),
            observation: observation.to_string(),
        }
    }

    fn ingest(&self, conversation: &Conversation, batched: bool) -> Result<InsertOutcome> {
        if batched {
            let mut outcomes = self.storage.insert_conversations_batched_with_completion(
                &[(self.agent, None, conversation)],
                false,
                Some(&self.completion()),
            )?;
            assert_eq!(outcomes.len(), 1);
            Ok(outcomes.remove(0))
        } else {
            self.storage.insert_conversation_tree_with_analytics(
                self.agent,
                None,
                conversation,
                false,
            )
        }
    }

    fn rows(&self, conversation_id: i64) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(
            self.storage.fetch_messages(conversation_id)?,
        )?)
    }
}

const CLAUDE_ASSIGNMENT: &str = "ordinary control\nDB_PASSWORD=first-opaque-value\npublic: visible";

#[test]
fn claude_prefix_redaction_preserves_ids_metadata_and_repeat_admission() -> Result<()> {
    for (raw, batched) in [
        (CLAUDE_ASSIGNMENT, false),
        (
            "ordinary control\nDB_PASSWORD: |-\n  first-opaque-value\n  second-opaque-value\npublic: visible",
            true,
        ),
    ] {
        let (fixture, mut legacy) = Fixture::claude_legacy(raw)?;
        legacy.title = Some(raw.to_owned());
        let id = fixture.seed(&legacy)?;
        let incoming = &fixture.conversation;
        let before = fixture.storage.fetch_messages(id)?;
        let source = fs::read(&incoming.source_path)?;
        assert!(incoming.messages[0].content.contains("[REDACTED]"));
        assert!(incoming.messages[0].content.contains("public: visible"));
        let approvals = fixture.approve(incoming)?;
        assert!(matches!(approvals.as_slice(), [one] if one.exposed() && one.changes_title()));
        assert_eq!(fixture.storage.fetch_messages(id)?[0].content, raw);
        let outcome = fixture.ingest(incoming, batched)?;
        drop(approvals);
        assert_eq!(outcome.conversation_id, id);
        assert!(!outcome.conversation_inserted);
        assert!(outcome.inserted_indices.is_empty());
        assert_eq!(outcome.updated_indices, [0]);
        let after = fixture.storage.fetch_messages(id)?;
        assert_eq!(after.len(), 2);
        for (old, new) in before.iter().zip(&after) {
            assert!(old.id.is_some());
            assert_eq!(old.id, new.id);
            assert_eq!(old.idx, new.idx);
            assert_eq!(old.created_at, new.created_at);
        }
        assert_eq!(after[0].content, incoming.messages[0].content);
        assert_eq!(after[1].content, before[1].content);
        assert_eq!(after[0].extra_json["archive_note"], "keep this annotation");
        assert!(!after[0].extra_json.to_string().contains("opaque-value"));
        let title: String = fixture.storage.raw().query_row_map(
            "SELECT title FROM conversations WHERE id = ?1",
            fparams![id],
            |row| row.get_typed(0),
        )?;
        assert_eq!(title, after[0].content);
        assert_eq!(
            fixture.storage.source_ingest_ledger_entries()?.len(),
            usize::from(batched)
        );
        let rows = fixture.rows(id)?;
        assert!(fixture.approve(incoming)?.is_empty());
        let repeat = fixture.ingest(incoming, batched)?;
        assert!(repeat.updated_indices.is_empty() && repeat.inserted_indices.is_empty());
        assert_eq!(fixture.rows(id)?, rows);
        assert_eq!(fs::read(&incoming.source_path)?, source);
    }
    Ok(())
}

#[test]
fn claude_prefix_redaction_replaces_v012_projections() -> Result<()> {
    let scalar = "password: |-\n  second-opaque-value";
    let assignment = "DB_PASSWORD=first-opaque-value";
    for (raw, batched) in [
        (format!("{scalar}\n{assignment}\npublic: visible"), true),
        (format!("{assignment}\n{scalar}\npublic: visible"), false),
    ] {
        let (fixture, mut legacy) = Fixture::claude_legacy(&raw)?;
        let incoming = &fixture.conversation;
        // Captured v0.12.0 behavior, independent of the replay implementation.
        let archived = raw.replace(assignment, "[REDACTED]");
        legacy.messages[0].content = archived.clone();
        legacy.messages[0].extra_json["message"]["content"] = archived.clone().into();
        legacy.metadata_json = incoming.metadata_json.clone();
        let id = fixture.seed(&legacy)?;
        let before = fixture.storage.fetch_messages(id)?;
        let approvals = fixture.approve(incoming)?;
        assert!(matches!(approvals.as_slice(), [one] if one.exposed()));
        assert_eq!(fixture.storage.fetch_messages(id)?[0].content, archived);
        let outcome = fixture.ingest(incoming, batched)?;
        drop(approvals);
        assert_eq!(outcome.conversation_id, id);
        assert_eq!(outcome.updated_indices, [0]);
        assert!(outcome.inserted_indices.is_empty());
        let after = fixture.storage.fetch_messages(id)?;
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].id, before[0].id);
        assert_eq!(after[0].content, incoming.messages[0].content);
        assert_eq!(after[0].content.matches("[REDACTED]").count(), 2);
        assert!(after[0].content.contains("public: visible"));
        assert!(!after[0].extra_json.to_string().contains("opaque-value"));
        assert_eq!(after[1].id, before[1].id);
        assert_eq!(after[1].content, before[1].content);
        let rows = fixture.rows(id)?;
        assert!(fixture.approve(incoming)?.is_empty());
        let repeat = fixture.ingest(incoming, batched)?;
        assert!(repeat.updated_indices.is_empty() && repeat.inserted_indices.is_empty());
        assert_eq!(fixture.rows(id)?, rows);
    }
    Ok(())
}

#[test]
fn claude_prefix_redaction_recovers_masked_yaml_headers_only_from_verified_source() -> Result<()> {
    let raw = "password: &credential |-\n  second-opaque-value\npublic: visible";
    let archived = "[REDACTED] |-\n  second-opaque-value\npublic: visible";
    let (fixture, mut legacy) = Fixture::claude_legacy(raw)?;
    let incoming = &fixture.conversation;
    legacy.messages[0].content = archived.to_owned();
    legacy.messages[0].extra_json["message"]["content"] = archived.into();
    let id = fixture.seed(&legacy)?;
    let before = fixture.rows(id)?;
    let mut edited = fixture.raw.clone();
    edited.messages[0].content.push_str(" extra");
    let edited = [edited];
    let changed = [crate::indexer::persist::map_to_internal(&edited[0])];
    assert!(
        fixture
            .storage
            .approve_masked_rows(&edited, &changed)?
            .is_empty()
    );
    assert!(fixture.ingest(&changed[0], true).is_err());
    assert_eq!(fixture.rows(id)?, before);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    let approvals = fixture.approve(incoming)?;
    assert_eq!(approvals.len(), 1);
    assert_eq!(fixture.ingest(incoming, true)?.updated_indices, [0]);
    drop(approvals);
    let after = fixture.storage.fetch_messages(id)?;
    assert_eq!(
        after[0].content,
        "password: &credential |-\n  [REDACTED]\npublic: visible"
    );
    assert!(!after[0].extra_json.to_string().contains("opaque-value"));
    assert!(fixture.approve(incoming)?.is_empty());
    Ok(())
}

#[test]
fn claude_prefix_redaction_refuses_v012_edits_with_the_same_current_mask() -> Result<()> {
    let raw = "password: |-\n  second-opaque-value\nDB_PASSWORD=first-opaque-value";
    let (fixture, mut legacy) = Fixture::claude_legacy(raw)?;
    let incoming = &fixture.conversation;
    legacy.messages[0].content = "password: |-\n  changed-opaque-value\n[REDACTED]".to_owned();
    assert_eq!(
        crate::indexer::redact_secrets::redact_content(&legacy.messages[0].content),
        incoming.messages[0].content
    );
    let id = fixture.seed(&legacy)?;
    let rows = fixture.rows(id)?;
    let metadata = fixture.metadata_columns(id)?;
    assert!(fixture.approve(incoming)?.is_empty());
    let error = fixture
        .ingest(incoming, true)
        .err()
        .context("same-mask edit was admitted")?;
    assert!(error.downcast_ref::<CodexCanonicalRefusal>().is_some());
    assert_eq!(fixture.rows(id)?, rows);
    assert_eq!(fixture.metadata_columns(id)?, metadata);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    Ok(())
}

#[test]
fn claude_prefix_redaction_refuses_text_the_source_does_not_have() -> Result<()> {
    for case in [
        "same mask",
        "sibling",
        "role",
        "order",
        "author",
        "timestamp",
    ] {
        let (fixture, mut legacy) = Fixture::claude_legacy(CLAUDE_ASSIGNMENT)?;
        let incoming = &fixture.conversation;
        match case {
            "same mask" => {
                legacy.messages[0].content = CLAUDE_ASSIGNMENT.replace("first", "other");
                assert_eq!(
                    crate::indexer::redact_secrets::redact_content(&legacy.messages[0].content),
                    incoming.messages[0].content
                );
            }
            "sibling" => legacy.messages[1].content.push_str(" actual edit"),
            "role" => legacy.messages[1].role = MessageRole::System,
            "order" => {
                legacy.messages.swap(0, 1);
                legacy.messages[0].idx = 0;
                legacy.messages[1].idx = 1;
            }
            "author" => legacy.messages[1].author = Some("another writer".to_string()),
            "timestamp" => legacy.messages[0].created_at = Some(0),
            _ => unreachable!(),
        }
        let id = fixture.seed(&legacy)?;
        let rows = fixture.rows(id)?;
        let metadata = fixture.metadata_columns(id)?;
        let approvals = fixture.approve(incoming)?;
        assert!(approvals.is_empty(), "{case}");
        let error = fixture
            .ingest(incoming, true)
            .err()
            .context("unproven repair")?;
        assert!(
            error.downcast_ref::<CodexCanonicalRefusal>().is_some(),
            "{case}: {error:#}"
        );
        assert_eq!(fixture.rows(id)?, rows);
        assert_eq!(fixture.metadata_columns(id)?, metadata);
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    }
    Ok(())
}

/// GH #622: a session that has grown, is still open or arrives in slices has
/// no digest of its archived state to compare with. Its rows can still be
/// compared with the text at their positions.
#[test]
fn claude_prefix_redaction_is_proven_row_by_row() -> Result<()> {
    let key = StablePrefixProvider::ClaudeCode.metadata_key();
    for case in [
        "same receipt",
        "older receipt",
        "no metadata",
        "partial",
        "slice",
        "append",
    ] {
        let (fixture, mut legacy) = Fixture::claude_legacy(CLAUDE_ASSIGNMENT)?;
        let mut incoming = fixture.conversation.clone();
        match case {
            "same receipt" => legacy.metadata_json = incoming.metadata_json.clone(),
            "older receipt" => {
                legacy.metadata_json["cass"][key] = incoming.metadata_json["cass"][key].clone();
                legacy.metadata_json["cass"][key]["messages_blake3"] =
                    serde_json::json!("0".repeat(64));
            }
            "no metadata" => legacy.metadata_json = serde_json::json!({}),
            "partial" => incoming.metadata_json["cass"][key]["partial"] = true.into(),
            "slice" => incoming.messages.truncate(1),
            "append" => {
                use std::io::Write;
                fs::OpenOptions::new()
                    .append(true)
                    .open(&incoming.source_path)?
                    .write_all(b"{}\n")?;
            }
            _ => unreachable!(),
        }
        let id = fixture.seed(&legacy)?;
        let before = fixture.storage.fetch_messages(id)?;
        let approvals = fixture.approve(&incoming)?;
        assert_eq!(approvals.len(), 1, "{case}");
        let outcome = fixture
            .ingest(&incoming, true)
            .with_context(|| case.to_owned())?;
        assert_eq!(outcome.conversation_id, id, "{case}");
        assert_eq!(outcome.updated_indices, [0], "{case}");
        assert!(outcome.inserted_indices.is_empty(), "{case}");
        let after = fixture.storage.fetch_messages(id)?;
        assert_eq!(after.len(), 2, "{case}");
        assert_eq!(after[0].id, before[0].id, "{case}");
        assert_eq!(after[0].content, incoming.messages[0].content, "{case}");
        assert_eq!(after[1].content, before[1].content, "{case}");
    }
    Ok(())
}

/// An approval ends with its guard, and without one nothing is replaced.
#[test]
fn an_outdated_row_is_refused_without_an_approval() -> Result<()> {
    let (fixture, legacy) = Fixture::claude_legacy(CLAUDE_ASSIGNMENT)?;
    let id = fixture.seed(&legacy)?;
    let before = fixture.rows(id)?;
    drop(fixture.approve(&fixture.conversation)?);
    assert!(fixture.ingest(&fixture.conversation, true).is_err());
    assert_eq!(fixture.rows(id)?, before);
    Ok(())
}

/// GH #622: the released policy hid the whole message when it held JSON that
/// was cut off. The text comes back in the same row, for every format whose
/// history is compared, and later messages are stored again.
#[test]
fn text_an_older_policy_hid_comes_back_in_the_same_row() -> Result<()> {
    let raw = r#"exit 0, output: {"status": "ok", "items": ["alpha", "be"#;
    for provider in StablePrefixProvider::ALL {
        for batched in [false, true] {
            let slug = provider.slug();
            let fixture = Fixture::with_first_message(3, false, true, provider, Some(raw))?;
            let incoming = &fixture.conversation;
            assert_eq!(incoming.messages[0].content, raw, "{slug}");
            let mut old = fixture.legacy(2);
            old.messages[0].content = "[REDACTED]".to_owned();
            let id = fixture.seed(&old)?;
            let before = fixture.storage.fetch_messages(id)?;
            assert!(fixture.ingest(incoming, batched).is_err(), "{slug}");
            let approvals = fixture.approve(incoming)?;
            assert!(
                matches!(approvals.as_slice(), [one] if one.conversation_id() == id
                    && !one.exposed()),
                "{slug}"
            );
            let outcome = fixture.ingest(incoming, batched)?;
            drop(approvals);
            assert_eq!(outcome.updated_indices, [0], "{slug}");
            assert_eq!(outcome.inserted_indices, [2], "{slug}");
            let after = fixture.storage.fetch_messages(id)?;
            assert_eq!(after.len(), 3, "{slug}");
            assert_eq!(after[0].id, before[0].id, "{slug}");
            assert_eq!(after[0].content, raw, "{slug}");
            assert_eq!(after[1].id, before[1].id, "{slug}");
            assert!(fixture.approve(incoming)?.is_empty(), "{slug}");
        }
    }
    Ok(())
}

/// GH #622: earlier builds of main also wrote the mark as a quoted string
/// where the text had no quotes, for a bare value and for a table that they
/// hid to the end. Such rows come back in place too, instead of deferring the
/// session for reconciliation; a changed neighbor is still a conflict.
#[test]
fn text_an_earlier_build_quoted_comes_back_in_the_same_row() -> Result<()> {
    let cases = [
        (
            "  55: prefersReducedMotion\": true,\n  56: \"a\": 1,\n",
            "  55: prefersReducedMotion\": \"[REDACTED]\",\n  56: \"a\": 1,\n",
            "  55: prefersReducedMotion\": \"[REDACTED]\",\n  57: \"a\": 1,\n",
        ),
        (
            "a.py:10:    expected_token = {\na.py:12:        \"note\": \"walrus\",\na.py:40:    ]\n",
            "a.py:10:    expected_token = \"[REDACTED]\"\n",
            "a.py:11:    expected_token = \"[REDACTED]\"\n",
        ),
    ];
    for (raw, earlier, edited) in cases {
        for provider in StablePrefixProvider::ALL {
            let slug = provider.slug();
            let fixture = Fixture::with_first_message(3, false, true, provider, Some(raw))?;
            let incoming = &fixture.conversation;
            let mut old = fixture.legacy(2);
            old.messages[0].content = edited.to_owned();
            fixture.seed(&old)?;
            assert!(fixture.approve(incoming)?.is_empty(), "{slug}: edited");
        }
        for provider in StablePrefixProvider::ALL {
            let slug = provider.slug();
            let fixture = Fixture::with_first_message(3, false, true, provider, Some(raw))?;
            let incoming = &fixture.conversation;
            assert_eq!(incoming.messages[0].content, raw, "{slug}");
            let mut old = fixture.legacy(2);
            old.messages[0].content = earlier.to_owned();
            let id = fixture.seed(&old)?;
            let before = fixture.storage.fetch_messages(id)?;
            let approvals = fixture.approve(incoming)?;
            assert!(
                matches!(approvals.as_slice(), [one] if one.conversation_id() == id),
                "{slug}"
            );
            let outcome = fixture.ingest(incoming, true)?;
            drop(approvals);
            assert_eq!(outcome.updated_indices, [0], "{slug}");
            let after = fixture.storage.fetch_messages(id)?;
            assert_eq!(after[0].id, before[0].id, "{slug}");
            assert_eq!(after[0].content, raw, "{slug}");
        }
    }
    Ok(())
}

#[test]
fn claude_prefix_redaction_preserves_benign_assignments() -> Result<()> {
    let benign = CLAUDE_ASSIGNMENT.replace("DB_PASSWORD", "DB_PARAMETER");
    let (fixture, legacy) = Fixture::claude_legacy(&benign)?;
    let id = fixture.seed(&legacy)?;
    let before = fixture.rows(id)?;
    assert!(fixture.approve(&fixture.conversation)?.is_empty());
    let outcome = fixture.ingest(&fixture.conversation, true)?;
    assert!(outcome.updated_indices.is_empty() && outcome.inserted_indices.is_empty());
    assert_eq!(fixture.rows(id)?, before);
    assert_eq!(fixture.storage.fetch_messages(id)?[0].content, benign);
    Ok(())
}

#[test]
fn claude_prefix_redaction_rolls_back_with_later_conflict() -> Result<()> {
    let (fixture, legacy) = Fixture::claude_legacy(CLAUDE_ASSIGNMENT)?;
    let id = fixture.seed(&legacy)?;
    let rows = fixture.rows(id)?;
    let metadata = fixture.metadata_columns(id)?;
    let mut conflict = fixture.conversation.clone();
    conflict.messages[1]
        .content
        .push_str(" changed after admission");
    let approvals = fixture.approve(&fixture.conversation)?;
    let error = fixture
        .storage
        .insert_conversations_batched_with_completion(
            &[
                (fixture.agent, None, &fixture.conversation),
                (fixture.agent, None, &conflict),
            ],
            false,
            Some(&fixture.completion()),
        )
        .err()
        .context("late conflict accepted")?;
    assert!(error.to_string().contains("canonical message idx 1"));
    assert_eq!(fixture.rows(id)?, rows);
    assert_eq!(fixture.metadata_columns(id)?, metadata);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    drop(approvals);
    assert_eq!(fixture.approve(&fixture.conversation)?.len(), 1);
    Ok(())
}

#[test]
fn claude_prefix_preserves_repeated_turns_and_requires_future_proven_admission() -> Result<()> {
    for batched in [false, true] {
        let fixture = Fixture::for_provider(
            3,
            true,
            true,
            crate::connectors::codex::StablePrefixProvider::ClaudeCode,
        )?;
        let id = fixture.seed(&fixture.legacy(1))?;
        let appended = fixture.ingest(&fixture.conversation, batched)?;
        assert_eq!(appended.conversation_id, id);
        assert_eq!(appended.inserted_indices, [1, 2]);
        let rows = fixture.rows(id)?;
        assert_eq!(rows.as_array().context("canonical rows")?.len(), 3);
        assert!(
            fixture
                .ingest(&fixture.conversation, batched)?
                .inserted_indices
                .is_empty()
        );
        assert_eq!(fixture.rows(id)?, rows);
        let error = fixture
            .ingest(&fixture.legacy(3), batched)
            .err()
            .context("ordinary replay bypassed the durable Claude prefix requirement")?;
        assert!(error.to_string().contains("requires prefix admission"));
        let refusal = error
            .downcast_ref::<CodexCanonicalRefusal>()
            .context("Claude requirement lost its typed refusal")?;
        assert_eq!(refusal.provider, StablePrefixProvider::ClaudeCode);
        assert_eq!(refusal.source_path, fixture.conversation.source_path);
        assert_eq!(refusal.external_id, fixture.conversation.external_id);
        assert_eq!(refusal.conversation_id, id);
        assert!(matches!(
            refusal.reason,
            CodexCanonicalRefusalReason::PrefixRequired
        ));
        assert_eq!(fixture.rows(id)?, rows);
    }
    Ok(())
}

#[test]
fn claude_prefix_rejects_divergent_canonical_history_and_provider_substitution() -> Result<()> {
    for batched in [false, true] {
        let fixture = Fixture::for_provider(
            3,
            false,
            true,
            crate::connectors::codex::StablePrefixProvider::ClaudeCode,
        )?;
        let mut legacy = fixture.legacy(2);
        legacy.messages[0].content = "a different canonical Claude turn".to_owned();
        let id = fixture.seed(&legacy)?;
        let rows = fixture.rows(id)?;
        let error = fixture
            .ingest(&fixture.conversation, batched)
            .err()
            .context("divergent Claude overlap was accepted")?;
        assert!(error.to_string().contains("canonical message idx 0"));
        let refusal = error
            .downcast_ref::<CodexCanonicalRefusal>()
            .context("Claude overlap lost its typed refusal")?;
        assert_eq!(refusal.provider, StablePrefixProvider::ClaudeCode);
        assert_eq!(refusal.source_path, fixture.conversation.source_path);
        assert_eq!(refusal.external_id, fixture.conversation.external_id);
        assert_eq!(refusal.conversation_id, id);
        assert!(matches!(
            refusal.reason,
            CodexCanonicalRefusalReason::ProjectionMismatch(0)
        ));
        assert_eq!(fixture.rows(id)?, rows);
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
        let mut substituted = fixture.conversation.clone();
        substituted.metadata_json["cass"]["claude_stable_prefix"]["provider"] =
            serde_json::json!("codex");
        let error = fixture
            .ingest(&substituted, batched)
            .err()
            .context("foreign provider proof was accepted")?;
        assert!(error.to_string().contains("invalid Claude prefix metadata"));
        assert!(
            error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
            "provider substitution is not an isolatable canonical disagreement"
        );
        let mut malformed = fixture.conversation.clone();
        malformed.metadata_json["cass"]["claude_stable_prefix"] = serde_json::json!({});
        let error = fixture
            .ingest(&malformed, batched)
            .err()
            .context("malformed Claude proof was accepted")?;
        assert!(error.to_string().contains("invalid Claude prefix metadata"));
        assert!(
            error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
            "malformed metadata is not an isolatable canonical disagreement"
        );
        assert_eq!(fixture.rows(id)?, rows);
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    }
    Ok(())
}

#[test]
fn new_prefix_conversation_refuses_a_foreign_provider_before_any_insert() -> Result<()> {
    let fixture = Fixture::for_provider(
        1,
        false,
        true,
        crate::connectors::codex::StablePrefixProvider::ClaudeCode,
    )?;
    let mut incoming = fixture.conversation.clone();
    incoming.metadata_json["cass"]["claude_stable_prefix"]["provider"] = serde_json::json!("codex");
    assert!(fixture.ingest(&incoming, true).is_err());
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    assert!(
        fixture
            .ingest(&fixture.conversation, true)?
            .conversation_inserted
    );
    Ok(())
}

#[test]
fn codex_prefix_rejects_divergent_legacy_overlap_before_canonical_or_receipt_commit() -> Result<()>
{
    for batched in [false, true] {
        for field in ["content", "role", "author", "timestamp"] {
            let fixture = Fixture::new(3, false, true)?;
            let mut legacy = fixture.legacy(2);
            match field {
                "content" => legacy.messages[0].content = "unrelated legacy variant".to_owned(),
                "role" => legacy.messages[0].role = MessageRole::Agent,
                "author" => legacy.messages[0].author = Some("different author".to_owned()),
                "timestamp" => legacy.messages[0].created_at = None,
                _ => unreachable!(),
            }
            let id = fixture.seed(&legacy)?;
            let before = fixture.rows(id)?;
            let error = fixture
                .ingest(&fixture.conversation, batched)
                .err()
                .context("divergent canonical overlap was accepted")?;
            assert!(
                error.to_string().contains("canonical message idx 0"),
                "{field}: {error:#}"
            );
            assert!(!error.to_string().contains("unrelated legacy variant"));
            let refusal = error
                .downcast_ref::<CodexCanonicalRefusal>()
                .context("canonical overlap lost its typed refusal")?;
            assert_eq!(refusal.provider, StablePrefixProvider::Codex);
            assert_eq!(refusal.source_path, fixture.conversation.source_path);
            assert_eq!(refusal.external_id, fixture.conversation.external_id);
            assert_eq!(refusal.conversation_id, id);
            assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::ProjectionMismatch(0)
            ));
            assert_eq!(fixture.rows(id)?, before, "{field}, batched={batched}");
            assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
        }
    }
    Ok(())
}

/// The append check trusts the single read only for rows the query per message
/// accepts too. Everything else must be left to that query.
#[test]
fn one_read_of_the_stored_rows_agrees_with_the_query_per_message() -> Result<()> {
    let fixture = Fixture::new(12, false, true)?;
    let mut stored = fixture.legacy(11);
    stored.messages[1].role = MessageRole::Agent;
    stored.messages[2].author = Some("someone".to_owned());
    stored.messages[3].created_at = None;
    stored.messages[4].content = "nul \0, \u{fffd} and ünïcode".to_owned();
    stored.messages[5].content = "12".to_owned();
    let id = fixture.seed(&stored)?;
    let change = |sql: &str, idx: i64| {
        fixture.storage.conn.execute_compat(
            &format!("{sql} WHERE conversation_id = ?1 AND idx = ?2"),
            fparams![id, idx],
        )
    };
    // An old spelling of the role, a blob, bytes that are not UTF-8, a hole.
    for (sql, idx) in [
        ("UPDATE messages SET role = 'assistant'", 1),
        ("UPDATE messages SET content = CAST(content AS BLOB)", 7),
        ("UPDATE messages SET content = CAST(x'6162ff' AS TEXT)", 8),
        ("DELETE FROM messages", 9),
    ] {
        assert_eq!(change(sql, idx)?, 1, "{sql}");
    }
    let mut packet = stored.messages.clone();
    packet.push(fixture.conversation.messages[11].clone());
    packet[8].content = "ab\u{fffd}".to_owned();
    packet[10].content.push('!');

    let mut tx = fixture.storage.conn.transaction()?;
    let both = |messages: &[Message]| -> Result<(Vec<bool>, Vec<Option<bool>>)> {
        let queried: Result<Vec<_>> = messages
            .iter()
            .map(|message| franken_stored_row_equals(&tx, id, message))
            .collect();
        Ok((
            franken_packet_rows_known_equal(&tx, id, messages)?,
            queried?,
        ))
    };
    let (known, queried) = both(&packet)?;
    let (same, differs) = (Some(true), Some(false));
    assert_eq!(
        queried,
        [
            same, same, same, same, same, same, same, differs, differs, None, differs, None
        ]
    );
    let accepted: Vec<bool> = queried.iter().map(|equal| *equal == same).collect();
    assert_eq!(known, accepted);
    // A packet can be a later slice of its session.
    assert_eq!(both(&packet[3..])?.0, accepted[3..]);

    let mut other = packet[..7].to_vec();
    other[0].author = Some("someone".to_owned());
    other[1].role = MessageRole::User;
    other[2].author = None;
    other[3].created_at = Some(1);
    other[4].content = other[4].content.replace('\0', "");
    other[5].content = "12.0".to_owned();
    other[6].created_at = None;
    assert_eq!(both(&other)?, (vec![false; 7], vec![differs; 7]));

    // Out of order, only the query can tell.
    packet.reverse();
    assert_eq!(both(&packet)?.0, [false; 12]);
    assert_eq!(both(&[])?, (Vec::new(), Vec::new()));
    tx.rollback()?;
    Ok(())
}

#[test]
fn codex_prefix_legacy_append_and_replay_use_exact_indices() -> Result<()> {
    for batched in [false, true] {
        let fixture = Fixture::new(3, false, true)?;
        let id = fixture.seed(&fixture.legacy(2))?;
        let append = fixture.ingest(&fixture.conversation, batched)?;
        assert_eq!(append.conversation_id, id);
        assert_eq!(append.inserted_indices, [2]);
        assert!(!append.conversation_inserted);
        let before = fixture.rows(id)?;
        assert!(
            fixture
                .ingest(&fixture.conversation, batched)?
                .inserted_indices
                .is_empty()
        );
        assert_eq!(fixture.rows(id)?, before);
        assert_eq!(fixture.storage.fetch_messages(id)?.len(), 3);
        assert_eq!(
            fixture.storage.source_ingest_ledger_entries()?.len(),
            usize::from(batched)
        );
    }
    Ok(())
}

#[test]
fn codex_prefix_distinct_repeated_records_survive_new_and_legacy_ingestion() -> Result<()> {
    for batched in [false, true] {
        for timestamps in [false, true] {
            for legacy_count in [0, 1] {
                let fixture = Fixture::new(3, true, timestamps)?;
                if legacy_count > 0 {
                    fixture.seed(&fixture.legacy(legacy_count))?;
                }
                let outcome = fixture.ingest(&fixture.conversation, batched)?;
                let expected: Vec<_> = (legacy_count as i64..3).collect();
                assert_eq!(outcome.inserted_indices, expected);
                let messages = fixture.storage.fetch_messages(outcome.conversation_id)?;
                assert_eq!(messages.len(), 3);
                assert_eq!(
                    messages
                        .iter()
                        .map(|message| message.idx)
                        .collect::<Vec<_>>(),
                    [0, 1, 2]
                );
                assert!(messages.windows(2).all(|pair| {
                    pair[0].content == pair[1].content && pair[0].created_at == pair[1].created_at
                }));
                assert!(
                    fixture
                        .ingest(&fixture.conversation, batched)?
                        .inserted_indices
                        .is_empty()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn codex_prefix_slices_use_whole_receipt_boundary_and_reject_shorter_history() -> Result<()> {
    let fixture = Fixture::new(5, false, true)?;
    let id = fixture.seed(&fixture.legacy(3))?;
    let mut first = fixture.conversation.clone();
    first.messages = first.messages[..2].to_vec();
    // Existing idx 2 is beyond this slice but inside the unchanged receipt N=5.
    let result = fixture
        .storage
        .insert_conversations_batched_with_completion(
            &[(fixture.agent, None, &first)],
            false,
            None,
        )?;
    assert!(result[0].inserted_indices.is_empty());
    let mut second = fixture.conversation.clone();
    second.messages = second.messages[2..4].to_vec();
    let result = fixture
        .storage
        .insert_conversations_batched_with_completion(
            &[(fixture.agent, None, &second)],
            false,
            None,
        )?;
    assert_eq!(result[0].inserted_indices, [3]);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    let mut final_slice = fixture.conversation.clone();
    final_slice.messages = final_slice.messages[4..].to_vec();
    assert_eq!(fixture.ingest(&final_slice, true)?.inserted_indices, [4]);
    assert_eq!(fixture.storage.fetch_messages(id)?.len(), 5);
    assert!(
        fixture
            .ingest(&fixture.conversation, true)?
            .inserted_indices
            .is_empty()
    );

    let shorter = Fixture::new(3, false, true)?;
    let mut legacy = shorter.legacy(3);
    let mut tail = legacy.messages[2].clone();
    tail.idx = 3;
    tail.content = "canonical tail absent from admitted source".to_owned();
    legacy.messages.push(tail);
    let id = shorter.seed(&legacy)?;
    let before = shorter.rows(id)?;
    let mut slice = shorter.conversation.clone();
    slice.messages.truncate(1);
    let error = shorter
        .ingest(&slice, true)
        .err()
        .context("short source accepted")?;
    assert!(error.to_string().contains("shorter than canonical history"));
    let refusal = error
        .downcast_ref::<CodexCanonicalRefusal>()
        .context("short source lost its typed refusal")?;
    assert_eq!(refusal.provider, StablePrefixProvider::Codex);
    assert!(matches!(
        refusal.reason,
        CodexCanonicalRefusalReason::HistoryBeyondPrefix
    ));
    assert_eq!(shorter.rows(id)?, before);
    assert!(shorter.storage.source_ingest_ledger_entries()?.is_empty());
    Ok(())
}

#[test]
fn codex_prefix_checks_pending_rows_and_rolls_back_the_entire_final_batch() -> Result<()> {
    let fixture = Fixture::new(3, false, true)?;
    let id = fixture.seed(&fixture.legacy(1))?;
    let before = fixture.rows(id)?;
    let mut first = fixture.conversation.clone();
    first.messages = first.messages[1..2].to_vec();
    let mut second = fixture.conversation.clone();
    second.messages = second.messages[1..].to_vec();
    second.messages[0].content = "conflicts with preceding slice in same transaction".to_owned();
    let result = fixture
        .storage
        .insert_conversations_batched_with_completion(
            &[
                (fixture.agent, None, &first),
                (fixture.agent, None, &second),
            ],
            false,
            Some(&fixture.completion()),
        );
    let error = result
        .err()
        .context("pending canonical conflict was accepted")?;
    assert!(error.to_string().contains("canonical message idx 1"));
    assert_eq!(fixture.rows(id)?, before);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    Ok(())
}

#[test]
fn codex_prefix_absent_metadata_preserves_legacy_behavior_but_malformed_proof_fails_closed()
-> Result<()> {
    let fixture = Fixture::new(3, false, true)?;
    let mut legacy = fixture.legacy(2);
    legacy.messages[0].content = "older canonical variant".to_owned();
    let id = fixture.seed(&legacy)?;
    let ordinary = fixture.legacy(3);
    assert_eq!(fixture.ingest(&ordinary, false)?.inserted_indices, [2]);
    assert_eq!(
        fixture.storage.fetch_messages(id)?[0].content,
        "older canonical variant"
    );
    let before = fixture.rows(id)?;
    let mut invalid = fixture.conversation.clone();
    invalid.metadata_json["cass"]["codex_stable_prefix"] = serde_json::json!({});
    let error = fixture
        .ingest(&invalid, true)
        .err()
        .context("malformed proof accepted")?;
    assert!(error.to_string().contains("invalid Codex prefix metadata"));
    assert!(
        error.downcast_ref::<CodexCanonicalRefusal>().is_none(),
        "malformed metadata is not an isolatable canonical disagreement"
    );
    assert_eq!(fixture.rows(id)?, before);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    Ok(())
}

impl Fixture {
    fn metadata_columns(&self, conversation_id: i64) -> Result<(Option<String>, Option<Vec<u8>>)> {
        Ok(self.storage.raw().query_row_map(
            "SELECT metadata_json, metadata_bin FROM conversations WHERE id = ?1",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )?)
    }

    fn metadata(&self, conversation_id: i64) -> Result<serde_json::Value> {
        Ok(self.storage.raw().query_row_map(
            "SELECT metadata_json, metadata_bin FROM conversations WHERE id = ?1",
            fparams![conversation_id],
            |row| Ok(franken_read_metadata_compat(row, 0, 1)),
        )?)
    }

    fn replace_metadata(
        &self,
        conversation_id: i64,
        json: Option<&str>,
        binary: Option<&[u8]>,
    ) -> Result<()> {
        self.storage.raw().execute_compat(
            "UPDATE conversations SET metadata_json = ?1, metadata_bin = ?2 WHERE id = ?3",
            fparams![json, binary, conversation_id],
        )?;
        Ok(())
    }

    fn ordinary_append(&self) -> Conversation {
        let mut conversation = self.legacy(self.conversation.messages.len());
        let mut next = conversation.messages.last().unwrap().clone();
        next.idx += 1;
        next.created_at = next.created_at.map(|timestamp| timestamp + 1_000);
        next.content = "new suffix from the strict parser".to_owned();
        conversation.ended_at = next.created_at;
        conversation.messages.push(next);
        conversation
    }
}

#[test]
fn codex_prefix_requirement_blocks_downgrade_for_new_and_existing_receipt_metadata() -> Result<()> {
    for batched in [false, true] {
        for old_receipt_without_requirement in [false, true] {
            let fixture = Fixture::new(3, false, true)?;
            let id = fixture.seed(&fixture.conversation)?;
            assert_eq!(
                fixture.metadata(id)?.pointer("/cass/codex_prefix_required"),
                Some(&serde_json::Value::Bool(true))
            );
            if old_receipt_without_requirement {
                // Older native prefix rows already retained a full receipt,
                // but predate the explicit canonical protocol requirement.
                let bytes = rmp_serde::to_vec(&fixture.conversation.metadata_json)?;
                fixture.replace_metadata(id, None, Some(&bytes))?;
                assert!(
                    fixture
                        .metadata(id)?
                        .pointer("/cass/codex_prefix_required")
                        .is_none()
                );
            }
            let rows = fixture.rows(id)?;
            let metadata = fixture.metadata_columns(id)?;
            let mut strict = fixture.ordinary_append();
            strict.messages[0].content = "rewritten prefix under another parser mode".to_owned();
            let error = fixture
                .ingest(&strict, batched)
                .err()
                .context("parser downgrade merged")?;
            assert!(error.to_string().contains("requires prefix admission"));
            let refusal = error
                .downcast_ref::<CodexCanonicalRefusal>()
                .context("required prefix lost its typed refusal")?;
            assert_eq!(refusal.provider, StablePrefixProvider::Codex);
            assert!(matches!(
                refusal.reason,
                CodexCanonicalRefusalReason::PrefixRequired
            ));
            assert_eq!(fixture.rows(id)?, rows);
            assert_eq!(fixture.metadata_columns(id)?, metadata);
            assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn codex_prefix_requirement_preserves_legacy_metadata_for_append_and_noop_upgrades() -> Result<()> {
    for batched in [false, true] {
        for binary in [false, true] {
            for append in [false, true] {
                let fixture = Fixture::new(3, false, true)?;
                let seed_count = if append { 2 } else { 3 };
                let legacy = fixture.legacy(seed_count);
                let id = fixture.seed(&legacy)?;
                let preserved = serde_json::json!({
                    "legacy_archive": true,
                    "provider": {"retained": ["one", 2, false]},
                    "cass": {"workspace_original": "/remote/project", "unrelated": {"keep": true}}
                });
                let json = serde_json::to_string(&preserved)?;
                let packed = rmp_serde::to_vec(&preserved)?;
                fixture.replace_metadata(
                    id,
                    (!binary).then_some(json.as_str()),
                    binary.then_some(packed.as_slice()),
                )?;
                let outcome = fixture.ingest(&fixture.conversation, batched)?;
                assert_eq!(outcome.inserted_indices.len(), usize::from(append));
                let mut expected = preserved;
                expected["cass"]["codex_prefix_required"] = serde_json::Value::Bool(true);
                assert_eq!(fixture.metadata(id)?, expected);
                assert!(
                    fixture
                        .metadata(id)?
                        .pointer("/cass/codex_stable_prefix")
                        .is_none(),
                    "a protocol marker must not fabricate a source publication receipt"
                );
                let rows = fixture.rows(id)?;
                let metadata = fixture.metadata_columns(id)?;
                let receipts = fixture.storage.source_ingest_ledger_entries()?;
                let error = fixture
                    .ingest(&fixture.ordinary_append(), batched)
                    .err()
                    .context("legacy upgrade lost its protocol requirement")?;
                assert!(error.to_string().contains("requires prefix admission"));
                assert_eq!(fixture.rows(id)?, rows);
                assert_eq!(fixture.metadata_columns(id)?, metadata);
                assert_eq!(fixture.storage.source_ingest_ledger_entries()?, receipts);
                assert!(
                    fixture
                        .ingest(&fixture.conversation, batched)?
                        .inserted_indices
                        .is_empty()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn codex_prefix_requirement_rolls_back_with_later_batch_refusal() -> Result<()> {
    let fixture = Fixture::new(3, false, true)?;
    let id = fixture.seed(&fixture.legacy(1))?;
    let rows = fixture.rows(id)?;
    let metadata = fixture.metadata_columns(id)?;
    let strict = fixture.ordinary_append();
    let error = fixture
        .storage
        .insert_conversations_batched_with_completion(
            &[
                (fixture.agent, None, &fixture.conversation),
                (fixture.agent, None, &strict),
            ],
            false,
            Some(&fixture.completion()),
        )
        .err()
        .context("a later strict packet ignored the preceding prefix admission")?;
    assert!(error.to_string().contains("requires prefix admission"));
    assert_eq!(fixture.rows(id)?, rows);
    assert_eq!(fixture.metadata_columns(id)?, metadata);
    assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    Ok(())
}

#[test]
fn codex_prefix_integrity_metadata_is_bounded_and_strictly_decoded() -> Result<()> {
    let ordinary = "{\"legacy_archive\":true}".to_owned();
    let mut at_limit = serde_json::json!({"padding": ""});
    let empty_len = at_limit.to_string().len();
    at_limit["padding"] =
        serde_json::json!("x".repeat(MAX_SOURCE_PREFIX_METADATA_BYTES - empty_len));
    let at_limit = at_limit.to_string();
    assert_eq!(at_limit.len(), MAX_SOURCE_PREFIX_METADATA_BYTES);
    let cases = [
        (
            "json-invalid",
            Some("SECRET_INVALID_METADATA".to_owned()),
            None,
        ),
        ("bin-invalid", Some(ordinary), Some(vec![0xc1])),
        (
            "json-large",
            Some("{".repeat(MAX_SOURCE_PREFIX_METADATA_BYTES + 1)),
            None,
        ),
        (
            "bin-large",
            None,
            Some(vec![0; MAX_SOURCE_PREFIX_METADATA_BYTES + 1]),
        ),
        ("output-large", Some(at_limit), None),
        ("root-array", Some("[]".to_owned()), None),
    ];
    for (name, json, binary) in cases {
        let fixture = Fixture::new(3, false, true)?;
        let id = fixture.seed(&fixture.legacy(2))?;
        fixture.replace_metadata(id, json.as_deref(), binary.as_deref())?;
        let rows = fixture.rows(id)?;
        let metadata = fixture.metadata_columns(id)?;
        let error = fixture
            .ingest(&fixture.conversation, true)
            .err()
            .with_context(|| format!("{name}: unsafe metadata was replaced"))?;
        let message = error.to_string();
        match name {
            "json-invalid" => assert!(message.contains("JSON metadata")),
            "bin-invalid" => assert!(message.contains("MessagePack metadata")),
            "root-array" => assert!(message.contains("non-object")),
            _ => assert!(message.contains("byte budget"), "{name}: {error:#}"),
        }
        assert!(!format!("{error:#}").contains("SECRET_INVALID_METADATA"));
        assert_eq!(fixture.rows(id)?, rows, "{name}");
        assert_eq!(fixture.metadata_columns(id)?, metadata, "{name}");
        assert!(fixture.storage.source_ingest_ledger_entries()?.is_empty());
    }
    Ok(())
}

#[test]
fn codex_prefix_regular_to_explicit_symlink_cannot_downgrade_canonical_admission() -> Result<()> {
    use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
    use std::os::unix::fs::symlink;

    for legacy_upgrade in [false, true] {
        for batched in [false, true] {
            let fixture = Fixture::new(2, false, true)?;
            let id = if legacy_upgrade {
                let id = fixture.seed(&fixture.legacy(1))?;
                fixture.ingest(&fixture.conversation, batched)?;
                id
            } else {
                fixture.seed(&fixture.conversation)?
            };
            let source = &fixture.conversation.source_path;
            let original_key_path = fs::canonicalize(source)?;
            let original = fs::read_to_string(source)?;
            let retained = source.with_extension("retained");
            let replacement = source.with_file_name("symlink-target.jsonl");
            fs::rename(source, &retained)?;
            let appended = serde_json::json!({
                "type": "response_item", "timestamp": "2026-11-23T12:00:02Z",
                "payload": {"role": "user", "content": "new strict suffix"}
            });
            fs::write(
                &replacement,
                format!(
                    "{}{appended}\n",
                    original.replace("canonical prefix message 0", "changed first source message")
                ),
            )?;
            fs::File::open(&replacement)?
                .set_modified(SystemTime::now() - Duration::from_secs(7200))?;
            symlink(&replacement, source)?;
            assert_ne!(
                fs::canonicalize(source)?,
                original_key_path,
                "the canonical-path ledger key must change in this regression"
            );
            let ctx = ScanContext::with_roots(
                fixture._directory.path().join("cass"),
                vec![ScanRoot::local(source.clone())],
                None,
            );
            let mut should_scan = |observed: &crate::connectors::DiscoveredSourceFile| {
                // Simulate the actual changed-key cache miss. Core strict
                // parsing deliberately retains support for explicit symlinks.
                crate::connectors::codex::set_previous_prefix_receipt(&observed.source_path, None)
                    .unwrap();
                true
            };
            let mut completions = 0;
            let mut complete = |done: &SourceCompletion| {
                assert!(
                    crate::connectors::codex::current_prefix_receipt(&done.source.source_path)
                        .is_none()
                );
                completions += 1;
                Ok(())
            };
            let mut delivered = Vec::new();
            crate::connectors::codex::CodexConnector::new().scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut should_scan),
                    on_source_complete: Some(&mut complete),
                },
                &mut |conversation| {
                    delivered.push(conversation);
                    Ok(())
                },
            )?;
            assert_eq!(completions, 1);
            assert_eq!(delivered.len(), 1);
            let strict = crate::indexer::persist::map_to_internal(&delivered.remove(0));
            assert!(!source_prefix_packet(&strict));
            assert_eq!(strict.external_id, fixture.conversation.external_id);
            assert_eq!(strict.source_path, *source);
            assert_eq!(strict.messages.len(), 3);
            assert_eq!(strict.messages[0].content, "changed first source message");
            let rows = fixture.rows(id)?;
            let metadata = fixture.metadata_columns(id)?;
            let receipts = fixture.storage.source_ingest_ledger_entries()?;
            let error = fixture
                .ingest(&strict, batched)
                .err()
                .context("symlink downgrade merged")?;
            assert!(error.to_string().contains("requires prefix admission"));
            assert_eq!(fixture.rows(id)?, rows);
            assert_eq!(fixture.metadata_columns(id)?, metadata);
            assert_eq!(fixture.storage.source_ingest_ledger_entries()?, receipts);
            assert_eq!(fs::read_to_string(&retained)?, original);
        }
    }
    Ok(())
}

#[test]
fn gh593_explicit_source_prefix_reconciliation_replaces_drifted_legacy_and_guards_safety()
-> Result<()> {
    // 1. All 4 StablePrefixProviders reconcile both ProjectionMismatch and
    //    HistoryBeyondPrefix when explicitly authorized, while refusing when
    //    unauthorized, partial, or pointing at a distinct live sibling path.
    for provider in StablePrefixProvider::ALL {
        for mode in ["projection_mismatch", "history_beyond_prefix"] {
            let fixture = Fixture::for_provider(3, false, true, provider)?;
            // Mark the source inactive so the receipt has partial == false.
            let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(7_200);
            fs::File::open(&fixture.conversation.source_path)?.set_modified(old_time)?;
            let mut incoming = fixture.conversation.clone();
            incoming.metadata_json["cass"][provider.metadata_key()]["partial"] =
                serde_json::json!(false);

            let mut legacy = fixture.legacy(3);
            if mode == "projection_mismatch" {
                legacy.messages[0].content = format!("legacy pre-0.12 projection {provider:?}");
            } else {
                // Extra legacy message at idx 3 -> HistoryBeyondPrefix.
                let mut extra = legacy.messages[2].clone();
                extra.idx = 3;
                extra.content = "legacy extra trailing turn".to_owned();
                legacy.messages.push(extra);
            }
            let id = fixture.seed(&legacy)?;
            let legacy_rows = fixture.rows(id)?;

            // Negative control: unauthorized ingest MUST still refuse!
            assert!(
                !fixture
                    .storage
                    .source_prefix_reconciliation_needed(&incoming)?
            );
            assert!(fixture.ingest(&incoming, true).is_err());
            assert_eq!(fixture.rows(id)?, legacy_rows);

            // Negative control: authorized but partial receipt MUST refuse!
            let mut partial = incoming.clone();
            partial.metadata_json["cass"][provider.metadata_key()]["partial"] =
                serde_json::json!(true);
            with_source_prefix_reconciliation_authorized(true, || {
                assert!(
                    !fixture
                        .storage
                        .source_prefix_reconciliation_needed(&partial)?
                );
                assert!(fixture.ingest(&partial, true).is_err());
                Ok::<(), anyhow::Error>(())
            })?;
            assert_eq!(fixture.rows(id)?, legacy_rows);

            // Authorized complete inactive source reconciles in place,
            // preserving conversation ID and setting prefix requirement.
            let outcome = with_source_prefix_reconciliation_authorized(true, || {
                assert!(
                    fixture
                        .storage
                        .source_prefix_reconciliation_needed(&incoming)?
                );
                fixture.ingest(&incoming, true)
            })?;
            assert_eq!(outcome.conversation_id, id);
            assert!(!outcome.conversation_inserted);
            assert!(outcome.source_prefix_reconciled);
            assert_eq!(outcome.updated_indices, [0, 1, 2]);
            let reconciled_msgs = fixture.storage.fetch_messages(id)?;
            assert_eq!(reconciled_msgs.len(), 3);
            assert_eq!(reconciled_msgs[0].content, incoming.messages[0].content);

            // Repeat authorized ingest on an already-matching conversation MUST
            // NOT re-segment (preserves exact message IDs).
            let ids_before: Vec<Option<i64>> = reconciled_msgs.iter().map(|m| m.id).collect();
            let repeat = with_source_prefix_reconciliation_authorized(true, || {
                assert!(
                    !fixture
                        .storage
                        .source_prefix_reconciliation_needed(&incoming)?
                );
                fixture.ingest(&incoming, true)
            })?;
            assert!(!repeat.source_prefix_reconciled);
            assert!(repeat.updated_indices.is_empty());
            let ids_after: Vec<Option<i64>> = fixture
                .storage
                .fetch_messages(id)?
                .iter()
                .map(|m| m.id)
                .collect();
            assert_eq!(ids_after, ids_before);
        }
    }

    // 2. Late-slice divergence (`idx >= slice_len`): Slice 0 matches canonical
    //    rows while Slice 1 diverges; with late-slice conflict proof, Slice 0
    //    reconciles atomically and Slice 1 appends cleanly.
    let fixture = Fixture::new(4, false, true)?;
    let mut incoming = fixture.conversation.clone();
    incoming.metadata_json["cass"][StablePrefixProvider::Codex.metadata_key()]["partial"] =
        serde_json::json!(false);
    let mut legacy = fixture.legacy(4);
    legacy.messages[3].content = "legacy late-slice drifted turn 3".to_owned();
    let id = fixture.seed(&legacy)?;

    let mut slice0 = incoming.clone();
    slice0.messages = incoming.messages[..2].to_vec();
    let mut slice1 = incoming.clone();
    slice1.messages = incoming.messages[2..].to_vec();

    with_source_prefix_reconciliation_authorized(true, || {
        assert!(
            !fixture
                .storage
                .source_prefix_has_reconcilable_conflict(&slice0)?
        );
        assert!(
            fixture
                .storage
                .source_prefix_has_reconcilable_conflict(&slice1)?
        );
        let first_outcome = with_source_prefix_late_slice_conflict_proven(true, || {
            fixture
                .storage
                .insert_conversations_batched_with_completion(
                    &[(fixture.agent, None, &slice0)],
                    false,
                    None,
                )
        })?
        .pop()
        .context("slice 0 outcome")?;
        assert!(first_outcome.source_prefix_reconciled);
        assert_eq!(first_outcome.conversation_id, id);

        let second_outcome = fixture
            .storage
            .insert_conversations_batched_with_completion(
                &[(fixture.agent, None, &slice1)],
                false,
                Some(&fixture.completion()),
            )?
            .pop()
            .context("slice 1 outcome")?;
        assert!(!second_outcome.source_prefix_reconciled);
        assert_eq!(second_outcome.inserted_indices, [2, 3]);
        Ok::<(), anyhow::Error>(())
    })?;
    let final_msgs = fixture.storage.fetch_messages(id)?;
    assert_eq!(final_msgs.len(), 4);
    assert_eq!(final_msgs[3].content, incoming.messages[3].content);

    // 3. Negative control: a distinct live sibling path MUST NOT reconcile over
    //    another live canonical file even when explicitly authorized.
    let fixture = Fixture::new(2, false, true)?;
    let mut incoming = fixture.conversation.clone();
    incoming.metadata_json["cass"][StablePrefixProvider::Codex.metadata_key()]["partial"] =
        serde_json::json!(false);
    let other_live = fixture._directory.path().join("rollout-other-live.jsonl");
    fs::write(&other_live, "live sibling file\n")?;
    let mut legacy = fixture.legacy(2);
    legacy.source_path = other_live;
    legacy.messages[0].content = "distinct live sibling content".to_owned();
    let id = fixture.seed(&legacy)?;
    let before = fixture.rows(id)?;
    with_source_prefix_reconciliation_authorized(true, || {
        assert!(
            !fixture
                .storage
                .source_prefix_reconciliation_needed(&incoming)?
        );
        assert!(fixture.ingest(&incoming, true).is_err());
        Ok::<(), anyhow::Error>(())
    })?;
    assert_eq!(fixture.rows(id)?, before);
    Ok(())
}

#[path = "codex_prefix_tests/preflight_tests.rs"]
mod preflight_tests;

#[path = "codex_prefix_tests/sqlite_recovery_tests.rs"]
mod sqlite_recovery_tests;
