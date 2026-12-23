//! GH538: source receipts must bound watch retries without hiding unpublished
//! content. These tests use real connector parsing, canonical transactions and
//! Quill publication; the active-source control holds a real advisory lock.

use super::*;
use frankensearch::quill::query::{Query, QueryField};
use serial_test::serial;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    kind: ConnectorKind,
    root: ScanRoot,
    options: IndexOptions,
    index_path: PathBuf,
    previous_active_skip: bool,
}

impl Fixture {
    fn new(kind: ConnectorKind) -> Result<Self> {
        let temp = TempDir::new()?;
        let data = temp.path().join("cass-data");
        fs::create_dir_all(&data)?;
        let root = ScanRoot::local(temp.path().join(match kind {
            ConnectorKind::Codex => ".codex/sessions",
            ConnectorKind::Claude => ".claude/projects/receipt-project",
            ConnectorKind::Hermes => ".hermes",
            other => anyhow::bail!("unsupported watch fixture connector: {other:?}"),
        }));
        fs::create_dir_all(&root.path)?;
        let index_path = index_dir(&data)?;
        let options = IndexOptions {
            full: false,
            watch: true,
            force_rebuild: false,
            db_path: data.join("agent_search.db"),
            data_dir: data,
            semantic: false,
            build_hnsw: false,
            embedder: "hash".into(),
            progress: None,
            watch_once_paths: None,
            watch_interval_secs: 1,
        };
        Ok(Self {
            _temp: temp,
            kind,
            root,
            options,
            index_path,
            previous_active_skip: ACTIVE_SESSION_SOURCE_SKIP_OBSERVED
                .swap(false, Ordering::Relaxed),
        })
    }

    fn path(&self, id: &str) -> PathBuf {
        self.root.path.join(format!("rollout-{id}.jsonl"))
    }

    fn source(&self, id: &str, text: &str) -> Result<PathBuf> {
        let path = self.path(id);
        let mut file = File::create(&path)?;
        if self.kind == ConnectorKind::Codex {
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "timestamp": "2025-09-30T15:42:00.000Z", "type": "session_meta",
                    "payload": {"id": id, "cwd": "/receipt-workspace"}
                })
            )?;
        }
        drop(file);
        self.append(&path, id, text)?;
        Ok(path)
    }

    /// Append one record as a writer that has finished: the source is closed
    /// and, like a new source, carries an old mtime. Activity is modeled only
    /// by a held advisory lock. Stable-prefix admission treats a write inside
    /// the recent-write window as an active source and defers it, regardless
    /// of the active-source filter these tests build.
    fn append(&self, path: &Path, id: &str, text: &str) -> Result<()> {
        let record = if self.kind == ConnectorKind::Codex {
            serde_json::json!({
                "timestamp": "2025-09-30T15:43:00.000Z", "type": "response_item",
                "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": text}]}
            })
        } else {
            serde_json::json!({
                "timestamp": "2025-09-30T15:43:00.000Z", "type": "user",
                "sessionId": id, "uuid": format!("{id}-{text}"), "cwd": "/receipt-workspace",
                "message": {"role": "user", "content": text}
            })
        };
        let mut file = OpenOptions::new().append(true).open(path)?;
        writeln!(file, "{record}")?;
        drop(file);
        age_source(path)
    }

    fn roots(&self) -> [(ConnectorKind, ScanRoot); 1] {
        [(self.kind, self.root.clone())]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        ACTIVE_SESSION_SOURCE_SKIP_OBSERVED.store(self.previous_active_skip, Ordering::Relaxed);
    }
}

struct Handles {
    storage: Mutex<FrankenStorage>,
    index: Mutex<Option<TantivyIndex>>,
    state: Mutex<HashMap<ConnectorKind, i64>>,
}

impl Handles {
    fn open(fixture: &Fixture) -> Result<Self> {
        Ok(Self {
            storage: Mutex::new(FrankenStorage::open(&fixture.options.db_path)?),
            index: Mutex::new(Some(TantivyIndex::open_or_create(&fixture.index_path)?)),
            state: Mutex::new(load_watch_state(&fixture.options.data_dir)),
        })
    }

    fn scan(
        &self,
        fixture: &Fixture,
        force_full: bool,
    ) -> Result<(WatchReindexOutcome, BTreeSet<PathBuf>)> {
        let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
        let outcome = reindex_paths_with_semantic_delta(
            &fixture.options,
            vec![fixture.root.path.clone()],
            &fixture.roots(),
            &self.state,
            &self.storage,
            &self.index,
            &fixture.index_path,
            force_full,
            None,
            &filter,
        )?;
        Ok((outcome, filter.take_deferred_sources()))
    }

    fn close(self) -> Result<()> {
        let Self { storage, index, .. } = self;
        drop(index);
        storage.into_inner().unwrap().close()
    }
}

fn age_source(path: &Path) -> Result<()> {
    File::options()
        .write(true)
        .open(path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
    Ok(())
}

fn canonical_rows(handles: &Handles) -> Result<Vec<(i64, i64, i64, String)>> {
    Ok(handles.storage.lock().unwrap().raw().query_map_collect(
        "SELECT conversation_id, id, idx, content FROM messages ORDER BY id",
        &[],
        |row| {
            Ok((
                row.get_typed(0)?,
                row.get_typed(1)?,
                row.get_typed(2)?,
                row.get_typed(3)?,
            ))
        },
    )?)
}

fn search_ids(fixture: &Fixture, term: &str) -> Result<BTreeSet<String>> {
    // These assertions identify message bodies. An unscoped query also
    // matches the conversation title, which every appended message inherits.
    // CASS's parser sanitizes ':' rather than implementing field syntax.
    assert!(
        !term.is_empty()
            && term
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
        "body probes require one normalized term"
    );
    let fields = crate::search::quill_bridge::QuillCassFields::compiled();
    let query = Query::term(vec![QueryField::new(fields.content, 1.0)], term.to_owned());
    search_ids_for_query(fixture, &query)
}

fn search_ids_for_query(fixture: &Fixture, query: &Query) -> Result<BTreeSet<String>> {
    let reader = crate::search::quill_bridge::open_cass_reader(&fixture.index_path)?;
    let page = crate::search::quill_bridge::search_paginated(&reader, query, 512, 0, true)?;
    let ids: BTreeSet<_> = page
        .hits
        .iter()
        .map(|hit| hit.document_id.clone())
        .collect();
    assert_eq!(ids.len(), page.hits.len(), "duplicate lexical identities");
    assert_eq!(page.total_count, Some(ids.len()), "truncated search proof");
    Ok(ids)
}

/// GH #618: a cycle reads only the Hermes sessions that changed, and leaves a
/// record that serves the next one, also after a restart.
#[test]
#[serial]
fn gh618_watch_rereads_only_the_changed_hermes_sessions() -> Result<()> {
    use crate::connectors::hermes::{change_test_store, write_test_store};

    // A build with a local connector never reuses a record: it reads the lot.
    let read = |changed: usize| {
        if env!("CASS_SOURCE_INGEST_REUSE") == "true" {
            changed
        } else {
            3
        }
    };
    let fixture = Fixture::new(ConnectorKind::Hermes)?;
    let store = fixture.root.path.join("state.db");
    write_test_store(&store, &["alpha", "beta", "gamma"])?;
    let cycle = |handles: &Handles, force_full| -> Result<(usize, usize)> {
        let (outcome, deferred) = handles.scan(&fixture, force_full)?;
        assert!(deferred.is_empty(), "{deferred:?}");
        assert!(
            outcome.retry_sources.is_empty(),
            "{:?}",
            outcome.retry_sources
        );
        Ok((outcome.indexed, outcome.published_conversations))
    };
    let records = |handles: &Handles| {
        handles
            .storage
            .lock()
            .unwrap()
            .source_ingest_ledger_entries()
    };

    let handles = Handles::open(&fixture)?;
    assert_eq!(cycle(&handles, true)?, (3, 3));
    assert_eq!(cycle(&handles, false)?, (read(0), 0));

    change_test_store(
        &store,
        "INSERT INTO messages (session_id, role, content, timestamp)
         VALUES ('beta', 'assistant', 'betaappendedgh618', 1700000002.0)",
    )?;
    assert_eq!(cycle(&handles, false)?, (read(1), 1));
    assert_eq!(search_ids(&fixture, "betaappendedgh618")?.len(), 1);
    assert_eq!(canonical_rows(&handles)?.len(), 4);

    // Nothing to publish, but the store's record must follow it.
    let before = records(&handles)?;
    change_test_store(&store, "CREATE TABLE unrelated (value TEXT)")?;
    assert_eq!(cycle(&handles, false)?, (read(0), 0));
    let after = records(&handles)?;
    if read(0) == 0 {
        assert_eq!(before.len(), 1);
        assert_eq!(after.len(), 1);
        assert_ne!(before, after);
    }
    handles.close()?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(cycle(&handles, false)?, (read(0), 0));
    assert_eq!(records(&handles)?, after);
    assert_eq!(canonical_rows(&handles)?.len(), 4);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_body_probe_distinguishes_inherited_title_from_message_content() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let path = fixture.source("oracle", "contentprobeoriginalgh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 1);
    let original = search_ids(&fixture, "contentprobeoriginalgh538")?;
    assert_eq!(original.len(), 1);

    fixture.append(&path, "oracle", "contentprobeappendgh538")?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 1);
    let appended = search_ids(&fixture, "contentprobeappendgh538")?;
    assert_eq!(appended.len(), 1);
    assert!(original.is_disjoint(&appended));
    let both: BTreeSet<_> = original.union(&appended).cloned().collect();
    let rows = canonical_rows(&handles)?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.0 == rows[0].0));
    let parser = frankensearch::quill::query::CassQueryParser::new(
        frankensearch::quill::schema::CASS_SEMANTIC_SCHEMA,
    )?;
    let query = parser.parse(
        "contentprobeoriginalgh538",
        &frankensearch::quill::query::CassQueryFilters::default(),
    );
    assert_eq!(
        search_ids_for_query(&fixture, &query.query)?,
        both,
        "the old all-fields oracle also selects the appended row through its title"
    );
    assert_eq!(search_ids(&fixture, "contentprobeoriginalgh538")?, original);
    assert!(search_ids(&fixture, "contentprobenotpresentgh538")?.is_empty());

    // Content is indexed but not stored in CASS_SEMANTIC_SCHEMA. Bind the
    // hit's stored message index to its canonical SQLite body instead; the
    // independently stored title still carries the original term.
    let reader = crate::search::quill_bridge::open_cass_reader(&fixture.index_path)?;
    let page = crate::search::quill_bridge::search_paginated(&reader, &query.query, 8, 0, true)?;
    let hit = page
        .hits
        .iter()
        .find(|hit| appended.contains(&hit.document_id))
        .context("all-fields query must include the appended message")?;
    let fields = crate::search::quill_bridge::QuillCassFields::compiled();
    assert_eq!(
        crate::search::quill_bridge::stored_u64(&reader, fields.conversation_id, hit.global_docid)?,
        Some(u64::try_from(rows[0].0)?)
    );
    assert_eq!(
        crate::search::quill_bridge::stored_u64(&reader, fields.msg_idx, hit.global_docid)?,
        Some(1)
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.2 == 1)
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>(),
        vec!["contentprobeappendgh538"]
    );
    assert!(
        crate::search::quill_bridge::stored_text(&reader, fields.title, hit.global_docid)?
            .is_some_and(|title| title.contains("contentprobeoriginalgh538"))
    );
    drop(reader);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_checkpoint_requires_published_coverage_and_no_replay_debt() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let source = fixture.source("checkpoint", "checkpointbaselinegh538")?;
    let handles = Handles::open(&fixture)?;
    let refresh = || -> Result<bool> {
        let storage = handles.storage.lock().unwrap();
        let index = handles.index.lock().unwrap();
        refresh_completed_watch_lexical_checkpoint(
            &storage,
            index.as_ref().context("live lexical writer")?,
            &fixture.options.db_path,
            &fixture.index_path,
            false,
        )
    };
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 1);
    assert!(refresh()?);
    let baseline =
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("baseline checkpoint")?;
    assert_eq!(baseline.indexed_docs, 1);
    // Ordinary indexing may do the independent full verification; the live
    // callback must use that observation without cold-scanning old bodies.
    assert_eq!(
        expected_live_lexical_doc_count_cached(
            &handles.storage.lock().unwrap(),
            &fixture.index_path,
            &fixture.options.db_path.to_string_lossy(),
            1,
            None,
        )?,
        1
    );

    // Deliberately omit replay debt as an independent negative control:
    // canonical coverage alone must still reject the old lexical writer.
    let conversation_id = canonical_rows(&handles)?[0].0;
    handles.storage.lock().unwrap().raw().execute_compat(
        // Both fixture records have the same role, author and timestamp.
        // Preserve that projection so later recovery exercises missing
        // lexical coverage, not a conflicting occupied canonical index.
        "INSERT INTO messages(conversation_id, idx, role, author, created_at, content)
         SELECT conversation_id, 1, role, author, created_at, 'checkpointappendgh538'
         FROM messages WHERE conversation_id = ?1 AND idx = 0",
        &[ParamValue::from(conversation_id)],
    )?;
    assert!(!refresh()?);
    assert_eq!(
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("preserved checkpoint")?,
        baseline
    );
    // Even a checkpoint claiming this canonical fingerprint and the old
    // writer's count cannot substitute for independent coverage validation.
    let mut claimed = load_lexical_rebuild_state(&fixture.index_path)?
        .context("checkpoint state to challenge")?;
    claimed.db =
        lexical_rebuild_db_state(&handles.storage.lock().unwrap(), &fixture.options.db_path)?;
    persist_lexical_rebuild_state(&fixture.index_path, &claimed)?;
    let unverified =
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("unverified checkpoint")?;
    assert!(!refresh()?);
    assert_eq!(
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("refused certification")?,
        unverified
    );
    // Real watch ingestion records replay debt in the same canonical
    // transaction. Restore that obligation before exercising its recovery.
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root),
    )?;
    fixture.append(&source, "checkpoint", "checkpointappendgh538")?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 1);
    assert_eq!(search_ids(&fixture, "checkpointappendgh538")?.len(), 1);
    assert!(refresh()?);
    assert_eq!(
        load_lexical_rebuild_checkpoint(&fixture.index_path)?
            .context("advanced checkpoint")?
            .indexed_docs,
        2
    );

    // Canonical hard noise is intentionally absent from the lexical sink.
    // Preserve the existing independent noise-adjusted coverage criterion.
    handles.storage.lock().unwrap().raw().execute_compat(
        "INSERT INTO messages(conversation_id, idx, role, content)
         VALUES(?1, 2, 'tool', '')",
        &[ParamValue::from(conversation_id)],
    )?;
    assert_eq!(canonical_rows(&handles)?.len(), 3);
    assert!(refresh()?);
    let published = load_lexical_rebuild_checkpoint(&fixture.index_path)?
        .context("noise-adjusted checkpoint")?;
    assert_eq!(published.indexed_docs, 2);
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root),
    )?;
    assert!(!refresh()?);
    assert_eq!(
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("debt checkpoint")?,
        published
    );
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_once_filtered_history_can_create_settled_checkpoint() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    fixture.source("filtered-checkpoint", "filteredcheckpointcontentgh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 1);
    let conversation_id = canonical_rows(&handles)?[0].0;
    handles.storage.lock().unwrap().raw().execute_compat(
        "INSERT INTO messages(conversation_id, idx, role, content)
         VALUES(?1, 1, 'tool', '')",
        &[ParamValue::from(conversation_id)],
    )?;
    assert_eq!(canonical_rows(&handles)?.len(), 2);
    assert!(load_lexical_rebuild_checkpoint(&fixture.index_path)?.is_none());
    let refresh = |allow_full_scan| -> Result<bool> {
        let storage = handles.storage.lock().unwrap();
        let index = handles.index.lock().unwrap();
        refresh_completed_watch_lexical_checkpoint(
            &storage,
            index.as_ref().context("live lexical writer")?,
            &fixture.options.db_path,
            &fixture.index_path,
            allow_full_scan,
        )
    };
    assert!(
        !refresh(false)?,
        "a live callback must not scan uncached canonical histories"
    );
    assert!(load_lexical_rebuild_checkpoint(&fixture.index_path)?.is_none());
    assert!(
        refresh(true)?,
        "an admitted one-shot audit accounts for noise"
    );
    let state = load_lexical_rebuild_state(&fixture.index_path)?.context("count checkpoint")?;
    assert_eq!(state.indexed_docs, 1);
    assert!(state.completed_source_epoch.is_none());
    handles.close()?;
    let manifest_before = fs::read(fixture.index_path.join("MANIFEST"))?;
    assert!(lexical_resume::certify_after_index(
        &fixture.options.db_path,
        &fixture.index_path,
        true,
        None,
        None,
    )?);
    let checkpoint =
        load_lexical_rebuild_checkpoint(&fixture.index_path)?.context("settled checkpoint")?;
    assert_eq!(
        completed_lexical_checkpoint_freshness(
            &fixture.index_path,
            &fixture.options.db_path,
            &checkpoint,
        )?,
        LexicalCheckpointFreshness::Current
    );
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST"))?,
        manifest_before
    );
    Ok(())
}

