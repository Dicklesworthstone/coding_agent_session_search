//! Canonical publication boundaries using real storage and native hash vectors.

use super::*;
use crate::franken_sync::compat::TransactionExt;
use crate::model::types::{Agent, AgentKind, MessageRole};
use crate::search::semantic_coverage::SemanticParentReader;
use std::sync::Mutex;

struct Fixture {
    root: tempfile::TempDir,
    storage: FrankenStorage,
    agent: i64,
    conversation: Conversation,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&root.path().join("agent_search.db"))?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let conversation = Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some("coverage-publication".into()),
            title: Some("Coverage proof".into()),
            source_path: root.path().join("source.jsonl"),
            started_at: Some(1000),
            ended_at: None,
            approx_tokens: None,
            metadata_json: serde_json::Value::Null,
            source_id: "local".into(),
            origin_host: None,
            messages: vec![message(0)],
        };
        storage.insert_conversation_tree(agent, None, &conversation)?;
        Ok(Self {
            root,
            storage,
            agent,
            conversation,
        })
    }

    fn append(&mut self) -> Result<()> {
        self.conversation
            .messages
            .push(message(i64::try_from(self.conversation.messages.len())?));
        self.storage
            .insert_conversation_tree(self.agent, None, &self.conversation)?;
        Ok(())
    }

    fn publish(&self, indexer: &SemanticIndexer) -> Result<SemanticBackfillBatchOutcome> {
        let mut manifest = SemanticManifest::load_or_default(self.root.path())?;
        let count = crate::indexer::count_total_conversations_exact(&self.storage)?;
        indexer.run_backfill_from_storage(
            &self.storage,
            self.root.path(),
            &mut manifest,
            SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: crate::indexer::lexical_rebuild_content_fingerprint(
                    &self.storage,
                    count,
                )?,
                model_revision: "hash".into(),
                max_conversations: 64,
            },
        )
    }
}

fn message(idx: i64) -> Message {
    Message {
        id: None,
        idx,
        role: MessageRole::User,
        author: None,
        created_at: Some(1000 + idx),
        content: format!("canonical publication evidence passage number {idx}"),
        extra_json: serde_json::Value::Null,
        snippets: Vec::new(),
    }
}

#[test]
fn complete_backfill_seals_owner_and_caches_its_parent_proof() -> Result<()> {
    let fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    assert!(fixture.publish(&indexer)?.published);
    let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let certificate = &manifest.coverage[indexer.embedder_id()];
    let artifact = manifest.fast_tier.as_ref().context("published fast tier")?;
    assert!(certificate.matches_artifact(artifact));
    assert!(artifact.index_path.starts_with("vector_index/served/"));
    assert_ne!(
        fixture.root.path().join(&artifact.index_path),
        vector_index_path(fixture.root.path(), indexer.embedder_id())
    );
    assert_eq!(certificate.parent_count, 1);
    assert_eq!(
        SemanticParentReader::open(fixture.root.path(), certificate)?.count(),
        1
    );
    assert_eq!(
        fixture
            .storage
            .get_last_embedded_message_id(indexer.embedder_id())?,
        Some(certificate.max_message_id)
    );
    assert!(
        fixture.publish(&indexer)?.unchanged,
        "first completed run must leave a usable skip hint"
    );

    // Missing/corrupt proofs must force repair instead of authorizing an
    // unchanged success from vector and archive stamps alone.
    let parent_path = fixture.root.path().join(&certificate.parent_path);
    let mut file = fs::OpenOptions::new().write(true).open(parent_path)?;
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(0))?;
    file.write_all(b"BROKEN!!")?;
    file.sync_all()?;
    assert!(
        indexer
            .completed_backfill_fingerprint(
                &fixture.storage,
                fixture.root.path(),
                &manifest,
                TierKind::Fast,
                "hash",
            )?
            .is_none()
    );
    Ok(())
}

type Mutation = Box<dyn FnOnce() -> Result<()> + Send>;

struct MutatingHash {
    inner: HashEmbedder,
    once: Mutex<Option<Mutation>>,
}