#[test]
#[serial]
fn gh538_bounded_watch_count_cache_defers_cold_and_expired_verification() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let source = fixture.source("bounded", "boundedbaselinegh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 1);
    let count = |allow_full_scan| -> Result<Option<usize>> {
        let storage = handles.storage.lock().unwrap();
        expected_live_lexical_doc_count_cached_with_scan_policy(
            &storage,
            &fixture.index_path,
            &fixture.options.db_path.to_string_lossy(),
            count_total_messages_exact(&storage)?,
            None,
            allow_full_scan,
        )
    };
    let cache_path = expected_lexical_docs_cache_path(&fixture.index_path)
        .context("expected document cache path")?;
    assert!(!cache_path.exists());
    assert_eq!(count(false)?, None);
    assert!(
        !cache_path.exists(),
        "bounded lookup must not create a full-scan observation"
    );
    assert_eq!(count(true)?, Some(1));
    assert_eq!(count(false)?, Some(1));

    let mut cached: ExpectedLexicalDocsCache = serde_json::from_slice(&fs::read(&cache_path)?)?;
    cached.delta_generations = EXPECTED_LEXICAL_DOCS_MAX_DELTA_GENERATIONS;
    // A wrong count shows whether the old messages were read again.
    cached.expected_docs = 101;
    fs::write(&cache_path, serde_json::to_vec(&cached)?)?;
    fixture.append(&source, "bounded", "boundedappendgh538")?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 1);
    assert_eq!(canonical_rows(&handles)?.len(), 2);
    assert_eq!(search_ids(&fixture, "boundedappendgh538")?.len(), 1);
    assert_eq!(count(false)?, Some(102), "only the new message is counted");
    let expired: ExpectedLexicalDocsCache = serde_json::from_slice(&fs::read(&cache_path)?)?;
    assert_eq!(
        expired.delta_generations,
        EXPECTED_LEXICAL_DOCS_MAX_DELTA_GENERATIONS + 1
    );
    assert_eq!(count(false)?, Some(102));
    // The next caller that may read the archive recounts all of it, although
    // nothing has changed since.
    assert_eq!(count(true)?, Some(2));
    let verified: ExpectedLexicalDocsCache = serde_json::from_slice(&fs::read(&cache_path)?)?;
    assert_eq!(verified.delta_generations, 0);
    assert_eq!(count(false)?, Some(2));
    handles.close()?;
    Ok(())
}

/// `cass health` reads the replay records and the note the last pass left. A
/// session that is still being written touches neither; a failed scan does, and
/// so does a change by someone else once the watcher is gone.
#[test]
#[serial]
fn a_session_still_being_written_leaves_the_watcher_caught_up() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Claude)?;
    fixture.source("closed", "caughtupclosedneedle")?;
    let live = fixture.source("live", "caughtupfirstneedle")?;
    let handles = Handles::open(&fixture)?;
    let (db_path, index_path) = (&fixture.options.db_path, &fixture.index_path);
    let pid = std::process::id();
    let owed = || -> Result<(bool, usize)> {
        let storage = handles.storage.lock().unwrap();
        let growing = load_watch_lexical_replay_debt(&storage)?
            .iter()
            .filter(|debt| debt.growing)
            .count();
        Ok((owes_a_watch_replay(&storage)?, growing))
    };
    // What the watch loop does after each pass.
    let settle = |may_scan| -> Result<bool> {
        let covered = refresh_watch_checkpoint(
            &handles.storage,
            &handles.index,
            db_path,
            index_path,
            may_scan,
        )?;
        record_watched_archive(db_path, index_path, covered);
        Ok(covered)
    };
    let caught_up = || watcher_is_caught_up(index_path, pid);
    let unchanged = || unchanged_since_unaudited_index_run(db_path, index_path);

    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 2);
    assert!(
        !caught_up() && !unchanged(),
        "nobody has vouched for it yet"
    );
    assert!(settle(true)?);
    assert!(caught_up() && unchanged());
    assert!(
        !watcher_is_caught_up(index_path, pid.wrapping_add(1)),
        "the note is this watcher's, not the next one's"
    );

    // Written just now, so the session is still active.
    let record = serde_json::json!({
        "timestamp": "2025-09-30T15:44:00.000Z", "type": "user",
        "sessionId": "live", "uuid": "live-second", "cwd": "/receipt-workspace",
        "message": {"role": "user", "content": "caughtupsecondneedle"}
    });
    writeln!(OpenOptions::new().append(true).open(&live)?, "{record}")?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 1);
    assert_eq!(search_ids(&fixture, "caughtupsecondneedle")?.len(), 1);
    assert_eq!(owed()?, (false, 1));
    assert!(caught_up(), "its note stands while a pass runs");
    assert!(!unchanged(), "a dead watcher's note does not");
    assert!(settle(false)?);
    assert!(caught_up() && unchanged());

    // A scan failed: the note is withdrawn, and a publication cannot renew it.
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_discovery(fixture.kind, &fixture.root),
    )?;
    assert_eq!(owed()?, (true, 1));
    assert!(!settle(false)?);
    assert!(!caught_up() && !unchanged());

    // The next scan reads everything. That settles the failure, although the
    // session is still being written.
    handles.scan(&fixture, false)?;
    assert_eq!(owed()?, (false, 1));
    assert!(settle(false)?);
    assert!(caught_up() && unchanged());

    // Someone else writes to the archive.
    handles
        .storage
        .lock()
        .unwrap()
        .raw()
        .execute_batch("INSERT INTO meta(key, value) VALUES('someone_else', '1');")?;
    assert!(!unchanged());

    // The session has ended.
    age_source(&live)?;
    handles.scan(&fixture, false)?;
    assert_eq!(owed()?, (false, 0));
    handles.close()
}

#[test]
#[serial]
fn gh538_failed_full_watch_census_preserves_durable_watermarks_until_publication() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    fixture.source("watermark-base", "watermarkbaselinegh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 1);
    let baseline_ids = search_ids(&fixture, "watermarkbaselinegh538")?;
    fixture.source("watermark-arriving", "watermarkarrivalgh538")?;
    // Seed older durable progress, then observe the actual trigger and
    // payload timestamps. Opening a directory just to set its mtime requires
    // platform-specific handle flags on Windows.
    let root_timestamp = i64::try_from(
        fs::metadata(&fixture.root.path)?
            .modified()?
            .duration_since(UNIX_EPOCH)?
            .as_millis(),
    )?;
    let payload_timestamp =
        chrono::DateTime::parse_from_rfc3339("2025-09-30T15:43:00.000Z")?.timestamp_millis();
    let next_watermark = root_timestamp.max(payload_timestamp);
    {
        let mut state = handles.state.lock().unwrap();
        state.insert(fixture.kind, next_watermark.saturating_sub(60_000));
        save_watch_state(&fixture.options.data_dir, &state)?;
    }
    let watermark_before = fs::read(state_path(&fixture.options.data_dir))?;
    assert_eq!(
        load_watch_state(&fixture.options.data_dir).get(&fixture.kind),
        Some(&next_watermark.saturating_sub(60_000))
    );
    let census = || {
        reindex_full_watch_roots(
            &fixture.options,
            &fixture.roots(),
            &handles.state,
            &handles.storage,
            &handles.index,
            &fixture.index_path,
            &ActiveSessionSourceFilter::with_recent_write_window_for_test(None),
        )
    };
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(census().is_err());
    }
    assert_eq!(
        fs::read(state_path(&fixture.options.data_dir))?,
        watermark_before
    );
    assert_eq!(
        search_ids(&fixture, "watermarkbaselinegh538")?,
        baseline_ids
    );
    assert!(search_ids(&fixture, "watermarkarrivalgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert!(census()?.published_conversations > 0);
    assert_eq!(search_ids(&fixture, "watermarkarrivalgh538")?.len(), 1);
    assert_eq!(
        search_ids(&fixture, "watermarkbaselinegh538")?,
        baseline_ids
    );
    assert_eq!(canonical_rows(&handles)?.len(), 2);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_eq!(
        load_watch_state(&fixture.options.data_dir).get(&fixture.kind),
        Some(&next_watermark)
    );
    handles.close()?;
    Ok(())
}

/// Count the durable publication receipts. Before a stable prefix can change
/// canonical rows, watch persists an invalidated receipt holding its overlap
/// proof (docs/planning/CODEX_STABLE_PREFIX_INGEST_2026-11-23.md, "Publication
/// ordering and crash recovery"). Only the lexical commit replaces it, so an
/// unfinished publication leaves that row in the same ledger. It certifies
/// nothing; every other row must be a published receipt.
fn assert_publication_receipts(handles: &Handles, expected: usize) -> Result<()> {
    let entries = handles
        .storage
        .lock()
        .unwrap()
        .source_ingest_ledger_entries()?;
    let mut published = 0;
    for observation in entries.values() {
        let observation: serde_json::Value = serde_json::from_str(observation)?;
        if observation["watch_published"] == true {
            assert_ne!(
                observation["publication_invalidated"], true,
                "{observation}"
            );
            published += 1;
            continue;
        }
        assert_eq!(observation["watch_published"], false, "{observation}");
        assert_eq!(
            observation["publication_invalidated"], true,
            "{observation}"
        );
        assert!(
            crate::connectors::codex::observation_receipt(&observation)?.is_some(),
            "an unpublished row must hold a prefix overlap proof: {observation}"
        );
    }
    assert_eq!(published, expected, "durable source receipt count");
    Ok(())
}

fn published_state(fixture: &Fixture, handles: &Handles) -> Result<(Option<i64>, Vec<u8>)> {
    Ok((
        handles.storage.lock().unwrap().get_last_indexed_at()?,
        fs::read(fixture.index_path.join("MANIFEST"))?,
    ))
}

fn active_retry_and_restart(kind: ConnectorKind) -> Result<()> {
    const OLD_SOURCES: usize = 128;

    let fixture = Fixture::new(kind)?;
    for index in 0..OLD_SOURCES {
        fixture.source(
            &format!("history-{index:04}"),
            &format!("receiptbaseline oldsource{index:04}"),
        )?;
    }
    let held = fixture.source("held", "receiptdeferredneedle")?;
    let lease = OpenOptions::new().read(true).write(true).open(&held)?;
    lease.try_lock()?;
    assert!(source_file_has_active_advisory_lock(&held));
    let handles = Handles::open(&fixture)?;

    // A broad initial callback publishes the closed sources in bounded batches
    // while the locked sibling remains queued. It must not misclassify that
    // unadmitted sibling as failed publication of the entire closed history.
    let (initial, deferred) = handles.scan(&fixture, true)?;
    assert_eq!(initial.indexed, OLD_SOURCES);
    assert_eq!(initial.published_conversations, OLD_SOURCES);
    assert_eq!(deferred, BTreeSet::from([held.clone()]));
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_publication_receipts(&handles, OLD_SOURCES)?;
    let old_rows = canonical_rows(&handles)?;
    assert_eq!(old_rows.len(), OLD_SOURCES);
    let old_ids = search_ids(&fixture, "receiptbaseline")?;
    assert_eq!(old_ids.len(), OLD_SOURCES);
    assert!(search_ids(&fixture, "receiptdeferredneedle")?.is_empty());
    let published = published_state(&fixture, &handles)?;

    for _ in 0..3 {
        let (outcome, deferred) = handles.scan(&fixture, false)?;
        assert_eq!(
            outcome.indexed, 0,
            "unchanged closed history must not replay"
        );
        assert_eq!(outcome.published_conversations, 0);
        assert_eq!(deferred, BTreeSet::from([held.clone()]));
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert_eq!(canonical_rows(&handles)?, old_rows);
    }

    // A closed source arriving while another remains active must publish
    // promptly, without replaying old history or claiming the complete source
    // set is caught up. Its preserved old mtime also bypasses event timestamps.
    fixture.source("arrived", "receiptarrivalneedle")?;
    let (arrival, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(arrival.indexed, 1);
    assert_eq!(arrival.published_conversations, 1);
    assert_eq!(deferred, BTreeSet::from([held.clone()]));
    assert_eq!(
        handles.storage.lock().unwrap().get_last_indexed_at()?,
        published.0
    );
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_eq!(search_ids(&fixture, "receiptarrivalneedle")?.len(), 1);
    assert_eq!(search_ids(&fixture, "receiptbaseline")?, old_ids);
    assert_publication_receipts(&handles, OLD_SOURCES + 1)?;
    let admitted_rows = canonical_rows(&handles)?;
    assert_eq!(admitted_rows.len(), OLD_SOURCES + 1);
    assert_eq!(&admitted_rows[..OLD_SOURCES], old_rows.as_slice());
    let published = published_state(&fixture, &handles)?;

    // Simulate debt retained by an older process. The active sibling can keep
    // that debt alive, but already-published source receipts must still bound
    // the retry instead of rebuilding all history on every cooldown tick.
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_root(kind, &fixture.root),
    )?;
    let (outcome, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(outcome.indexed, 0);
    assert_eq!(outcome.published_conversations, 0);
    assert_eq!(deferred, BTreeSet::from([held.clone()]));
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(canonical_rows(&handles)?, admitted_rows);

    lease.unlock()?;
    drop(lease);
    let (outcome, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(outcome.indexed, 1, "only the formerly locked source is new");
    assert!(deferred.is_empty());
    assert_eq!(search_ids(&fixture, "receiptdeferredneedle")?.len(), 1);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_publication_receipts(&handles, OLD_SOURCES + 2)?;

    let changed = fixture.path("history-0000");
    fixture.append(&changed, "history-0000", "receiptappendneedle")?;
    let (outcome, _) = handles.scan(&fixture, false)?;
    assert_eq!(outcome.indexed, 1, "one append must not rescan all history");
    assert_eq!(search_ids(&fixture, "receiptappendneedle")?.len(), 1);
    assert_eq!(search_ids(&fixture, "receiptbaseline")?, old_ids);
    let before_restart = canonical_rows(&handles)?;
    assert_eq!(before_restart.len(), OLD_SOURCES + 3);
    assert_eq!(&before_restart[..OLD_SOURCES], old_rows.as_slice());
    handles.close()?;

    fixture.append(&changed, "history-0000", "receiptrestartappend")?;
    // Both payload and filesystem time predate the saved provider watermark.
    // Only current source observations can find this import after restart.
    fixture.source("backdated", "receiptbackdatedneedle")?;
    let handles = Handles::open(&fixture)?;
    let (outcome, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(
        outcome.indexed, 2,
        "restart must select only changed/new sources"
    );
    assert!(deferred.is_empty());
    for needle in [
        "receiptarrivalneedle",
        "receiptdeferredneedle",
        "receiptappendneedle",
        "receiptrestartappend",
        "receiptbackdatedneedle",
    ] {
        assert_eq!(search_ids(&fixture, needle)?.len(), 1, "{needle}");
    }
    assert_eq!(search_ids(&fixture, "receiptbaseline")?, old_ids);
    let recovered = canonical_rows(&handles)?;
    assert_eq!(recovered.len(), OLD_SOURCES + 5);
    assert_eq!(
        &recovered[..before_restart.len()],
        before_restart.as_slice()
    );
    assert_publication_receipts(&handles, OLD_SOURCES + 3)?;
    let published = published_state(&fixture, &handles)?;
    assert_eq!(handles.scan(&fixture, false)?.0.indexed, 0);
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(canonical_rows(&handles)?, recovered);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_source_receipts_bound_codex_active_retries_and_restart() -> Result<()> {
    active_retry_and_restart(ConnectorKind::Codex)
}

#[test]
#[serial]
fn gh538_watch_source_receipts_bound_claude_active_retries_and_restart() -> Result<()> {
    active_retry_and_restart(ConnectorKind::Claude)
}

#[cfg(unix)]
#[test]
#[serial]
fn gh538_watch_discovery_failure_retries_without_inventing_publication_debt() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let source = fixture.source("complete", "discoverypreservedneedle")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.indexed, 1);
    assert_publication_receipts(&handles, 1)?;
    let canonical = canonical_rows(&handles)?;
    let ids = search_ids(&fixture, "discoverypreservedneedle")?;
    assert_eq!(canonical.len(), 1);
    assert_eq!(ids.len(), 1);
    let published = published_state(&fixture, &handles)?;
    let source_bytes = fs::read(&source)?;
    let source_mtime = fs::metadata(&source)?.modified()?;

    // Codex probes root/sessions before walking a selected directory. A real
    // self-referential symlink makes discovery fail with ELOOP even when the
    // test runs as root; permission-bit fixtures cannot guarantee that error.
    // No source is admitted and no canonical transaction needs publication.
    let blocked_discovery = fixture.root.path.join("sessions");
    symlink("sessions", &blocked_discovery)?;
    assert!(fs::metadata(&blocked_discovery).is_err());
    let mut pending = BTreeSet::from([fixture.root.path.clone()]);
    let callback = |paths: Vec<PathBuf>, roots: &[(ConnectorKind, ScanRoot)], force_full: bool| {
        assert_eq!(paths, vec![fixture.root.path.clone()]);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, fixture.kind);
        assert_eq!(roots[0].1.path, fixture.root.path);
        assert!(!force_full);
        let result = handles.scan(&fixture, false);
        if let Err(error) = &result {
            assert!(error.downcast_ref::<ConnectorScanFailure>().is_some());
            assert!(
                format!("{error:#}").contains("Codex source discovery incomplete"),
                "the fixture must exercise discovery, not an unrelated failure: {error:#}"
            );
        }
        let (outcome, deferred) = result?;
        assert_eq!(outcome.indexed, 0, "published sources should be reused");
        assert_eq!(outcome.published_conversations, 0);
        assert!(deferred.is_empty());
        Ok(outcome.retry_sources)
    };
    assert!(!dispatch_watch_callback(
        &mut pending,
        &fixture.roots(),
        false,
        &callback,
    ));
    assert_eq!(pending, BTreeSet::from([fixture.root.path.clone()]));
    let debt = load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?;
    assert_eq!(
        debt.len(),
        1,
        "failed discovery must remain durably pending"
    );
    assert!(
        debt.iter().all(|debt| debt.discovery_only),
        "discovery failure must not invent publication debt for committed canonical rows"
    );
    assert_publication_receipts(&handles, 1)?;
    assert_eq!(canonical_rows(&handles)?, canonical);
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(search_ids(&fixture, "discoverypreservedneedle")?, ids);

    // Retain the failed filesystem object outside discovery, then retry the
    // same pending selection without another notification or source write.
    // Every source now reuses its receipt, so discovery-only debt must clear
    // without a publication batch or another lexical generation.
    fs::rename(
        &blocked_discovery,
        fixture._temp.path().join("parked-discovery-loop"),
    )?;
    assert!(dispatch_watch_callback(
        &mut pending,
        &fixture.roots(),
        false,
        &callback,
    ));
    assert!(pending.is_empty());
    assert!(
        watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &fixture.roots())?
            .is_empty()
    );
    assert_publication_receipts(&handles, 1)?;
    assert_eq!(canonical_rows(&handles)?, canonical);
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(search_ids(&fixture, "discoverypreservedneedle")?, ids);
    assert_eq!(fs::read(&source)?, source_bytes);
    assert_eq!(fs::metadata(&source)?.modified()?, source_mtime);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_recovery_defers_locked_published_sibling_without_stranding_debt() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        let fixture = Fixture::new(kind)?;
        let unchanged = fixture.source("unchanged", "lockedpublishedneedle")?;
        let changed = fixture.source("changed", "changedpublishedneedle")?;
        let handles = Handles::open(&fixture)?;
        assert_eq!(handles.scan(&fixture, true)?.0.indexed, 2);
        assert_publication_receipts(&handles, 2)?;
        let old_rows = canonical_rows(&handles)?;
        let unchanged_ids = search_ids(&fixture, "lockedpublishedneedle")?;
        let changed_ids = search_ids(&fixture, "changedpublishedneedle")?;
        assert_eq!(old_rows.len(), 2);
        assert_eq!(unchanged_ids.len(), 1);
        assert_eq!(changed_ids.len(), 1);
        let published = published_state(&fixture, &handles)?;

        // The active sibling was already published and has not changed. Its
        // current lock withholds source verification, but must not turn a
        // healthy sibling's recovery into a terminal source-proof failure.
        let lease = OpenOptions::new().read(true).write(true).open(&unchanged)?;
        lease.try_lock()?;
        assert!(source_file_has_active_advisory_lock(&unchanged));
        fixture.append(&changed, "changed", "changedrecoveredneedle")?;
        {
            let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
            let error = handles
                .scan(&fixture, false)
                .err()
                .expect("the injected publication commit must fail");
            assert!(error.to_string().contains("injected watch lexical"));
        }
        let committed = canonical_rows(&handles)?;
        assert_eq!(committed.len(), 3);
        assert_eq!(&committed[..old_rows.len()], old_rows.as_slice());
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert!(search_ids(&fixture, "changedrecoveredneedle")?.is_empty());
        assert_publication_receipts(&handles, 1)?;
        assert!(
            load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?
                .iter()
                .any(|debt| !debt.discovery_only),
            "the failed canonical append needs real publication recovery"
        );

        let (recovered, deferred) = handles.scan(&fixture, false)?;
        assert_eq!(recovered.indexed, 1, "only the changed source must replay");
        assert_eq!(recovered.published_conversations, 1);
        assert_eq!(deferred, BTreeSet::from([unchanged.clone()]));
        assert!(source_file_has_active_advisory_lock(&unchanged));
        assert_publication_receipts(&handles, 2)?;
        assert!(
            !load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty(),
            "the locked source still withholds complete root coverage"
        );
        assert_eq!(canonical_rows(&handles)?, committed);
        assert_eq!(search_ids(&fixture, "changedrecoveredneedle")?.len(), 1);
        assert_eq!(
            search_ids(&fixture, "lockedpublishedneedle")?,
            unchanged_ids
        );
        assert_eq!(search_ids(&fixture, "changedpublishedneedle")?, changed_ids);

        lease.unlock()?;
        drop(lease);
        let published = published_state(&fixture, &handles)?;
        let (settled, deferred) = handles.scan(&fixture, false)?;
        assert_eq!(settled.indexed, 0, "all source receipts are complete");
        assert_eq!(settled.published_conversations, 0);
        assert!(deferred.is_empty());
        assert!(settled.retry_sources.is_empty());
        assert!(
            load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty(),
            "a successfully repaired source must not leave all-reused root debt stranded"
        );
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert_eq!(canonical_rows(&handles)?, committed);
        assert_eq!(search_ids(&fixture, "changedrecoveredneedle")?.len(), 1);
        assert_eq!(
            search_ids(&fixture, "lockedpublishedneedle")?,
            unchanged_ids
        );
        assert_eq!(search_ids(&fixture, "changedpublishedneedle")?, changed_ids);
        handles.close()?;
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_verified_receipts_clear_replay_debt_without_republication() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        let fixture = Fixture::new(kind)?;
        fixture.source("first", "allreusedfirstgh538")?;
        fixture.source("second", "allreusedsecondgh538")?;
        let handles = Handles::open(&fixture)?;
        assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 2);
        let rows = canonical_rows(&handles)?;
        let published = published_state(&fixture, &handles)?;
        let receipts = handles
            .storage
            .lock()
            .unwrap()
            .source_ingest_ledger_entries()?;
        assert_publication_receipts(&handles, 2)?;
        persist_watch_lexical_replay_debt(
            &handles.storage.lock().unwrap(),
            &WatchLexicalReplayDebt::for_root(kind, &fixture.root),
        )?;

        let (outcome, deferred) = handles.scan(&fixture, false)?;
        assert_eq!(
            outcome.indexed, 0,
            "verified sources must not be parsed again"
        );
        assert_eq!(outcome.published_conversations, 0);
        assert!(deferred.is_empty());
        assert!(outcome.retry_sources.is_empty());
        assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
        assert_eq!(canonical_rows(&handles)?, rows);
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert_eq!(
            handles
                .storage
                .lock()
                .unwrap()
                .source_ingest_ledger_entries()?,
            receipts,
            "the coverage census must not mint replacement source receipts"
        );
        assert_eq!(search_ids(&fixture, "allreusedfirstgh538")?.len(), 1);
        assert_eq!(search_ids(&fixture, "allreusedsecondgh538")?.len(), 1);
        handles.close()?;
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_empty_census_cannot_certify_publication() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let handles = Handles::open(&fixture)?;
    handles.index.lock().unwrap().as_mut().unwrap().commit()?;
    let published = published_state(&fixture, &handles)?;
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root),
    )?;

    let (outcome, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(outcome.indexed, 0);
    assert_eq!(outcome.published_conversations, 0);
    assert!(deferred.is_empty());
    assert!(canonical_rows(&handles)?.is_empty());
    assert!(
        handles
            .storage
            .lock()
            .unwrap()
            .source_ingest_ledger_entries()?
            .is_empty()
    );
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_eq!(published_state(&fixture, &handles)?, published);
    handles.close()?;
    Ok(())
}