impl Embedder for MutatingHash {
    fn embed_sync(&self, text: &str) -> crate::search::embedder::EmbedderResult<Vec<f32>> {
        self.inner.embed_sync(text)
    }
    fn embed_batch_sync(
        &self,
        texts: &[&str],
    ) -> crate::search::embedder::EmbedderResult<Vec<Vec<f32>>> {
        if let Some(mutate) = self.once.lock().unwrap().take() {
            mutate().map_err(
                |error| crate::search::embedder::EmbedderError::EmbeddingFailed {
                    model: self.inner.id().into(),
                    source: Box::new(std::io::Error::other(error.to_string())),
                },
            )?;
        }
        self.inner.embed_batch_sync(texts)
    }
    fn dimension(&self) -> usize {
        self.inner.dimension()
    }
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn is_semantic(&self) -> bool {
        self.inner.is_semantic()
    }
    fn category(&self) -> frankensearch::ModelCategory {
        self.inner.category()
    }
    fn tier(&self) -> frankensearch::ModelTier {
        self.inner.tier()
    }
}

#[test]
fn ingest_during_embedding_preserves_owner_and_captured_watermark_then_recovers() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    fixture.publish(&indexer)?;
    let original = SemanticManifest::load_or_default(fixture.root.path())?;
    let original_watermark = fixture
        .storage
        .get_last_embedded_message_id(indexer.embedder_id())?;
    fixture.append()?;
    let mut next = fixture.conversation.clone();
    next.messages.push(message(2));
    let database = fixture.storage.database_path()?;
    let agent = fixture.agent;
    let mut racing = SemanticIndexer::new("hash", None)?;
    racing.exact_reuse = false;
    racing.embedder = Box::new(MutatingHash {
        inner: HashEmbedder::default(),
        once: Mutex::new(Some(Box::new(move || {
            FrankenStorage::open(&database)?.insert_conversation_tree(agent, None, &next)?;
            Ok(())
        }))),
    });
    assert!(fixture.publish(&racing).is_err());
    let after = SemanticManifest::load_or_default(fixture.root.path())?;
    assert_eq!(original.coverage, after.coverage);
    assert_eq!(original.fast_tier, after.fast_tier);
    assert_eq!(
        fixture
            .storage
            .get_last_embedded_message_id(indexer.embedder_id())?,
        original_watermark
    );
    assert!(fixture.publish(&indexer)?.published);
    let recovered = SemanticManifest::load_or_default(fixture.root.path())?;
    assert_eq!(recovered.coverage[indexer.embedder_id()].max_message_id, 3);
    assert_eq!(
        recovered
            .fast_tier
            .as_ref()
            .map(|artifact| artifact.doc_count),
        Some(3)
    );
    Ok(())
}

#[test]
fn uncommitted_and_unproven_builds_cannot_retire_certified_generation() -> Result<()> {
    let fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    fixture.publish(&indexer)?;
    let original = SemanticManifest::load_or_default(fixture.root.path())?;
    let mut transaction = fixture.storage.raw().transaction()?;
    assert!(SemanticBuildSnapshot::capture(&fixture.storage, indexer.embedder_id()).is_err());
    assert!(fixture.publish(&indexer).is_err());
    transaction.rollback()?;

    let mut manifest = original.clone();
    let error = indexer
        .run_backfill_batch(
            &[EmbeddingInput::new(999, "unproven caller supplied passage")],
            fixture.root.path(),
            &mut manifest,
            SemanticBackfillBatchPlan {
                tier: TierKind::Fast,
                db_fingerprint: "caller-only".into(),
                model_revision: "hash".into(),
                total_conversations: 1,
                conversations_in_batch: 1,
                last_offset: 1,
                cursor_exhausted: true,
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("without canonical coverage"));
    assert_eq!(
        SemanticManifest::load_or_default(fixture.root.path())?,
        original
    );
    Ok(())
}

#[test]
fn parent_damage_during_embedding_cannot_replace_the_previous_serving_owner() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    fixture.publish(&indexer)?;
    let original = SemanticManifest::load_or_default(fixture.root.path())?;
    let old_parent = fixture
        .root
        .path()
        .join(&original.coverage[indexer.embedder_id()].parent_path);
    let served = fixture.root.path().join("vector_index/served");
    fixture.append()?;
    let mut racing = SemanticIndexer::new("hash", None)?;
    racing.exact_reuse = false;
    racing.embedder = Box::new(MutatingHash {
        inner: HashEmbedder::default(),
        once: Mutex::new(Some(Box::new(move || {
            use std::io::Write;
            let mut damaged = 0;
            for entry in fs::read_dir(served)? {
                let path = entry?.path();
                if path.extension().is_some_and(|value| value == "parents") && path != old_parent {
                    let mut file = fs::OpenOptions::new().write(true).open(path)?;
                    file.write_all(b"BROKEN!!")?;
                    file.sync_all()?;
                    damaged += 1;
                }
            }
            anyhow::ensure!(damaged == 1, "expected one newly prepared parent proof");
            Ok(())
        }))),
    });
    let error = fixture.publish(&racing).unwrap_err();
    assert!(
        format!("{error:#}").contains("authenticate semantic parent proof before publication"),
        "the injected damage must reach the publication authentication check: {error:#}"
    );
    let after = SemanticManifest::load_or_default(fixture.root.path())?;
    assert_eq!(after.coverage, original.coverage);
    assert_eq!(after.fast_tier, original.fast_tier);
    assert_eq!(
        SemanticParentReader::open(
            fixture.root.path(),
            &original.coverage[indexer.embedder_id()],
        )?
        .count(),
        1
    );
    assert_eq!(
        fixture
            .storage
            .get_last_embedded_message_id(indexer.embedder_id())?,
        Some(original.coverage[indexer.embedder_id()].max_message_id)
    );
    Ok(())
}