struct FaultGuard(Option<WatchLexicalTestFault>);

impl FaultGuard {
    fn set(fault: WatchLexicalTestFault) -> Self {
        Self(WATCH_LEXICAL_TEST_FAULT.with(|slot| slot.replace(Some(fault))))
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        WATCH_LEXICAL_TEST_FAULT.with(|slot| slot.set(self.0));
    }
}

#[test]
#[serial]
fn gh538_watch_source_receipts_require_publication_before_reuse() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        for fault in [
            WatchLexicalTestFault::PublicationAfter(0),
            WatchLexicalTestFault::Commit,
            WatchLexicalTestFault::DebtClear,
        ] {
            let fixture = Fixture::new(kind)?;
            let changed = fixture.source("changed", "publishedbaselineneedle")?;
            fixture.source("untouched", "publishedsiblingneedle")?;
            let handles = Handles::open(&fixture)?;
            assert_eq!(handles.scan(&fixture, true)?.0.indexed, 2);
            assert_publication_receipts(&handles, 2)?;
            let old_ids = search_ids(&fixture, "publishedbaselineneedle")?;
            let sibling_ids = search_ids(&fixture, "publishedsiblingneedle")?;
            let published = published_state(&fixture, &handles)?;

            fixture.append(&changed, "changed", "publicationdeferredneedle")?;
            {
                let _fault = FaultGuard::set(fault);
                let result = handles.scan(&fixture, false);
                if fault != WatchLexicalTestFault::PublicationAfter(0) {
                    assert!(result.is_err(), "the injected persistence step must fail");
                } else {
                    let (outcome, _) = result?;
                    assert_eq!(outcome.indexed, 1);
                    assert_eq!(
                        outcome.retry_sources,
                        BTreeSet::from([fixture.root.path.clone()])
                    );
                }
            }
            let committed = canonical_rows(&handles)?;
            assert_eq!(
                committed.len(),
                3,
                "canonical append survives failed publication"
            );
            let failed_state = published_state(&fixture, &handles)?;
            assert_eq!(
                failed_state.0, published.0,
                "unfinished publication stays behind"
            );
            if fault == WatchLexicalTestFault::DebtClear {
                // Quill committed before final receipt/debt metadata failed.
                // The source must remain eligible for recovery, even though
                // its new content is already searchable in this generation.
                assert_ne!(failed_state.1, published.1);
                assert_eq!(search_ids(&fixture, "publicationdeferredneedle")?.len(), 1);
            } else {
                assert_eq!(failed_state.1, published.1);
                assert!(search_ids(&fixture, "publicationdeferredneedle")?.is_empty());
            }
            assert_eq!(search_ids(&fixture, "publishedbaselineneedle")?, old_ids);
            assert_eq!(search_ids(&fixture, "publishedsiblingneedle")?, sibling_ids);
            assert_publication_receipts(&handles, 1)?;
            assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
            handles.close()?;

            // Recover from durable debt with no source write or new event.
            // A still-valid sibling receipt must be reused even though the
            // changed source requires canonical replay after process restart.
            let handles = Handles::open(&fixture)?;
            assert_eq!(
                watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &fixture.roots())?,
                BTreeSet::from([fixture.root.path.clone()]),
            );
            let (outcome, deferred) = handles.scan(&fixture, false)?;
            assert_eq!(
                outcome.indexed, 1,
                "only the unpublished source must replay"
            );
            assert!(deferred.is_empty());
            assert!(outcome.retry_sources.is_empty());
            assert_eq!(canonical_rows(&handles)?, committed);
            assert_eq!(search_ids(&fixture, "publicationdeferredneedle")?.len(), 1);
            assert_eq!(search_ids(&fixture, "publishedbaselineneedle")?, old_ids);
            assert_eq!(search_ids(&fixture, "publishedsiblingneedle")?, sibling_ids);
            assert_publication_receipts(&handles, 2)?;
            assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

            // Explicit forced rebuilds retain their meaning even when all
            // source observations already have publication receipts.
            assert_eq!(handles.scan(&fixture, true)?.0.indexed, 2);
            assert_eq!(canonical_rows(&handles)?, committed);
            handles.close()?;
        }
    }
    Ok(())
}

fn recover_publication_after_source_disappears(
    kind: ConnectorKind,
    restart: bool,
    change_sibling: bool,
) -> Result<()> {
    let fixture = Fixture::new(kind)?;
    let missing = fixture.source("missing", "missingbaselinegh538")?;
    let sibling = fixture.source("sibling", "missingsiblinggh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.indexed, 2);
    let old_rows = canonical_rows(&handles)?;
    let old_ids = search_ids(&fixture, "missingbaselinegh538")?;
    let sibling_ids = search_ids(&fixture, "missingsiblinggh538")?;
    assert_eq!(old_ids.len(), 1);
    assert_eq!(sibling_ids.len(), 1);

    fixture.append(&missing, "missing", "missingpublicationgh538")?;
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        let error = handles.scan(&fixture, false).err().expect("commit fault");
        assert!(error.to_string().contains("injected watch lexical"));
    }
    let committed = canonical_rows(&handles)?;
    assert_eq!(committed.len(), 3);
    assert_eq!(&committed[..old_rows.len()], old_rows.as_slice());
    assert!(search_ids(&fixture, "missingpublicationgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

    // A producer can rotate or remove its transcript after canonical commit.
    // Preserve the fixture outside discovery: recovery must use the canonical
    // rows, without a new source event or a standalone index command.
    fs::rename(
        &missing,
        fixture._temp.path().join("retained-missing-source"),
    )?;
    if change_sibling {
        fixture.append(&sibling, "sibling", "missingsiblingappendgh538")?;
    }
    let handles = if restart {
        handles.close()?;
        Handles::open(&fixture)?
    } else {
        handles
    };
    let (recovered, deferred) = handles.scan(&fixture, false)?;
    assert!(deferred.is_empty());
    assert_eq!(
        search_ids(&fixture, "missingpublicationgh538")?.len(),
        1,
        "durable canonical content must publish after its raw source disappears"
    );
    assert_eq!(search_ids(&fixture, "missingbaselinegh538")?, old_ids);
    assert_eq!(search_ids(&fixture, "missingsiblinggh538")?, sibling_ids);
    assert_eq!(
        recovered.published_conversations,
        1 + usize::from(change_sibling)
    );
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_publication_receipts(&handles, 1)?;
    let recovered_rows = canonical_rows(&handles)?;
    assert_eq!(recovered_rows.len(), 3 + usize::from(change_sibling));
    assert_eq!(&recovered_rows[..committed.len()], committed.as_slice());
    if change_sibling {
        assert_eq!(search_ids(&fixture, "missingsiblingappendgh538")?.len(), 1);
    }

    let published = published_state(&fixture, &handles)?;
    let (noop, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(noop.published_conversations, 0);
    assert!(deferred.is_empty());
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(canonical_rows(&handles)?, recovered_rows);
    assert_eq!(search_ids(&fixture, "missingpublicationgh538")?.len(), 1);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_publishes_canonical_debt_after_source_disappears() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        for restart in [false, true] {
            for change_sibling in [false, true] {
                recover_publication_after_source_disappears(kind, restart, change_sibling)?;
            }
        }
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_source_recovery_preserves_debt_until_commit() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let missing = fixture.source("missing", "missingretrybaselinegh538")?;
    let sibling = fixture.source("sibling", "missingretrycontrolgh538")?;
    let handles = Handles::open(&fixture)?;
    handles.scan(&fixture, true)?;
    fixture.append(&missing, "missing", "missingretrypublicationgh538")?;
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(handles.scan(&fixture, false).is_err());
    }
    fs::rename(
        &missing,
        fixture._temp.path().join("retained-missing-source"),
    )?;
    let committed = canonical_rows(&handles)?;
    let published = published_state(&fixture, &handles)?;
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        let error = handles
            .scan(&fixture, false)
            .err()
            .expect("canonical recovery must attempt lexical commit");
        assert!(error.to_string().contains("injected watch lexical"));
    }
    assert_eq!(canonical_rows(&handles)?, committed);
    let failed_state = published_state(&fixture, &handles)?;
    assert_eq!(
        failed_state.0, published.0,
        "failed final commit is not completion"
    );
    // Quill stages an upsert's replacement manifest and publishes it from the
    // caller's commit, so a refused commit leaves readers on the old generation
    // and the debt records what still has to be published.
    assert_eq!(failed_state.1, published.1);
    assert!(search_ids(&fixture, "missingretrypublicationgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

    // An active changed sibling keeps the census incomplete. Do not clear the
    // old root obligation, or repeatedly rebuild absent history on every retry.
    fixture.append(&sibling, "sibling", "missingretryactivegh538")?;
    let lease = OpenOptions::new().read(true).write(true).open(&sibling)?;
    lease.try_lock()?;
    let (held, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(held.published_conversations, 0);
    assert_eq!(deferred, BTreeSet::from([sibling]));
    assert_eq!(canonical_rows(&handles)?, committed);
    assert_eq!(published_state(&fixture, &handles)?, failed_state);
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    lease.unlock()?;
    drop(lease);

    let (recovered, deferred) = handles.scan(&fixture, false)?;
    assert_eq!(recovered.published_conversations, 2);
    assert!(deferred.is_empty());
    for needle in [
        "missingretrybaselinegh538",
        "missingretrypublicationgh538",
        "missingretrycontrolgh538",
        "missingretryactivegh538",
    ] {
        assert_eq!(search_ids(&fixture, needle)?.len(), 1, "{needle}");
    }
    assert_eq!(canonical_rows(&handles)?.len(), 4);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_empty_absent_canonical_source_cannot_certify_publication() -> Result<()> {
    for change_sibling in [false, true] {
        let fixture = Fixture::new(ConnectorKind::Codex)?;
        let missing = fixture.source("missing", "missingemptybaselinegh538")?;
        let sibling = fixture.source("sibling", "missingemptycontrolgh538")?;
        let handles = Handles::open(&fixture)?;
        handles.scan(&fixture, true)?;
        let published = published_state(&fixture, &handles)?;
        let watch_state = load_watch_state(&fixture.options.data_dir);
        let old_ids = search_ids(&fixture, "missingemptybaselinegh538")?;
        let conversation_id = canonical_rows(&handles)?
            .into_iter()
            .find(|(_, _, _, content)| content == "missingemptybaselinegh538")
            .expect("initial canonical message")
            .0;

        // Simulate an interrupted canonical cleanup that left stale lexical
        // documents. The existing replay API only upserts nonempty message
        // batches; an empty canonical source cannot certify their deletion.
        {
            let storage = handles.storage.lock().unwrap();
            persist::with_ephemeral_writer(
                &storage,
                false,
                "prepare empty replay source",
                |writer| {
                    writer.raw().execute_compat(
                        "DELETE FROM messages WHERE conversation_id = ?1",
                        &[ParamValue::from(conversation_id)],
                    )?;
                    Ok(())
                },
            )?;
            persist_watch_lexical_replay_debt(
                &storage,
                &WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root),
            )?;
        }
        fs::rename(&missing, fixture._temp.path().join("retained-empty-source"))?;
        if change_sibling {
            fixture.append(&sibling, "sibling", "missingemptyappendgh538")?;
        }
        let (outcome, deferred) = handles.scan(&fixture, false)?;
        assert!(deferred.is_empty());
        assert_eq!(outcome.published_conversations, usize::from(change_sibling));
        assert!(
            outcome.retry_sources.is_empty(),
            "an empty canonical identity cannot drive an endless source retry"
        );
        assert_eq!(search_ids(&fixture, "missingemptybaselinegh538")?, old_ids);
        assert_eq!(published_state(&fixture, &handles)?.0, published.0);
        assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
        assert_eq!(*handles.state.lock().unwrap(), watch_state);
        assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
        if change_sibling {
            assert_eq!(search_ids(&fixture, "missingemptyappendgh538")?.len(), 1);
        } else {
            assert_eq!(published_state(&fixture, &handles)?, published);
        }
        handles.close()?;
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_retries_disappeared_notification_leaf_without_another_event() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let missing = fixture.source("missing", "missingleafbaselinegh538")?;
    fixture.source("sibling", "missingleafcontrolgh538")?;
    let handles = Handles::open(&fixture)?;
    handles.scan(&fixture, true)?;
    let old_ids = search_ids(&fixture, "missingleafbaselinegh538")?;
    let sibling_ids = search_ids(&fixture, "missingleafcontrolgh538")?;
    fixture.append(&missing, "missing", "missingleafpublicationgh538")?;
    let mut pending = BTreeSet::from([missing.clone()]);
    let callback = |paths: Vec<PathBuf>, roots: &[(ConnectorKind, ScanRoot)], force_full: bool| {
        assert_eq!(
            paths,
            vec![missing.clone()],
            "retry the original notification"
        );
        assert!(!force_full);
        let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
        let outcome = reindex_paths_with_semantic_delta(
            &fixture.options,
            paths,
            roots,
            &handles.state,
            &handles.storage,
            &handles.index,
            &fixture.index_path,
            force_full,
            None,
            &filter,
        )?;
        assert!(filter.take_deferred_sources().is_empty());
        Ok(outcome.retry_sources)
    };
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(!dispatch_watch_callback(
            &mut pending,
            &fixture.roots(),
            false,
            &callback
        ));
    }
    assert_eq!(pending, BTreeSet::from([missing.clone()]));
    let committed = canonical_rows(&handles)?;
    assert_eq!(committed.len(), 3);
    assert!(search_ids(&fixture, "missingleafpublicationgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

    fs::rename(
        &missing,
        fixture._temp.path().join("retained-notification-source"),
    )?;
    assert!(dispatch_watch_callback(
        &mut pending,
        &fixture.roots(),
        false,
        &callback
    ));
    assert!(pending.is_empty());
    assert_eq!(
        search_ids(&fixture, "missingleafpublicationgh538")?.len(),
        1
    );
    assert_eq!(search_ids(&fixture, "missingleafbaselinegh538")?, old_ids);
    assert_eq!(
        search_ids(&fixture, "missingleafcontrolgh538")?,
        sibling_ids
    );
    assert_eq!(canonical_rows(&handles)?, committed);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_publication_receipts(&handles, 1)?;
    handles.close()?;
    Ok(())
}

#[test]
fn gh538_watch_callback_error_preserves_cause_and_exact_retries() {
    let notification = PathBuf::from("sessions/transient.marker");
    let unmatched = PathBuf::from("unconfigured/retained.marker");
    let deferred = BTreeSet::from([
        PathBuf::from("sessions/active.jsonl"),
        PathBuf::from("sessions/lexical.jsonl"),
        PathBuf::from("sessions/semantic.jsonl"),
    ]);
    let roots = [
        (
            ConnectorKind::Codex,
            ScanRoot::local(PathBuf::from("sessions")),
        ),
        (
            ConnectorKind::Codex,
            ScanRoot::local(PathBuf::from("unrelated")),
        ),
    ];
    for force_full in [false, true] {
        let original = BTreeSet::from([notification.clone(), unmatched.clone()]);
        let mut pending = original.clone();
        assert!(!dispatch_watch_callback(
            &mut pending,
            &roots,
            force_full,
            &|paths, _, rebuilding| {
                assert_eq!(rebuilding, force_full);
                assert_eq!(
                    paths,
                    if force_full {
                        Vec::new()
                    } else {
                        original.iter().cloned().collect()
                    }
                );
                let error = finish_watch_callback(Err(IndexInterrupted.into()), deferred.clone())
                    .unwrap_err()
                    .context("later callback failure");
                assert!(error.downcast_ref::<IndexInterrupted>().is_some());
                assert!(
                    format!("{error:#}").contains("indexing interrupted after committed batch"),
                    "the retained retry context must preserve the original diagnostic"
                );
                Err(error)
            },
        ));
        let mut expected = original;
        expected.extend(deferred.iter().cloned());
        if force_full {
            expected.extend(roots.iter().map(|(_, root)| root.path.clone()));
        }
        assert_eq!(pending, expected);
    }
    let error = finish_watch_callback(Err(IndexInterrupted.into()), BTreeSet::new()).unwrap_err();
    assert!(error.downcast_ref::<IndexInterrupted>().is_some());
    assert!(error.downcast_ref::<WatchCallbackRetrySources>().is_none());
}

#[test]
fn gh538_watch_callback_error_retries_keep_backlog_bounds_and_full_scan_debt() {
    let roots = [(
        ConnectorKind::Codex,
        ScanRoot::local(PathBuf::from("sessions")),
    )];
    let mut pending = WatchEventBacklog::default();
    assert!(pending.extend(
        (0..WATCH_PENDING_MAX_PATHS).map(|index| PathBuf::from(format!("sessions/source-{index}")))
    ));
    let newly_deferred = PathBuf::from("sessions/discovered-active.jsonl");
    let mut pending_rescan = false;
    dispatch_pending_watch_callback(
        &mut pending,
        &mut pending_rescan,
        &roots,
        &|_, _, force_full| {
            assert!(!force_full);
            finish_watch_callback(
                Err(anyhow::anyhow!("failure after discovering another source")),
                BTreeSet::from([newly_deferred.clone()]),
            )
        },
    );
    assert!(
        pending_rescan,
        "overflowed discovered work requires a full census"
    );
    assert!(pending.paths.is_empty());
    assert_eq!(pending.path_bytes, 0);
    dispatch_pending_watch_callback(
        &mut pending,
        &mut pending_rescan,
        &roots,
        &|paths, _, force_full| {
            assert!(force_full);
            assert!(paths.is_empty());
            finish_watch_callback(
                Err(anyhow::anyhow!("full census failed after source discovery")),
                BTreeSet::from([newly_deferred.clone()]),
            )
        },
    );
    assert!(
        pending_rescan,
        "a failed full census must remain watermark-free"
    );
    assert!(
        pending.paths.is_empty(),
        "the retained full census subsumes its individual source retries"
    );
    assert_eq!(pending.path_bytes, 0);
    dispatch_pending_watch_callback(
        &mut pending,
        &mut pending_rescan,
        &roots,
        &|paths, _, force_full| {
            assert!(force_full);
            assert!(paths.is_empty());
            Ok(BTreeSet::new())
        },
    );
    assert!(!pending_rescan);
    assert!(pending.paths.is_empty());
}

#[test]
#[serial]
fn gh538_watch_keeps_discovered_active_source_after_recycle_failure() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        let mut fixture = Fixture::new(kind)?;
        let archive = fixture._temp.path().join("archive");
        let parked_archive = fixture._temp.path().join("parked-archive");
        fixture.options.db_path = archive.join("agent_search.db");
        let progress = Arc::new(IndexingProgress::default());
        fixture.options.progress = Some(Arc::clone(&progress));
        let source = fixture.source("held", "recycledeferredgh538")?;
        let source_before = fs::read(&source)?;
        let modified_before = fs::metadata(&source)?.modified()?;
        let lease = OpenOptions::new().read(true).write(true).open(&source)?;
        lease.try_lock()?;
        assert!(source_file_has_active_advisory_lock(&source));

        let unrelated_root = fixture._temp.path().join("unrelated-sessions");
        fs::create_dir_all(&unrelated_root)?;
        let unrelated_source = fixture.source("unrelated", "recycleunrelatedgh538")?;
        fs::rename(
            &unrelated_source,
            unrelated_root.join(unrelated_source.file_name().unwrap()),
        )?;
        let roots = [
            (kind, fixture.root.clone()),
            (kind, ScanRoot::local(unrelated_root)),
        ];
        let notification = fixture.root.path.join("transient.marker");
        fs::write(&notification, b"transient directory change")?;
        let handles = Handles::open(&fixture)?;
        assert!(canonical_rows(&handles)?.is_empty());
        assert_publication_receipts(&handles, 0)?;
        assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
        let initial_publication = published_state(&fixture, &handles)?;
        let reopen_pending = std::cell::Cell::new(false);
        let fail_after_scan = std::cell::Cell::new(true);
        let callback = |paths, roots: &[(ConnectorKind, ScanRoot)], force_full: bool| {
            assert!(
                !force_full,
                "a callback error must not force a full rebuild"
            );
            reopen_watch_storage_if_pending(
                &handles.storage,
                &fixture.options.db_path,
                &reopen_pending,
                true,
                Some(&progress),
            )?;
            let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
            let mut retry_sources = BTreeSet::new();
            let result = (|| -> Result<()> {
                let outcome = reindex_paths_with_semantic_delta(
                    &fixture.options,
                    paths,
                    roots,
                    &handles.state,
                    &handles.storage,
                    &handles.index,
                    &fixture.index_path,
                    force_full,
                    None,
                    &filter,
                )?;
                retry_sources.extend(outcome.retry_sources);
                if fail_after_scan.replace(false) {
                    assert_eq!(outcome.indexed, 0);
                    assert_eq!(outcome.published_conversations, 0);
                    assert!(retry_sources.is_empty());
                    assert_eq!(
                        *filter.deferred_sources.lock().unwrap(),
                        BTreeSet::from([source.clone()]),
                        "the real connector must discover a different active source"
                    );
                    assert!(canonical_rows(&handles)?.is_empty());
                    assert_publication_receipts(&handles, 0)?;
                    assert!(
                        load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?
                            .is_empty(),
                        "durable replay debt cannot rescue an unadmitted active source"
                    );
                    assert_eq!(published_state(&fixture, &handles)?, initial_publication);
                    close_watch_storage_for_recycle(&handles.storage, &reopen_pending)?;
                    // Preserve the whole archive while causing a real ENOTDIR
                    // open failure after the scan discovered its active source.
                    fs::rename(&archive, &parked_archive)?;
                    fs::write(&archive, b"temporarily unavailable archive directory")?;
                    reopen_watch_storage_if_pending(
                        &handles.storage,
                        &fixture.options.db_path,
                        &reopen_pending,
                        true,
                        Some(&progress),
                    )?;
                    anyhow::bail!("storage recycle unexpectedly bypassed the path obstruction");
                }
                Ok(())
            })();
            let mut deferred = filter.take_deferred_sources();
            deferred.extend(retry_sources);
            finish_watch_callback(result, deferred)
        };

        let mut pending = BTreeSet::from([notification.clone()]);
        assert!(!dispatch_watch_callback(
            &mut pending,
            &roots,
            false,
            &callback
        ));
        assert!(!fail_after_scan.get());
        assert!(reopen_pending.get());
        let retained = BTreeSet::from([notification.clone(), source.clone()]);
        assert_eq!(pending, retained);
        assert!(
            progress
                .last_error
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|error| {
                    error.contains("reopening canonical db after watch recycle")
                })
        );
        assert!(search_ids(&fixture, "recycledeferredgh538")?.is_empty());

        // The original notification vanishes and the active writer closes
        // without changing its content or mtime. No new event is delivered.
        fs::rename(&notification, fixture._temp.path().join("retired-marker"))?;
        lease.unlock()?;
        drop(lease);
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::metadata(&source)?.modified()?, modified_before);
        // A second failure occurs before any connector scan can rediscover the
        // source. Its retained identity must survive that failure too.
        assert!(!dispatch_watch_callback(
            &mut pending,
            &roots,
            false,
            &callback
        ));
        assert_eq!(pending, retained);
        fs::rename(&archive, fixture._temp.path().join("retired-path-blocker"))?;
        fs::rename(&parked_archive, &archive)?;

        assert!(dispatch_watch_callback(
            &mut pending,
            &roots,
            false,
            &callback
        ));
        assert!(pending.is_empty());
        assert!(!reopen_pending.get());
        assert!(progress.last_error.lock().unwrap().is_none());
        let recovered = canonical_rows(&handles)?;
        assert_eq!(recovered.len(), 1);
        let recovered_ids = search_ids(&fixture, "recycledeferredgh538")?;
        assert_eq!(recovered_ids.len(), 1);
        assert!(
            search_ids(&fixture, "recycleunrelatedgh538")?.is_empty(),
            "recovery must not broaden the scan to an unrelated configured root"
        );
        assert_publication_receipts(&handles, 1)?;
        assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
        let published = published_state(&fixture, &handles)?;
        handles.close()?;

        // The recovered source's publication receipt survives a real storage
        // restart, without duplicating identities or refreshing publication.
        let handles = Handles::open(&fixture)?;
        let (outcome, deferred) = handles.scan(&fixture, false)?;
        assert_eq!(outcome.indexed, 0);
        assert_eq!(outcome.published_conversations, 0);
        assert!(deferred.is_empty());
        assert!(outcome.retry_sources.is_empty());
        assert_eq!(canonical_rows(&handles)?, recovered);
        assert_eq!(search_ids(&fixture, "recycledeferredgh538")?, recovered_ids);
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert_publication_receipts(&handles, 1)?;
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::metadata(&source)?.modified()?, modified_before);
        handles.close()?;
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_missing_leaf_promotion_requires_current_matching_debt() -> Result<()> {
    let fixture = Fixture::new(ConnectorKind::Codex)?;
    let handles = Handles::open(&fixture)?;
    let child = ScanRoot::local(fixture.root.path.join("nested"));
    fs::create_dir(&child.path)?;
    let missing = child.path.join("rollout-vanished.jsonl");
    let roots = [
        (fixture.kind, fixture.root.clone()),
        (fixture.kind, child.clone()),
    ];
    let original = vec![missing.clone()];
    let mut selected = original.clone();
    promote_missing_watch_replay_paths(&mut selected, &roots, &handles.storage, None)?;
    assert_eq!(
        selected, original,
        "a missing path alone cannot schedule a scan"
    );

    {
        let storage = handles.storage.lock().unwrap();
        for debt in [
            WatchLexicalReplayDebt::for_root(ConnectorKind::Claude, &fixture.root),
            WatchLexicalReplayDebt {
                source_id: "unconfigured-origin".into(),
                ..WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root)
            },
            WatchLexicalReplayDebt {
                path: child.path.join("different-source.jsonl"),
                ..WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root)
            },
        ] {
            persist_watch_lexical_replay_debt(&storage, &debt)?;
        }
    }
    promote_missing_watch_replay_paths(&mut selected, &roots, &handles.storage, None)?;
    assert_eq!(
        selected, original,
        "unrelated obligations cannot authorize replay"
    );
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt {
            path: missing.clone(),
            ..WatchLexicalReplayDebt::for_root(fixture.kind, &fixture.root)
        },
    )?;
    promote_missing_watch_replay_paths(&mut selected, &roots, &handles.storage, None)?;
    assert_eq!(
        selected,
        vec![missing.clone(), child.path.clone()],
        "retain only the deepest current root for this connector and provenance"
    );

    let no_current_roots = [];
    let mut unconfigured = original.clone();
    promote_missing_watch_replay_paths(
        &mut unconfigured,
        &no_current_roots,
        &handles.storage,
        None,
    )?;
    assert_eq!(
        unconfigured, original,
        "removed configuration cannot be revived by debt"
    );
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_narrowed_root_replays_only_its_share_of_ancestor_debt() -> Result<()> {
    let mut fixture = Fixture::new(ConnectorKind::Codex)?;
    let parent = fixture.root.clone();
    let child = ScanRoot::local(parent.path.join("current-child"));
    let outside_dir = parent.path.join("former-sibling");
    fs::create_dir(&child.path)?;
    fs::create_dir(&outside_dir)?;
    let original_child = fixture.source("child", "ancestorkeptbaselinegh538")?;
    let original_outside = fixture.source("outside", "ancestoroutsidebaselinegh538")?;
    let missing = child.path.join("rollout-child.jsonl");
    let outside = outside_dir.join("rollout-outside.jsonl");
    fs::rename(original_child, &missing)?;
    fs::rename(original_outside, &outside)?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.indexed, 2);
    let child_ids = search_ids(&fixture, "ancestorkeptbaselinegh538")?;
    let outside_ids = search_ids(&fixture, "ancestoroutsidebaselinegh538")?;

    fixture.append(&missing, "child", "ancestorkeptpublicationgh538")?;
    fixture.append(&outside, "outside", "ancestoroutsidepublicationgh538")?;
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(handles.scan(&fixture, false).is_err());
    }
    let committed = canonical_rows(&handles)?;
    assert_eq!(committed.len(), 4);
    let published = published_state(&fixture, &handles)?;
    let watch_state = load_watch_state(&fixture.options.data_dir);
    fs::rename(
        &missing,
        fixture._temp.path().join("retained-current-child"),
    )?;
    fs::rename(
        &outside,
        fixture._temp.path().join("retained-former-sibling"),
    )?;
    handles.close()?;

    // The current configuration now authorizes only the child. Older parent
    // debt remains durable, but must neither strand this child's publication
    // nor authorize replay of its former sibling.
    fixture.root = child;
    let handles = Handles::open(&fixture)?;
    assert_eq!(
        watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &fixture.roots())?,
        BTreeSet::from([fixture.root.path.clone()]),
    );
    let mut pending = BTreeSet::from([missing.clone()]);
    assert!(dispatch_watch_callback(
        &mut pending,
        &fixture.roots(),
        false,
        &|paths, roots, force_full| {
            assert_eq!(paths, vec![missing.clone()]);
            assert!(!force_full);
            let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
            let outcome = reindex_paths_with_semantic_delta(
                &fixture.options,
                paths,
                roots,
                &handles.state,
                &handles.storage,
                &handles.index,
                &fixture.index_path,
                force_full,
                None,
                &filter,
            )?;
            assert_eq!(outcome.published_conversations, 1);
            assert!(filter.take_deferred_sources().is_empty());
            Ok(outcome.retry_sources)
        },
    ));
    assert!(pending.is_empty());
    let recovered_ids = search_ids(&fixture, "ancestorkeptpublicationgh538")?;
    assert_eq!(recovered_ids.len(), 1);
    assert!(search_ids(&fixture, "ancestoroutsidepublicationgh538")?.is_empty());
    assert_eq!(
        search_ids(&fixture, "ancestorkeptbaselinegh538")?,
        child_ids
    );
    assert_eq!(
        search_ids(&fixture, "ancestoroutsidebaselinegh538")?,
        outside_ids
    );
    assert_eq!(canonical_rows(&handles)?, committed);
    assert_eq!(published_state(&fixture, &handles)?.0, published.0);
    assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
    assert_eq!(*handles.state.lock().unwrap(), watch_state);
    assert_publication_receipts(&handles, 0)?;
    let debts = load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?;
    assert_eq!(debts.len(), 1);
    assert_eq!(debts[0].path, crate::normalize_path_identity(&parent.path));

    // Only an explicitly current parent can finish the remaining obligation.
    // Replaying the child again must retain its already-published identities.
    fixture.root = parent;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 2);
    assert_eq!(
        search_ids(&fixture, "ancestorkeptpublicationgh538")?,
        recovered_ids
    );
    assert_eq!(
        search_ids(&fixture, "ancestoroutsidepublicationgh538")?.len(),
        1
    );
    assert_eq!(
        search_ids(&fixture, "ancestorkeptbaselinegh538")?,
        child_ids
    );
    assert_eq!(
        search_ids(&fixture, "ancestoroutsidebaselinegh538")?,
        outside_ids
    );
    assert_eq!(canonical_rows(&handles)?, committed);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    let completed = published_state(&fixture, &handles)?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 0);
    assert_eq!(published_state(&fixture, &handles)?, completed);
    handles.close()?;
    Ok(())
}