#[test]
fn missing_checkpoint_vectors_restart_full_coverage_without_resurrecting_the_cursor() -> Result<()>
{
    let fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    let mut second = fixture.conversation.clone();
    second.external_id = Some("coverage-second".into());
    second.source_path = fixture.root.path().join("second.jsonl");
    fixture
        .storage
        .insert_conversation_tree(fixture.agent, None, &second)?;
    let fingerprint = crate::indexer::lexical_rebuild_content_fingerprint(&fixture.storage, 2)?;
    let plan = SemanticBackfillStoragePlan {
        tier: TierKind::Fast,
        db_fingerprint: fingerprint,
        model_revision: "hash".into(),
        max_conversations: 1,
    };
    let mut manifest = SemanticManifest::default();
    let first = indexer.run_backfill_from_storage(
        &fixture.storage,
        fixture.root.path(),
        &mut manifest,
        plan.clone(),
    )?;
    assert!(first.checkpoint_saved && !first.published);
    assert!(
        manifest
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.last_offset > 0)
    );
    // Retain the old file as forensic evidence while making its recorded
    // staging pathname unavailable, as after an interrupted publication.
    fs::rename(
        &first.index_path,
        fixture.root.path().join("interrupted-stage.fsvi"),
    )?;
    let mut stale = manifest.clone();
    let expected = manifest.clone();
    manifest
        .checkpoint
        .as_mut()
        .context("checkpoint")?
        .saved_at_ms += 1;
    manifest.save_if_unchanged(fixture.root.path(), Some(&expected))?;
    assert!(
        indexer
            .run_backfill_from_storage(
                &fixture.storage,
                fixture.root.path(),
                &mut stale,
                plan.clone(),
            )
            .is_err()
    );
    assert_eq!(
        SemanticManifest::load_or_default(fixture.root.path())?,
        manifest,
        "missing staging must not erase a later publisher's checkpoint"
    );
    let mut full_plan = plan.clone();
    full_plan.max_conversations = 64;
    let recovered = indexer.run_backfill_from_storage(
        &fixture.storage,
        fixture.root.path(),
        &mut manifest,
        full_plan,
    )?;
    assert!(recovered.published);
    assert_eq!(
        manifest.fast_tier.as_ref().map(|record| record.doc_count),
        Some(2)
    );
    assert_eq!(manifest.coverage[indexer.embedder_id()].parent_count, 2);
    assert!(manifest.checkpoint.is_none());
    Ok(())
}