fn dispatch_source_retry(
    fixture: &Fixture,
    handles: &Handles,
    pending: &mut BTreeSet<PathBuf>,
) -> Result<WatchReindexOutcome> {
    let observed = std::cell::RefCell::new(None);
    let failure = std::cell::RefCell::new(None);
    let completed = dispatch_watch_callback(
        pending,
        &fixture.roots(),
        false,
        &|paths, roots, force_full| {
            assert!(!force_full);
            let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
            let outcome = reindex_paths_with_semantic_delta(
                &fixture.options,
                paths,
                roots,
                &handles.state,
                &handles.storage,
                &handles.index,
                &fixture.index_path,
                force_full,
                None,
                &filter,
            )
            .inspect_err(|error| {
                failure.replace(Some(format!("{error:#}")));
            })?;
            assert!(filter.take_deferred_sources().is_empty());
            let retries = outcome.retry_sources.clone();
            observed.replace(Some(outcome));
            Ok(retries)
        },
    );
    assert!(completed, "watch callback failed: {failure:?}");
    observed.into_inner().context("watch callback must run")
}

/// One watch cycle over a source whose admitted prefix no longer exists. The
/// cycle fails by name after its healthy siblings have published and, like the
/// live loop, queues the refused file beside the paths that drove the attempt.
fn dispatch_truncated_source(
    fixture: &Fixture,
    handles: &Handles,
    pending: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let refusal = std::cell::RefCell::new(None);
    let completed = dispatch_watch_callback(
        pending,
        &fixture.roots(),
        false,
        &|paths, roots, force_full| {
            assert!(!force_full);
            let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
            let error = reindex_paths_with_semantic_delta(
                &fixture.options,
                paths,
                roots,
                &handles.state,
                &handles.storage,
                &handles.index,
                &fixture.index_path,
                force_full,
                None,
                &filter,
            )
            .err()
            .context("a truncated source must be refused")?;
            assert!(
                error.downcast_ref::<ConnectorScanFailure>().is_some(),
                "{error:#}"
            );
            refusal.replace(Some(format!("{error:#}")));
            finish_watch_callback(Err(error), filter.take_deferred_sources())
        },
    );
    assert!(!completed, "a refused source must not consume its event");
    let refusal = refusal
        .into_inner()
        .context("watch callback must refuse the source")?;
    assert!(refusal.contains("was truncated or replaced"), "{refusal}");
    Ok(())
}

fn zero_emission_source_preserves_recovery(
    kind: ConnectorKind,
    change_sibling: bool,
) -> Result<()> {
    let fixture = Fixture::new(kind)?;
    let source = fixture.source("unproven", "zeroemissionbaselinegh538")?;
    let sibling = fixture.source("sibling", "zeroemissioncontrolgh538")?;
    let handles = Handles::open(&fixture)?;
    handles.scan(&fixture, true)?;
    let old_ids = search_ids(&fixture, "zeroemissionbaselinegh538")?;
    let sibling_ids = search_ids(&fixture, "zeroemissioncontrolgh538")?;
    fixture.append(&source, "unproven", "zeroemissionpublicationgh538")?;
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(handles.scan(&fixture, false).is_err());
    }
    let committed = canonical_rows(&handles)?;
    assert_eq!(committed.len(), 3);
    let published = published_state(&fixture, &handles)?;
    let watch_state = load_watch_state(&fixture.options.data_dir);

    // A truncated transcript yields no messages and no longer holds the prefix
    // already archived from it, so the source is refused. Preserve the original
    // input outside discovery, then model a producer that truncated its
    // transcript before recovery.
    let retained = fixture._temp.path().join("retained-nonempty-source");
    fs::rename(&source, &retained)?;
    fs::write(&source, b"")?;
    if change_sibling {
        fixture.append(&sibling, "sibling", "zeroemissionsiblingappendgh538")?;
    }
    let mut pending = BTreeSet::from([source.clone()]);
    dispatch_truncated_source(&fixture, &handles, &mut pending)?;
    assert!(search_ids(&fixture, "zeroemissionpublicationgh538")?.is_empty());
    assert_eq!(search_ids(&fixture, "zeroemissionbaselinegh538")?, old_ids);
    assert_eq!(
        search_ids(&fixture, "zeroemissioncontrolgh538")?,
        sibling_ids
    );
    let after_sibling = canonical_rows(&handles)?;
    assert_eq!(after_sibling.len(), 3 + usize::from(change_sibling));
    assert_eq!(&after_sibling[..committed.len()], committed.as_slice());
    if change_sibling {
        assert_eq!(
            search_ids(&fixture, "zeroemissionsiblingappendgh538")?.len(),
            1
        );
    }
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_eq!(pending, BTreeSet::from([source.clone()]));
    assert_eq!(published_state(&fixture, &handles)?.0, published.0);
    assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
    assert_eq!(*handles.state.lock().unwrap(), watch_state);
    assert_publication_receipts(&handles, 1)?;

    // The complete sibling retains its receipt even while the zero-output
    // source withholds root completion. Repeated recovery must not republish
    // that healthy history merely to keep the unresolved obligation alive.
    let partial = published_state(&fixture, &handles)?;
    dispatch_truncated_source(&fixture, &handles, &mut pending)?;
    assert_eq!(pending, BTreeSet::from([source.clone()]));
    assert_eq!(published_state(&fixture, &handles)?, partial);
    assert_eq!(canonical_rows(&handles)?, after_sibling);
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    handles.close()?;

    let handles = Handles::open(&fixture)?;
    let mut pending =
        watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &fixture.roots())?;
    assert_eq!(pending, BTreeSet::from([fixture.root.path.clone()]));
    dispatch_truncated_source(&fixture, &handles, &mut pending)?;
    assert_eq!(
        pending,
        BTreeSet::from([fixture.root.path.clone(), source.clone()])
    );
    assert_eq!(published_state(&fixture, &handles)?, partial);
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

    // Restoring a complete source supplies the missing evidence. Its canonical
    // append already exists, so publication recovery must not insert it again.
    // The retained queue, without a newly supplied event, drives this attempt.
    fs::rename(&source, fixture._temp.path().join("retained-empty-source"))?;
    fs::rename(&retained, &source)?;
    let recovered = dispatch_source_retry(&fixture, &handles, &mut pending)?;
    assert_eq!(recovered.published_conversations, 1);
    assert!(pending.is_empty());
    assert_eq!(
        search_ids(&fixture, "zeroemissionpublicationgh538")?.len(),
        1
    );
    assert_eq!(search_ids(&fixture, "zeroemissionbaselinegh538")?, old_ids);
    assert_eq!(
        search_ids(&fixture, "zeroemissioncontrolgh538")?,
        sibling_ids
    );
    assert_eq!(canonical_rows(&handles)?, after_sibling);
    assert_publication_receipts(&handles, 2)?;
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    let complete = published_state(&fixture, &handles)?;
    assert_eq!(handles.scan(&fixture, false)?.0.published_conversations, 0);
    assert_eq!(published_state(&fixture, &handles)?, complete);
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_zero_emission_source_cannot_discharge_sibling_publication_debt() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        for change_sibling in [true, false] {
            zero_emission_source_preserves_recovery(kind, change_sibling)?;
        }
    }
    Ok(())
}

fn prepare_absent_root_publication(
    kind: ConnectorKind,
) -> Result<(Fixture, Handles, BTreeSet<PathBuf>)> {
    let mut fixture = Fixture::new(kind)?;
    fixture.options.progress = Some(Arc::new(IndexingProgress::default()));
    let missing = fixture.source("missing", "absentrootbaselinegh538")?;
    fixture.source("sibling", "absentrootretainedgh538")?;
    let handles = Handles::open(&fixture)?;
    assert_eq!(handles.scan(&fixture, true)?.0.published_conversations, 2);
    fixture.append(&missing, "missing", "absentrootpublicationgh538")?;
    let mut pending = BTreeSet::from([missing.clone()]);
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(!dispatch_watch_callback(
            &mut pending,
            &fixture.roots(),
            false,
            &|paths, roots, force_full| {
                assert!(!force_full);
                let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
                reindex_paths_with_semantic_delta(
                    &fixture.options,
                    paths,
                    roots,
                    &handles.state,
                    &handles.storage,
                    &handles.index,
                    &fixture.index_path,
                    force_full,
                    None,
                    &filter,
                )
                .map(|outcome| outcome.retry_sources)
            },
        ));
    }
    assert_eq!(pending, BTreeSet::from([missing]));
    assert_eq!(canonical_rows(&handles)?.len(), 3);
    assert!(search_ids(&fixture, "absentrootpublicationgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    fs::rename(
        &fixture.root.path,
        fixture._temp.path().join("preserved-source-root"),
    )?;
    Ok((fixture, handles, pending))
}