#[test]
fn same_count_mutation_cannot_inherit_a_completed_cache_boundary() -> Result<()> {
    let fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    fixture.publish(&indexer)?;
    let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let artifact = manifest.fast_tier.as_ref().context("artifact")?;
    let plan = SemanticBackfillStoragePlan {
        tier: TierKind::Fast,
        db_fingerprint: artifact.db_fingerprint.clone(),
        model_revision: "hash".into(),
        max_conversations: 64,
    };
    let (_, mut cache) = indexer
        .completed_backfill_cache(&fixture.storage, fixture.root.path(), &manifest, &plan)?
        .context("completed cache")?;
    let mut source = fixture
        .storage
        .get_source("local")?
        .context("local source")?;
    source.host_label = Some("changed canonical source host".into());
    fixture.storage.upsert_source(&source)?;
    let newer = fixture
        .storage
        .semantic_archive_state()?
        .context("new canonical boundary")?;
    assert_eq!(
        crate::indexer::lexical_rebuild_content_fingerprint(&fixture.storage, 1)?,
        plan.db_fingerprint
    );
    cache.archive = BackfillFilePair::archive(&fixture.storage).context("new physical boundary")?;
    let cache_path = fixture
        .root
        .path()
        .join(VECTOR_INDEX_DIR)
        .join(".completed-backfill-fast-fnv1a-384.json");
    persist_completed_backfill_cache(fixture.root.path(), &cache_path, &cache);
    assert!(
        indexer
            .completed_backfill_cache(&fixture.storage, fixture.root.path(), &manifest, &plan)?
            .is_none()
    );
    // No publication authority or watermark was advanced by the skip hint.
    assert!(manifest.coverage[indexer.embedder_id()].mutation_seq < newer.mutation_seq);
    Ok(())
}

#[test]
fn gh587_backfill_converges_across_wal_checkpoint_and_non_canonical_writes_during_embedding()
-> Result<()> {
    // Exercise both the fresh-build path (no prior artifact) and the reconcile
    // path (existing candidate artifact with new appended conversation) under:
    //   1) WAL checkpoint (TRUNCATE) mid-embedding, and
    //   2) non-canonical bookkeeping writes (meta watermark + unrelated table)
    //      mid-embedding.
    for reconcile_path in [false, true] {
        for benign_event in ["wal_checkpoint", "non_canonical_write"] {
            let mut fixture = Fixture::new()?;
            let baseline = SemanticIndexer::new("hash", None)?;
            if reconcile_path {
                assert!(fixture.publish(&baseline)?.published);
                fixture.append()?;
            }
            let database = fixture.storage.database_path()?;
            let mut indexer = SemanticIndexer::new("hash", None)?;
            indexer.embedder = Box::new(MutatingHash {
                inner: HashEmbedder::default(),
                once: Mutex::new(Some(Box::new(move || {
                    let handle = FrankenStorage::open(&database)?;
                    match benign_event {
                        "wal_checkpoint" => {
                            let _ = handle.raw().query("PRAGMA wal_checkpoint(TRUNCATE);")?;
                        }
                        "non_canonical_write" => {
                            handle.set_last_embedded_message_id("other-tier-watermark", 77)?;
                            handle.raw().execute(
                                "CREATE TABLE IF NOT EXISTS gh587_non_canonical (id INTEGER PRIMARY KEY, val TEXT)",
                            )?;
                            handle.raw().execute(
                                "INSERT OR REPLACE INTO gh587_non_canonical VALUES (1, 'bookkeeping')",
                            )?;
                            let _ = handle.raw().query("PRAGMA wal_checkpoint(TRUNCATE);")?;
                        }
                        _ => unreachable!(),
                    }
                    let _ = handle.close_without_checkpoint();
                    Ok(())
                }))),
            });
            let outcome = fixture.publish(&indexer)?;
            assert!(
                outcome.published,
                "frozen archive must converge across {benign_event} (reconcile={reconcile_path})"
            );
            let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
            let certificate = &manifest.coverage[indexer.embedder_id()];
            let expected_docs = if reconcile_path { 2 } else { 1 };
            assert_eq!(certificate.doc_count, expected_docs);
            assert_eq!(
                fixture
                    .storage
                    .get_last_embedded_message_id(indexer.embedder_id())?,
                Some(certificate.max_message_id)
            );
        }
    }

    // Negative controls: raw SQL content mutation AND raw SQL conversation
    // title/provenance mutation during embedding MUST still fail closed and
    // preserve the earlier certified generation intact.
    for raw_sql in [
        "UPDATE messages SET content = 'raw sql content tamper during embedding' WHERE id = 1",
        "UPDATE conversations SET title = 'raw sql title tamper during embedding' WHERE id = 1",
    ] {
        let mut fixture = Fixture::new()?;
        let baseline = SemanticIndexer::new("hash", None)?;
        assert!(fixture.publish(&baseline)?.published);
        let original = SemanticManifest::load_or_default(fixture.root.path())?;
        fixture.append()?;
        let database = fixture.storage.database_path()?;
        let sql = raw_sql.to_owned();
        let mut racing = SemanticIndexer::new("hash", None)?;
        racing.embedder = Box::new(MutatingHash {
            inner: HashEmbedder::default(),
            once: Mutex::new(Some(Box::new(move || {
                let handle = FrankenStorage::open(&database)?;
                handle.raw().execute(&sql)?;
                let _ = handle.close_without_checkpoint();
                Ok(())
            }))),
        });
        let err = fixture.publish(&racing).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("canonical archive changed")
                || rendered.contains("canonical semantic build boundary changed"),
            "raw SQL mutation `{raw_sql}` must fail closed; got: {rendered}"
        );
        let after = SemanticManifest::load_or_default(fixture.root.path())?;
        assert_eq!(after.coverage, original.coverage);
        assert_eq!(after.fast_tier, original.fast_tier);
    }
    Ok(())
}

#[test]
fn gh595_completed_cache_survives_empty_wal_and_noop_index_but_catches_raw_sql_and_real_append()
-> Result<()> {
    let mut fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    let first = fixture.publish(&indexer)?;
    assert!(first.published && !first.unchanged);
    let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let fingerprint = manifest.fast_tier.as_ref().unwrap().db_fingerprint.clone();

    // 1) Immediately after publishing (including hash watermark certification +
    //    checkpoint), the completed cache hits in O(1).
    assert_eq!(
        indexer.completed_backfill_fingerprint(
            &fixture.storage,
            fixture.root.path(),
            &manifest,
            TierKind::Fast,
            "hash",
        )?,
        Some(fingerprint.clone())
    );

    // 2) Benign empty-WAL churn (e.g. a passive checkpoint/reopen updating
    //    empty `-wal` mtime/ctime while `main` is untouched and WAL has zero
    //    valid frames) must NOT invalidate the O(1) skip cache.
    let db_path = fixture.storage.database_path()?;
    let wal_path = crate::storage::sqlite::database_sidecar_path(&db_path, "-wal");
    if wal_path.exists() {
        let wal_file = fs::OpenOptions::new().write(true).open(&wal_path)?;
        wal_file.set_modified(SystemTime::now() + std::time::Duration::from_secs(2))?;
    }
    assert_eq!(
        indexer.completed_backfill_fingerprint(
            &fixture.storage,
            fixture.root.path(),
            &manifest,
            TierKind::Fast,
            "hash",
        )?,
        Some(fingerprint.clone())
    );
    let noop_after_wal = fixture.publish(&indexer)?;
    assert!(noop_after_wal.unchanged && noop_after_wal.published);
    assert_eq!(noop_after_wal.embedded_docs, 0);

    // 3) Simulate a zero-change `cass index` run that writes only non-canonical
    //    `meta` timestamps (`last_scan_ts`, `last_indexed_at`) and checkpoints.
    let candidates =
        capture_completed_backfill_rebind_candidates(&fixture.storage, fixture.root.path());
    assert!(
        !candidates.is_empty(),
        "pre-validated completed cache must be captured before no-op index bookkeeping"
    );
    fixture.storage.set_last_scan_ts(1_797_500_000_000)?;
    fixture.storage.set_last_indexed_at(1_797_500_000_000)?;
    let _ = fixture
        .storage
        .raw()
        .query("PRAGMA wal_checkpoint(TRUNCATE);")?;
    rebind_completed_backfill_caches_after_noop_index(&db_path, fixture.root.path(), candidates);
    assert_eq!(
        indexer.completed_backfill_fingerprint(
            &fixture.storage,
            fixture.root.path(),
            &manifest,
            TierKind::Fast,
            "hash",
        )?,
        Some(fingerprint.clone()),
        "completed backfill cache must stay hot after zero-change index metadata writes"
    );
    let noop_after_index = fixture.publish(&indexer)?;
    assert!(noop_after_index.unchanged && noop_after_index.published);
    assert_eq!(noop_after_index.embedded_docs, 0);

    // 4) Negative control A: a real canonical append MUST NOT be rebound into a
    //    stale skip cache and MUST trigger real incremental embedding.
    let candidates_before_append =
        capture_completed_backfill_rebind_candidates(&fixture.storage, fixture.root.path());
    assert!(!candidates_before_append.is_empty());
    fixture.append()?;
    let _ = fixture
        .storage
        .raw()
        .query("PRAGMA wal_checkpoint(TRUNCATE);")?;
    rebind_completed_backfill_caches_after_noop_index(
        &db_path,
        fixture.root.path(),
        candidates_before_append,
    );
    assert_eq!(
        indexer.completed_backfill_fingerprint(
            &fixture.storage,
            fixture.root.path(),
            &manifest,
            TierKind::Fast,
            "hash",
        )?,
        None,
        "rebind must refuse when canonical archive state or max_message_id advanced"
    );
    let inc = fixture.publish(&indexer)?;
    assert!(!inc.unchanged && inc.published);
    assert_eq!(inc.embedded_docs, 1);

    // 5) Negative control B: a raw SQL mutation BEFORE a no-op index MUST fail
    //    pre-capture (empty candidates) and MUST invalidate the skip cache.
    let manifest_after_inc = SemanticManifest::load_or_default(fixture.root.path())?;
    fixture
        .storage
        .raw()
        .execute("UPDATE messages SET content = 'raw sql tamper before noop index' WHERE id = 1")?;
    let candidates_after_tamper =
        capture_completed_backfill_rebind_candidates(&fixture.storage, fixture.root.path());
    assert!(
        candidates_after_tamper.is_empty(),
        "raw SQL mutation must prevent pre-capture of completed skip caches"
    );
    assert_eq!(
        indexer.completed_backfill_fingerprint(
            &fixture.storage,
            fixture.root.path(),
            &manifest_after_inc,
            TierKind::Fast,
            "hash",
        )?,
        None
    );
    let repaired = fixture.publish(&indexer)?;
    assert!(!repaired.unchanged && repaired.published);
    assert_eq!(repaired.embedded_docs, 1);
    Ok(())
}