#[test]
#[serial]
fn gh538_watch_publishes_canonical_debt_after_whole_current_root_disappears() -> Result<()> {
    for kind in [ConnectorKind::Codex, ConnectorKind::Claude] {
        for restart in [false, true] {
            let (fixture, handles, mut pending) = prepare_absent_root_publication(kind)?;
            let old_ids = search_ids(&fixture, "absentrootbaselinegh538")?;
            let retained_ids = search_ids(&fixture, "absentrootretainedgh538")?;
            let rows = canonical_rows(&handles)?;
            let published = published_state(&fixture, &handles)?;
            let watch_state = load_watch_state(&fixture.options.data_dir);
            assert_publication_receipts(&handles, 1)?;
            let handles = if restart {
                handles.close()?;
                let handles = Handles::open(&fixture)?;
                // Only an explicitly retained current root authorizes replay
                // after restart. The old debt cannot supply configuration.
                pending = watch_lexical_replay_sources(
                    &handles.storage.lock().unwrap(),
                    &fixture.roots(),
                )?;
                assert_eq!(pending, BTreeSet::from([fixture.root.path.clone()]));
                handles
            } else {
                handles
            };
            let recovered = dispatch_source_retry(&fixture, &handles, &mut pending)?;
            assert_eq!(recovered.indexed, 2);
            assert_eq!(recovered.published_conversations, 2);
            assert!(pending.is_empty());
            assert_eq!(search_ids(&fixture, "absentrootpublicationgh538")?.len(), 1);
            assert_eq!(search_ids(&fixture, "absentrootbaselinegh538")?, old_ids);
            assert_eq!(
                search_ids(&fixture, "absentrootretainedgh538")?,
                retained_ids
            );
            assert_eq!(canonical_rows(&handles)?, rows);
            assert_eq!(published_state(&fixture, &handles)?.0, published.0);
            assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
            assert_eq!(*handles.state.lock().unwrap(), watch_state);
            assert_eq!(
                fixture
                    .options
                    .progress
                    .as_ref()
                    .unwrap()
                    .phase
                    .load(Ordering::Relaxed),
                0,
            );
            assert_publication_receipts(&handles, 1)?;
            assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());

            let completed = published_state(&fixture, &handles)?;
            pending.insert(fixture.root.path.clone());
            assert_eq!(
                dispatch_source_retry(&fixture, &handles, &mut pending)?.published_conversations,
                0,
            );
            assert!(pending.is_empty());
            assert_eq!(published_state(&fixture, &handles)?, completed);
            assert_eq!(canonical_rows(&handles)?, rows);
            handles.close()?;
        }
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_recovery_requires_commit_before_debt_clearance() -> Result<()> {
    let (fixture, handles, mut pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let retained = pending.clone();
    let rows = canonical_rows(&handles)?;
    let published = published_state(&fixture, &handles)?;
    let watch_state = load_watch_state(&fixture.options.data_dir);
    {
        let _fault = FaultGuard::set(WatchLexicalTestFault::Commit);
        assert!(!dispatch_watch_callback(
            &mut pending,
            &fixture.roots(),
            false,
            &|paths, roots, force_full| {
                let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
                reindex_paths_with_semantic_delta(
                    &fixture.options,
                    paths,
                    roots,
                    &handles.state,
                    &handles.storage,
                    &handles.index,
                    &fixture.index_path,
                    force_full,
                    None,
                    &filter,
                )
                .map(|outcome| outcome.retry_sources)
            },
        ));
    }
    assert_eq!(pending, retained);
    let failed_state = published_state(&fixture, &handles)?;
    assert_eq!(
        failed_state.0, published.0,
        "failed final commit is not completion"
    );
    assert_eq!(
        failed_state.1, published.1,
        "a refused commit must leave the published generation in place"
    );
    assert_eq!(canonical_rows(&handles)?, rows);
    assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
    assert!(search_ids(&fixture, "absentrootpublicationgh538")?.is_empty());
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_eq!(
        fixture
            .options
            .progress
            .as_ref()
            .unwrap()
            .phase
            .load(Ordering::Relaxed),
        0,
    );
    assert_eq!(
        dispatch_source_retry(&fixture, &handles, &mut pending)?.published_conversations,
        2,
    );
    assert!(pending.is_empty());
    assert_eq!(canonical_rows(&handles)?, rows);
    assert_eq!(search_ids(&fixture, "absentrootpublicationgh538")?.len(), 1);
    assert!(load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_recovery_requires_current_authorization() -> Result<()> {
    let (fixture, handles, pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let rows = canonical_rows(&handles)?;
    let published = published_state(&fixture, &handles)?;
    let mut another_source = fixture.root.clone();
    another_source.origin.source_id = "removed-source-control".into();
    for roots in [
        Vec::new(),
        vec![(ConnectorKind::Claude, fixture.root.clone())],
        vec![(fixture.kind, another_source)],
    ] {
        assert!(watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &roots)?.is_empty());
        let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
        let outcome = reindex_paths_with_semantic_delta(
            &fixture.options,
            pending.iter().cloned().collect(),
            &roots,
            &handles.state,
            &handles.storage,
            &handles.index,
            &fixture.index_path,
            false,
            None,
            &filter,
        )?;
        assert_eq!(outcome.published_conversations, 0);
        assert!(outcome.retry_sources.is_empty());
        assert_eq!(canonical_rows(&handles)?, rows);
        assert_eq!(published_state(&fixture, &handles)?, published);
        assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    }
    let mut once = fixture.options.clone();
    once.watch_once_paths = Some(pending.iter().cloned().collect());
    let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
    assert_eq!(
        reindex_paths_with_semantic_delta(
            &once,
            pending.into_iter().collect(),
            &fixture.roots(),
            &handles.state,
            &handles.storage,
            &handles.index,
            &fixture.index_path,
            false,
            None,
            &filter,
        )?
        .published_conversations,
        0,
        "explicit watch-once keeps its absent-path no-op semantics",
    );
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert!(search_ids(&fixture, "absentrootpublicationgh538")?.is_empty());
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_routing_prefers_extant_owner_and_coalesces_duplicates() -> Result<()> {
    let (fixture, handles, pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let nested = ScanRoot::local(fixture.root.path.join("nested"));
    let mut paths: Vec<_> = pending.iter().cloned().collect();
    paths.extend([fixture.root.path.clone(), nested.path.clone()]);
    let selected = promote_missing_watch_replay_paths(
        &mut paths,
        &[
            (fixture.kind, fixture.root.clone()),
            (fixture.kind, nested),
            (fixture.kind, fixture.root.clone()),
        ],
        &handles.storage,
        None,
    )?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].1.path, fixture.root.path);

    let parent = ScanRoot::local(fixture.root.path.parent().unwrap().to_path_buf());
    let roots = [
        (fixture.kind, fixture.root.clone()),
        (fixture.kind, parent.clone()),
    ];
    let mut paths: Vec<_> = pending.iter().cloned().collect();
    assert!(
        promote_missing_watch_replay_paths(&mut paths, &roots, &handles.storage, None,)?.is_empty()
    );
    assert!(paths.contains(&parent.path));
    let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
    let outcome = reindex_paths_with_semantic_delta(
        &fixture.options,
        pending.into_iter().collect(),
        &roots,
        &handles.state,
        &handles.storage,
        &handles.index,
        &fixture.index_path,
        false,
        None,
        &filter,
    )?;
    assert_eq!(
        outcome.published_conversations, 2,
        "one canonical replay per identity"
    );
    assert_eq!(canonical_rows(&handles)?.len(), 3);
    assert_eq!(search_ids(&fixture, "absentrootpublicationgh538")?.len(), 1);
    handles.close()?;
    Ok(())
}

#[test]
fn gh538_watch_absent_root_selection_rejects_nonabsence_errors() -> Result<()> {
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::Other,
    ] {
        let error = watch_replay_root_status(Err(std::io::Error::new(kind, "unavailable root")))
            .expect_err("an unavailable root cannot be certified absent");
        assert_eq!(error.kind(), kind);
    }
    assert_eq!(
        watch_replay_root_status(Err(std::io::Error::from(std::io::ErrorKind::NotADirectory)))?,
        WatchReplayRootStatus::Other,
    );
    assert_eq!(
        watch_replay_root_status(Err(std::io::Error::from(std::io::ErrorKind::NotFound)))?,
        WatchReplayRootStatus::Absent,
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[serial]
fn gh538_watch_absent_root_lookup_loop_cannot_authorize_recovery() -> Result<()> {
    let (fixture, handles, mut pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let published = published_state(&fixture, &handles)?;
    let rows = canonical_rows(&handles)?;
    std::os::unix::fs::symlink(&fixture.root.path, &fixture.root.path)?;
    let error = fs::metadata(&fixture.root.path).expect_err("fixture has a real symlink loop");
    assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
    assert_ne!(error.kind(), std::io::ErrorKind::NotADirectory);
    assert_eq!(
        dispatch_source_retry(&fixture, &handles, &mut pending)?.published_conversations,
        0
    );
    assert_eq!(canonical_rows(&handles)?, rows);
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert!(search_ids(&fixture, "absentrootpublicationgh538")?.is_empty());
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_preserves_nomem_retry_and_discovery_debt() -> Result<()> {
    let (fixture, handles, mut pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let published = published_state(&fixture, &handles)?;
    let now = FrankenStorage::now_millis();
    let mut deferrals = WatchNomemDeferrals::default();
    deferrals.entries.insert(
        "held-source".into(),
        WatchNomemDeferral {
            agent: fixture.kind.slug().into(),
            source_path: fixture.path("missing").display().to_string(),
            external_id: Some("missing".into()),
            deferrals: 1,
            first_deferred_at_ms: now,
            last_deferred_at_ms: now,
            next_retry_at_ms: now.saturating_add(60_000),
            indexed_text_bytes: 1,
        },
    );
    deferrals.save(&fixture.options.data_dir);
    persist_watch_lexical_replay_debt(
        &handles.storage.lock().unwrap(),
        &WatchLexicalReplayDebt::for_discovery(fixture.kind, &fixture.root),
    )?;
    let held = dispatch_source_retry(&fixture, &handles, &mut pending)?;
    assert_eq!(held.published_conversations, 0);
    assert_eq!(pending, BTreeSet::from([fixture.root.path.clone()]));
    assert_eq!(published_state(&fixture, &handles)?, published);
    assert_eq!(
        load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.len(),
        2
    );
    deferrals
        .entries
        .get_mut("held-source")
        .unwrap()
        .next_retry_at_ms = now.saturating_sub(1);
    deferrals.save(&fixture.options.data_dir);
    let recovered = dispatch_source_retry(&fixture, &handles, &mut pending)?;
    assert_eq!(recovered.published_conversations, 2);
    assert!(pending.is_empty());
    let remaining = load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?;
    assert_eq!(remaining.len(), 1);
    assert!(
        remaining[0].discovery_only,
        "canonical publication is not a source census"
    );
    assert_eq!(published_state(&fixture, &handles)?.0, published.0);
    assert_publication_receipts(&handles, 1)?;
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_empty_canonical_identity_retains_debt() -> Result<()> {
    let (fixture, handles, mut pending) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    let published = published_state(&fixture, &handles)?;
    let watch_state = load_watch_state(&fixture.options.data_dir);
    let old_ids = search_ids(&fixture, "absentrootbaselinegh538")?;
    let missing_id = canonical_rows(&handles)?
        .into_iter()
        .find(|(_, _, _, text)| text == "absentrootbaselinegh538")
        .context("canonical baseline identity")?
        .0;
    {
        let storage = handles.storage.lock().unwrap();
        persist::with_ephemeral_writer(
            &storage,
            false,
            "prepare empty absent root identity",
            |writer| {
                writer.raw().execute_compat(
                    "DELETE FROM messages WHERE conversation_id = ?1",
                    &[ParamValue::from(missing_id)],
                )?;
                Ok(())
            },
        )?;
    }
    let outcome = dispatch_source_retry(&fixture, &handles, &mut pending)?;
    assert_eq!(outcome.published_conversations, 1);
    assert!(
        pending.is_empty(),
        "an unrepairable empty identity cannot request a retry loop"
    );
    assert_eq!(search_ids(&fixture, "absentrootbaselinegh538")?, old_ids);
    assert!(search_ids(&fixture, "absentrootpublicationgh538")?.is_empty());
    assert_eq!(canonical_rows(&handles)?.len(), 1);
    assert_eq!(published_state(&fixture, &handles)?.0, published.0);
    assert_eq!(load_watch_state(&fixture.options.data_dir), watch_state);
    assert_eq!(*handles.state.lock().unwrap(), watch_state);
    assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
    assert_publication_receipts(&handles, 1)?;
    handles.close()?;
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_absent_root_honors_exclusion_skip_and_defer_policies() -> Result<()> {
    const CHILD_DATA: &str = "CASS_TEST_GH538_ABSENT_ROOT_POLICY_DATA";
    const CHILD_ROOT: &str = "CASS_TEST_GH538_ABSENT_ROOT_POLICY_ROOT";
    const POLICIES: [&str; 4] = [
        "CASS_EXCLUDE_PATHS",
        "CASS_SKIP_SUBAGENTS",
        "CASS_EXCLUDE_WORKSPACES",
        "CASS_DEFER_LEXICAL_UPDATES",
    ];
    if let Some(data) = std::env::var_os(CHILD_DATA) {
        let data = PathBuf::from(data);
        let root = ScanRoot::local(PathBuf::from(
            std::env::var_os(CHILD_ROOT).context("policy root")?,
        ));
        let index_path = index_dir(&data)?;
        let opts = IndexOptions {
            full: false,
            force_rebuild: false,
            watch: true,
            watch_once_paths: None,
            db_path: data.join("agent_search.db"),
            data_dir: data.clone(),
            semantic: false,
            build_hnsw: false,
            embedder: "hash".into(),
            progress: None,
            watch_interval_secs: 1,
        };
        let handles = Handles {
            storage: Mutex::new(FrankenStorage::open(&opts.db_path)?),
            index: Mutex::new(Some(TantivyIndex::open_or_create(&index_path)?)),
            state: Mutex::new(load_watch_state(&data)),
        };
        let rows = canonical_rows(&handles)?;
        let manifest = fs::read(index_path.join("MANIFEST"))?;
        let timestamp = handles.storage.lock().unwrap().get_last_indexed_at()?;
        let state = load_watch_state(&data);
        let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
        let outcome = reindex_paths_with_semantic_delta(
            &opts,
            vec![root.path.clone()],
            &[(ConnectorKind::Codex, root)],
            &handles.state,
            &handles.storage,
            &handles.index,
            &index_path,
            false,
            None,
            &filter,
        )?;
        assert_eq!(outcome.published_conversations, 0);
        assert!(
            outcome.retry_sources.is_empty(),
            "intentional policy cannot cause a retry loop"
        );
        assert_eq!(canonical_rows(&handles)?, rows);
        assert_eq!(fs::read(index_path.join("MANIFEST"))?, manifest);
        assert_eq!(
            handles.storage.lock().unwrap().get_last_indexed_at()?,
            timestamp
        );
        assert_eq!(load_watch_state(&data), state);
        assert!(!load_watch_lexical_replay_debt(&handles.storage.lock().unwrap())?.is_empty());
        assert_publication_receipts(&handles, 1)?;
        handles.close()?;
        return Ok(());
    }

    let (fixture, handles, _) = prepare_absent_root_publication(ConnectorKind::Codex)?;
    handles.close()?;
    // Each child opens the same isolated archive after the original writer
    // closes. Environment policy changes never race other application tests.
    for (key, value) in [
        (POLICIES[0], fixture.root.path.display().to_string()),
        (POLICIES[1], "1".into()),
        (POLICIES[2], "/receipt-workspace".into()),
        (POLICIES[3], "1".into()),
    ] {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command.args([
            "--exact",
            "indexer::watch_ingestion_tests::gh538_watch_absent_root_honors_exclusion_skip_and_defer_policies",
            "--nocapture",
        ]);
        for policy in POLICIES {
            command.env_remove(policy);
        }
        let output = command
            .env(CHILD_DATA, &fixture.options.data_dir)
            .env(CHILD_ROOT, &fixture.root.path)
            .env(key, value)
            .output()?;
        anyhow::ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "absent-root policy {key} failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    let handles = Handles::open(&fixture)?;
    let mut pending =
        watch_lexical_replay_sources(&handles.storage.lock().unwrap(), &fixture.roots())?;
    assert_eq!(
        dispatch_source_retry(&fixture, &handles, &mut pending)?.published_conversations,
        2
    );
    assert!(pending.is_empty());
    assert_eq!(search_ids(&fixture, "absentrootpublicationgh538")?.len(), 1);
    handles.close()?;
    Ok(())
}