#[test]
fn gh595_full_build_seeds_replay_cache_for_delta_journal_hit_and_emits_parent_proof_events()
-> Result<()> {
    let fixture = Fixture::new()?;
    for idx in 1..20_i64 {
        let mut conv = fixture.conversation.clone();
        conv.external_id = Some(format!("seed-conv-{idx}"));
        conv.title = Some(format!("Seeded conversation {idx}"));
        conv.source_path = fixture.root.path().join(format!("seed-{idx}.jsonl"));
        conv.messages = vec![message(0), message(1)];
        fixture
            .storage
            .insert_conversation_tree(fixture.agent, None, &conv)?;
    }

    let indexer = SemanticIndexer::new("hash", None)?;
    let initial = fixture.publish(&indexer)?;
    assert!(initial.published && !initial.unchanged);

    // Initial single-batch full build must have seeded the replay cache on disk
    // (or in memory when CASS_SOURCE_INGEST_REUSE is false).
    let mut appended = fixture.conversation.clone();
    appended.external_id = Some("delta-conv-21".into());
    appended.title = Some("Delta conversation 21".into());
    appended.source_path = fixture.root.path().join("delta-21.jsonl");
    appended.messages = vec![message(0)];
    fixture
        .storage
        .insert_conversation_tree(fixture.agent, None, &appended)?;

    let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let artifact = manifest.fast_tier.as_ref().context("published fast tier")?;
    let served_path = fixture.root.path().join(&artifact.index_path);
    let readonly = FsVectorIndex::open_read_only(&served_path)?;
    let existing_ids = reuse_ids::CandidateIds::new(&readonly, || Ok(()))?;
    let count = crate::indexer::count_total_conversations_exact(&fixture.storage)?;
    let plan = SemanticBackfillStoragePlan {
        tier: TierKind::Fast,
        db_fingerprint: crate::indexer::lexical_rebuild_content_fingerprint(
            &fixture.storage,
            count,
        )?,
        model_revision: "hash".into(),
        max_conversations: 64,
    };
    let (selection, _proof) = indexer.replay_cache.select(
        &indexer,
        &fixture.storage,
        fixture.root.path(),
        &plan,
        &existing_ids,
        SemanticCheckpointCaps::unlimited(),
        &SemanticProgressSink::disabled(),
    )?;
    assert_eq!(
        selection.replayed_conversations, 1,
        "first incremental backfill after full build must hit the seeded replay journal and replay ONLY the 1 newly added conversation, not all 21"
    );
    assert_eq!(selection.inputs.len(), 1);
    drop(readonly);

    // Verify full incremental reconcile publishes cleanly and emits explicit
    // post-replay progress phases (`packet_replay_done`, `parent_proof_*`,
    // `staging_write_*`, `publish_*`) so operators can distinguish parent-proof
    // and compaction work from generation publication (GH #594).
    let mut manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let progress_path = fixture.root.path().join("reconcile-progress.jsonl");
    let sink = SemanticProgressSink::open_at_path(&progress_path, "fast", indexer.embedder_id());
    let inc = indexer.run_backfill_from_storage_with_sink(
        &fixture.storage,
        fixture.root.path(),
        &mut manifest,
        plan,
        &sink,
    )?;
    drop(sink);
    assert!(inc.published && !inc.unchanged);
    assert_eq!(inc.embedded_docs, 1);

    let events: Vec<String> = fs::read_to_string(&progress_path)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .unwrap()
                .get("event")
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    for expected in [
        "selection_start",
        "packet_replay_start",
        "packet_replay_done",
        "parent_proof_start",
        "parent_proof_done",
        "selection_done",
        "embed_batch_start",
        "embed_batch_done",
        "staging_write_start",
        "staging_write_done",
        "publish_start",
        "publish_done",
        "complete",
    ] {
        assert!(
            events.iter().any(|ev| ev == expected),
            "expected `{expected}` event in reconcile progress stream; got {events:?}"
        );
    }
    let replay_done = events
        .iter()
        .position(|e| e == "packet_replay_done")
        .unwrap();
    let parent_start = events
        .iter()
        .position(|e| e == "parent_proof_start")
        .unwrap();
    let parent_done = events
        .iter()
        .position(|e| e == "parent_proof_done")
        .unwrap();
    let staging_start = events
        .iter()
        .position(|e| e == "staging_write_start")
        .unwrap();
    let publish_start = events.iter().position(|e| e == "publish_start").unwrap();
    assert!(
        replay_done < parent_start
            && parent_start < parent_done
            && parent_done < staging_start
            && staging_start < publish_start,
        "post-replay parent-proof and staging phases must be visibly ordered before publish; got {events:?}"
    );
    Ok(())
}

#[test]
fn gh594_deferred_certified_candidate_copy_falls_back_on_corruption() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let indexer = SemanticIndexer::new("hash", None)?;
    assert!(fixture.publish(&indexer)?.published);

    // Corrupt the certified served FSVI on disk after publication.
    let manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let certificate = &manifest.coverage[indexer.embedder_id()];
    let served_path = fixture.root.path().join(&certificate.artifact_path);
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new().write(true).open(&served_path)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"CORRUPT!")?;
        file.sync_all()?;
    }

    // Append a message and backfill: SHA-256 verification must detect the
    // corruption and cleanly rebuild all canonical vectors from scratch.
    fixture.append()?;
    let recovered = fixture.publish(&indexer)?;
    assert!(recovered.published && !recovered.unchanged);
    assert_eq!(
        recovered.embedded_docs, 2,
        "corrupted certified candidate must trigger full canonical rebuild instead of reusing bad bytes"
    );
    let repaired_manifest = SemanticManifest::load_or_default(fixture.root.path())?;
    let repaired_cert = &repaired_manifest.coverage[indexer.embedder_id()];
    assert_eq!(repaired_cert.doc_count, 2);
    assert_ne!(repaired_cert.artifact_sha256, certificate.artifact_sha256);
    Ok(())
}
