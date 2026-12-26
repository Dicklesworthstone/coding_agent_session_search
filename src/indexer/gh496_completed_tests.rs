// Included after gh496_tests.rs by indexer::tests. Completion is authority
// over a source generation, not an inference from equal document counts.

#[test]
#[serial_test::serial]
fn gh496_completed_freshness_tracks_growth_without_laundering_cached_counts() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let checkpoint = load_lexical_rebuild_checkpoint(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert_eq!(
        completed_lexical_checkpoint_freshness(&fixture.index_path, &fixture.db_path, &checkpoint,)
            .unwrap(),
        LexicalCheckpointFreshness::Current
    );
    assert!(
        prime_archive_fingerprint_cache_from_verified_checkpoint(
            &fixture.db_path,
            &fixture.index_path,
            || Ok(()),
        )
        .unwrap()
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &fixture.index_path),
        Some(checkpoint.storage_fingerprint.clone())
    );

    gh496_append(&fixture);
    assert!(matches!(
        completed_lexical_checkpoint_freshness(&fixture.index_path, &fixture.db_path, &checkpoint,)
            .unwrap(),
        LexicalCheckpointFreshness::Unverified(_)
    ));
    assert!(
        !prime_archive_fingerprint_cache_from_verified_checkpoint(
            &fixture.db_path,
            &fixture.index_path,
            || Ok(()),
        )
        .unwrap()
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &fixture.index_path),
        None,
        "an old completion cannot prime counts under the appended archive's epoch"
    );
    let current =
        lexical_storage_fingerprint_for_db_cached(&fixture.db_path, &fixture.index_path).unwrap();
    assert_ne!(current, checkpoint.storage_fingerprint);
    assert_eq!(
        current,
        lexical_storage_fingerprint_for_db_strict(&fixture.db_path).unwrap()
    );

    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 3, None).unwrap();
    gh496_assert_exact(&fixture, 3);
    let recovered = load_lexical_rebuild_checkpoint(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert_eq!(
        completed_lexical_checkpoint_freshness(&fixture.index_path, &fixture.db_path, &recovered,)
            .unwrap(),
        LexicalCheckpointFreshness::Current
    );
}

#[test]
#[serial_test::serial]
fn gh496_equal_count_edit_stays_unverified_after_count_cache_refresh() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let checkpoint = load_lexical_rebuild_checkpoint(&fixture.index_path)
        .unwrap()
        .unwrap();
    let manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    storage
        .raw()
        .execute("UPDATE messages SET content = 'growthproof readfreshnessrewrite' WHERE idx = 0")
        .unwrap();
    storage.close_without_checkpoint().unwrap();
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached(&fixture.db_path, &fixture.index_path).unwrap(),
        checkpoint.storage_fingerprint,
        "count/max-ID evidence deliberately cannot detect an in-place edit"
    );
    for _ in 0..3 {
        assert!(matches!(
            completed_lexical_checkpoint_freshness(
                &fixture.index_path,
                &fixture.db_path,
                &checkpoint,
            )
            .unwrap(),
            LexicalCheckpointFreshness::Unverified(_)
        ));
        assert!(
            !prime_archive_fingerprint_cache_from_verified_checkpoint(
                &fixture.db_path,
                &fixture.index_path,
                || Ok(()),
            )
            .unwrap()
        );
    }
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        manifest
    );
    assert!(gh496_search_signature(&fixture.index_path, "readfreshnessrewrite").is_empty());
}

#[test]
#[serial_test::serial]
fn gh496_cache_priming_rejects_a_writer_after_completion_admission() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let mut writer_ran = false;
    assert!(
        !prime_archive_fingerprint_cache_from_verified_checkpoint(
            &fixture.db_path,
            &fixture.index_path,
            || {
                gh496_append(&fixture);
                writer_ran = true;
                Ok(())
            },
        )
        .unwrap()
    );
    assert!(
        writer_ran,
        "exercise the gap after successful source admission"
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &fixture.index_path),
        None
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached(&fixture.db_path, &fixture.index_path).unwrap(),
        lexical_storage_fingerprint_for_db_strict(&fixture.db_path).unwrap()
    );
}

#[test]
#[serial_test::serial]
fn gh496_fingerprint_cache_rejects_a_writer_between_query_and_publication() {
    let fixture = gh496_fixture();
    let cache_dir = fixture.data_dir.join("count-cache-race");
    fs::create_dir(&cache_dir).unwrap();
    let identity = lexical_storage_physical_identity(&fixture.db_path).unwrap();
    let mut writer_ran = false;
    let error = lexical_storage_fingerprint_for_db_disk_cached_with_observer(
        &fixture.db_path,
        &identity,
        &cache_dir,
        || {
            gh496_append(&fixture);
            writer_ran = true;
            Ok(())
        },
    )
    .expect_err("a completed query must not acquire the following writer's identity");
    assert!(writer_ran);
    assert!(lexical_fingerprint_observation_changed(&error), "{error:#}");
    assert!(!cache_dir.join(ARCHIVE_FINGERPRINT_CACHE_FILE).exists());
    let current = lexical_storage_fingerprint_for_db_cached(&fixture.db_path, &cache_dir).unwrap();
    assert_eq!(
        current,
        lexical_storage_fingerprint_for_db_strict(&fixture.db_path).unwrap()
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &cache_dir),
        Some(current)
    );
}

#[test]
#[serial_test::serial]
fn gh496_fingerprint_cache_ignores_legacy_and_oversized_sidecars() {
    let fixture = gh496_fixture();
    let identity = lexical_storage_physical_identity(&fixture.db_path).unwrap();
    let actual = lexical_storage_fingerprint_for_db_strict(&fixture.db_path).unwrap();
    let cache_path = fixture.index_path.join(ARCHIVE_FINGERPRINT_CACHE_FILE);
    let legacy = ArchiveFingerprintCache {
        schema_version: 1,
        identity: identity.clone(),
        fingerprint: "content-v1:999:999:999:999".to_string(),
        computed_at_ms: 0,
        unaudited_index_run: false,
        watcher_pid: None,
    };
    fs::write(&cache_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &fixture.index_path),
        None
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_disk_cached(
            &fixture.db_path,
            &identity,
            &fixture.index_path,
        )
        .unwrap(),
        actual
    );
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&cache_path)
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    assert_eq!(
        lexical_storage_fingerprint_for_db_cached_readonly(&fixture.db_path, &fixture.index_path),
        None,
        "oversized cache files must be rejected before allocation"
    );
    assert_eq!(
        lexical_storage_fingerprint_for_db_disk_cached(
            &fixture.db_path,
            &identity,
            &fixture.index_path,
        )
        .unwrap(),
        actual
    );
}

#[test]
#[serial_test::serial]
fn gh496_metadata_finalization_reports_unverified_without_forcing_catch_up() {
    let _scan_cadence = set_env_var("CASS_AUTO_REFRESH_SOURCE_SCAN_SECS", "300");
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let checkpoint = fs::read(lexical_rebuild_state_path(&fixture.index_path)).unwrap();
    let now = FrankenStorage::now_millis();
    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    storage.set_last_indexed_at(now).unwrap();
    storage.close_without_checkpoint().unwrap();

    for compute_lexical_fingerprint in [true, false, false] {
        let assets = crate::search::asset_state::inspect_search_assets(
            crate::search::asset_state::InspectSearchAssetsInput {
                data_dir: &fixture.data_dir,
                db_path: &fixture.db_path,
                stale_threshold: 60,
                last_indexed_at_ms: Some(now),
                now_ms: now,
                maintenance: crate::search::asset_state::SearchMaintenanceSnapshot::default(),
                semantic_preference: crate::search::asset_state::SemanticPreference::DefaultModel,
                db_available: true,
                compute_lexical_fingerprint,
                inspect_semantic: false,
            },
        )
        .unwrap();
        assert_eq!(assets.lexical.status, "unverified");
        assert!(!assets.lexical.fresh);
        assert!(!assets.lexical.stale);
        assert_eq!(
            assets.lexical.fingerprint.matches_current_db_fingerprint,
            Some(true)
        );
        let mut read_freshness = serde_json::json!({
            "exists": assets.lexical.exists,
            "fresh": assets.lexical.fresh,
            "stale": assets.lexical.stale,
            "rebuilding": assets.lexical.rebuilding,
            "partial": false,
            "pending_sessions": assets.lexical.pending_sessions,
            "last_indexed_at": now,
        });
        assert_eq!(background_refresh::catch_up_reason(&read_freshness), None);
        read_freshness["last_indexed_at"] = serde_json::json!(now - 301_000);
        assert_eq!(
            background_refresh::catch_up_reason(&read_freshness),
            Some("source-scan-overdue")
        );
    }
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        manifest
    );
    assert_eq!(
        fs::read(lexical_rebuild_state_path(&fixture.index_path)).unwrap(),
        checkpoint
    );
}

#[test]
#[serial_test::serial]
fn gh496_same_path_archive_replacement_rejects_completed_and_staged_read_proofs() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let completed = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    gh496_stage_prefix(&fixture.db_path, &fixture.index_path, 1);
    assert!(has_usable_lexical_publication_receipt(
        &fixture.index_path,
        &fixture.db_path
    ));

    let replacement_path = fixture.data_dir.join("replacement.db");
    let replacement = FrankenStorage::open(&replacement_path).unwrap();
    gh496_insert_conversation(&replacement, 9, 2, 32);
    replacement.close().unwrap();
    fs::rename(
        &fixture.db_path,
        fixture.data_dir.join("retained-original.db"),
    )
    .unwrap();
    assert!(
        matches!(
            completed_lexical_checkpoint_freshness_for_state(
                &fixture.index_path,
                &fixture.db_path,
                &completed,
            )
            .unwrap(),
            LexicalCheckpointFreshness::Unverified(_)
        ),
        "temporary source unavailability is not proof of replacement"
    );
    fs::rename(replacement_path, &fixture.db_path).unwrap();
    assert!(matches!(
        completed_lexical_checkpoint_freshness_for_state(
            &fixture.index_path,
            &fixture.db_path,
            &completed,
        )
        .unwrap(),
        LexicalCheckpointFreshness::Incompatible(_)
    ));
    assert!(!has_usable_lexical_publication_receipt(
        &fixture.index_path,
        &fixture.db_path
    ));
}

#[test]
#[serial_test::serial]
fn gh496_read_freshness_rejects_projection_drift_and_corrupt_current_manifest() {
    let _cap = set_env_var("CASS_LEXICAL_MAX_MESSAGE_CONTENT_BYTES", "8192");
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let checkpoint = load_lexical_rebuild_checkpoint(&fixture.index_path)
        .unwrap()
        .unwrap();
    {
        let _changed_cap = set_env_var("CASS_LEXICAL_MAX_MESSAGE_CONTENT_BYTES", "4096");
        assert!(matches!(
            completed_lexical_checkpoint_freshness(
                &fixture.index_path,
                &fixture.db_path,
                &checkpoint
            )
            .unwrap(),
            LexicalCheckpointFreshness::Incompatible(_)
        ));
        assert!(!has_usable_lexical_publication_receipt(
            &fixture.index_path,
            &fixture.db_path
        ));
    }
    fs::copy(
        fixture.index_path.join("MANIFEST"),
        fixture.index_path.join("MANIFEST.prev"),
    )
    .unwrap();
    fs::write(
        fixture.index_path.join("MANIFEST"),
        b"corrupt-current-manifest",
    )
    .unwrap();
    assert!(matches!(
        completed_lexical_checkpoint_freshness(&fixture.index_path, &fixture.db_path, &checkpoint)
            .unwrap(),
        LexicalCheckpointFreshness::Stale(_)
    ));
    assert!(
        !prime_archive_fingerprint_cache_from_verified_checkpoint(
            &fixture.db_path,
            &fixture.index_path,
            || Ok(()),
        )
        .unwrap()
    );
    fs::rename(
        fixture.index_path.join("MANIFEST"),
        fixture.index_path.join("retained-corrupt-MANIFEST"),
    )
    .unwrap();
    assert!(
        matches!(
            completed_lexical_checkpoint_freshness(
                &fixture.index_path,
                &fixture.db_path,
                &checkpoint
            )
            .unwrap(),
            LexicalCheckpointFreshness::Stale(_)
        ),
        "a previous manifest after a missing current manifest is not current proof"
    );
}

#[test]
#[serial_test::serial]
fn gh496_legacy_completed_checkpoint_cannot_certify_same_count_content_edit() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    gh496_assert_exact(&fixture, 2);
    let mut legacy = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(legacy.completed);
    // Simulate the completed v3 checkpoints already deployed on main. Their
    // count/ID fingerprint records no proof of the old source write epoch.
    legacy.resume_binding = None;
    legacy.completed_source_epoch = None;
    persist_lexical_rebuild_state(&fixture.index_path, &legacy).unwrap();

    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    let before = lexical_rebuild_db_state(&storage, &fixture.db_path).unwrap();
    storage
        .raw()
        .execute(
            "UPDATE messages SET content = 'growthproof legacycompletionrewrite' \
             WHERE conversation_id = 1 AND idx = 0",
        )
        .unwrap();
    let after = lexical_rebuild_db_state(&storage, &fixture.db_path).unwrap();
    assert_eq!(before, after, "count/ID evidence must miss this edit");
    assert!(!legacy.matches_run(&after, LEXICAL_REBUILD_PAGE_SIZE));
    let _historical_counts_refreshed =
        persist_completed_lexical_rebuild_checkpoint_from_observations(
            &storage,
            &fixture.index_path,
            after.clone(),
            after.total_messages,
            max_conversation_id_exact(&storage).unwrap(),
            live_tantivy_doc_count(&fixture.index_path).unwrap(),
            true,
        )
        .unwrap();
    let refreshed = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(refreshed.resume_binding.is_none());
    assert!(refreshed.completed_source_epoch.is_none());
    assert!(!refreshed.matches_run(&after, LEXICAL_REBUILD_PAGE_SIZE));
    assert!(!published_lexical_index_validated_for_current_data(
        &fixture.index_path,
        &fixture.db_path
    ));
    // Refusing certification does not destroy the readable prior generation.
    assert_eq!(
        gh496_search_signature(&fixture.index_path, "finalword0z0").len(),
        1
    );
    assert!(gh496_search_signature(&fixture.index_path, "legacycompletionrewrite").is_empty());
    drop(storage);

    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    gh496_assert_exact(&fixture, 2);
    assert_eq!(
        gh496_search_signature(&fixture.index_path, "legacycompletionrewrite").len(),
        1
    );
}

#[test]
#[serial_test::serial]
fn gh496_count_refresh_cannot_complete_or_overwrite_an_incomplete_staged_audit() {
    let fixture = gh496_fixture();
    let before = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(before.is_incomplete());
    let scratch = staged_lexical_rebuild_scratch_path(&fixture.index_path);
    let candidate_manifest = fs::read(scratch.join("MANIFEST")).unwrap();
    let storage = FrankenStorage::open_strict_readonly(&fixture.db_path).unwrap();
    // This probe needs exact live coverage; the structural helper deliberately
    // omits message totals. Match the production refresh's counted inputs.
    let db_state = lexical_rebuild_db_state_with_exact_totals(
        &storage,
        &fixture.db_path,
        count_total_conversations_exact(&storage).unwrap(),
        count_total_messages_exact(&storage).unwrap(),
    )
    .unwrap();
    let observed_docs = live_tantivy_doc_count(&fixture.index_path).unwrap();
    assert_eq!(observed_docs, Some(db_state.total_messages));
    assert!(
        !persist_completed_lexical_rebuild_checkpoint_from_observations(
            &storage,
            &fixture.index_path,
            db_state.clone(),
            db_state.total_messages,
            max_conversation_id_exact(&storage).unwrap(),
            observed_docs,
            true,
        )
        .unwrap(),
        "the prior live count cannot certify the separately staged candidate"
    );
    assert_eq!(
        load_lexical_rebuild_state(&fixture.index_path)
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(
        fs::read(scratch.join("MANIFEST")).unwrap(),
        candidate_manifest
    );
}

#[test]
#[serial_test::serial]
fn gh496_final_certification_respects_deferred_audit_and_settled_epoch() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    storage
        .set_last_indexed_at(FrankenStorage::now_millis())
        .unwrap();
    close_storage_after_index(storage, &fixture.db_path, "final certification test").unwrap();
    let checkpoint_path = lexical_rebuild_state_path(&fixture.index_path);
    let checkpoint_before = fs::read(&checkpoint_path).unwrap();
    let native_before = fs::read(fixture.index_path.join("MANIFEST")).unwrap();

    assert!(
        !lexical_resume::certify_after_index(
            &fixture.db_path,
            &fixture.index_path,
            false,
            None,
            None,
        )
        .unwrap(),
        "deferred maintenance must not audit or renew the changed epoch"
    );
    assert_eq!(fs::read(&checkpoint_path).unwrap(), checkpoint_before);
    assert!(
        lexical_resume::certify_after_index(
            &fixture.db_path,
            &fixture.index_path,
            true,
            None,
            None,
        )
        .unwrap()
    );
    let checkpoint = load_lexical_rebuild_checkpoint(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert_eq!(
        completed_lexical_checkpoint_freshness(&fixture.index_path, &fixture.db_path, &checkpoint,)
            .unwrap(),
        LexicalCheckpointFreshness::Current
    );
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        native_before,
        "certification must not rebuild the published documents"
    );
}

#[test]
#[serial_test::serial]
fn gh496_metadata_epoch_drift_is_revalidated_without_native_writes() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let before = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    storage
        .set_last_indexed_at(FrankenStorage::now_millis())
        .unwrap();
    storage.close_without_checkpoint().unwrap();
    assert!(!before.completed_source_matches(&fixture.db_path));
    let manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let segments = gh496_segments(&fixture.index_path);
    let mut observed_messages = 0;
    let mut committed_batches = 0;
    let result = lexical_resume::revalidate_completed_with_observer(
        &fixture.db_path,
        &fixture.index_path,
        before,
        None,
        None,
        |event| {
            match event {
                lexical_resume::Event::CanonicalMessage { .. } => observed_messages += 1,
                lexical_resume::Event::CommittedBatch { .. } => committed_batches += 1,
                lexical_resume::Event::BeforeCandidateAdmission
                | lexical_resume::Event::CandidateReleased
                | lexical_resume::Event::BeforePublication => {}
            }
            Ok(())
        },
    )
    .unwrap()
    .expect("unchanged canonical projections must revalidate");
    assert_eq!(result.indexed_docs, 4);
    assert_eq!(observed_messages, 4);
    assert_eq!(
        committed_batches, 0,
        "completion audit must not rewrite native documents"
    );
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        manifest
    );
    gh496_assert_segments_retained(&fixture.index_path, &segments);
    let after = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(after.completed_source_matches(&fixture.db_path));
    assert!(published_lexical_index_validated_for_current_data(
        &fixture.index_path,
        &fixture.db_path
    ));
    gh496_assert_exact(&fixture, 2);
}

#[test]
#[serial_test::serial]
fn gh496_completed_revalidation_does_not_absorb_a_raw_writer() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let before = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    let manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let writer = FrankenStorage::open(&fixture.db_path).unwrap();
    writer
        .set_last_indexed_at(FrankenStorage::now_millis())
        .unwrap();
    let mut changed = false;
    let error = lexical_resume::revalidate_completed_with_observer(
        &fixture.db_path,
        &fixture.index_path,
        before.clone(),
        None,
        None,
        |event| {
            if let lexical_resume::Event::BeforePublication = event {
                writer.raw().execute(
                    "UPDATE messages SET content = 'growthproof racedcompletionaudit' \
                     WHERE conversation_id = 1 AND idx = 0",
                )?;
                changed = true;
            }
            Ok(())
        },
    )
    .expect_err("a source write after verification must not renew completion authority");
    assert!(changed);
    assert!(error.is::<lexical_resume::SourceChanged>(), "{error:#}");
    assert_eq!(
        load_lexical_rebuild_state(&fixture.index_path)
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        manifest
    );
    assert!(!published_lexical_index_validated_for_current_data(
        &fixture.index_path,
        &fixture.db_path
    ));
    drop(writer);
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    gh496_assert_exact(&fixture, 2);
    assert_eq!(
        gh496_search_signature(&fixture.index_path, "racedcompletionaudit").len(),
        1
    );
}

#[test]
#[serial_test::serial]
fn gh496_count_refresh_clears_proof_when_same_count_native_generation_changes() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let before = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(before.completed_source_epoch.is_some());
    let mut documents = gh496_documents(&fixture.db_path);
    documents[0].content = "growthproof substitutednativebody".into();
    let mut index = TantivyIndex::open_or_create(&fixture.index_path).unwrap();
    index
        .upsert_prebuilt_documents_slice(&documents[..1])
        .unwrap();
    index.commit().unwrap();
    assert_eq!(index.doc_count().unwrap(), 4);
    drop(index);
    assert!(!published_lexical_index_validated_for_current_data(
        &fixture.index_path,
        &fixture.db_path
    ));
    let storage = FrankenStorage::open_strict_readonly(&fixture.db_path).unwrap();
    let db_state = lexical_rebuild_db_state(&storage, &fixture.db_path).unwrap();
    assert!(
        !matching_lexical_rebuild_state_status(&fixture.index_path, &db_state)
            .unwrap()
            .has_completed_checkpoint
    );
    assert!(
        !matching_completed_lexical_rebuild_state_status_without_fingerprint(
            &fixture.index_path,
            &fixture.db_path,
            db_state.total_conversations,
        )
        .unwrap()
        .unwrap()
        .has_completed_checkpoint
    );
    refresh_completed_lexical_rebuild_checkpoint(&storage, &fixture.db_path, &fixture.data_dir)
        .unwrap();
    storage.close_without_checkpoint().unwrap();
    let refreshed = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert!(
        refreshed.completed_source_epoch.is_none(),
        "a new native manifest cannot inherit an older source proof"
    );
    assert!(!published_lexical_index_validated_for_current_data(
        &fixture.index_path,
        &fixture.db_path
    ));
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    gh496_assert_exact(&fixture, 2);
    assert!(gh496_search_signature(&fixture.index_path, "substitutednativebody").is_empty());
    assert_eq!(
        gh496_search_signature(&fixture.index_path, "finalword0z0").len(),
        1
    );
}

fn gh496_assert_completed_artifact_pair(
    fixture: &Gh496Fixture,
    conversations: usize,
    messages: usize,
    documents: usize,
) -> super::LexicalRebuildEquivalenceEvidence {
    let state = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    let manifest = lexical_generation::load_manifest(&fixture.index_path)
        .unwrap()
        .unwrap();
    let evidence: super::LexicalRebuildEquivalenceEvidence = serde_json::from_slice(
        &fs::read(lexical_rebuild_equivalence_evidence_path(
            &fixture.index_path,
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(state.completed);
    assert!(state.completed_source_matches(&fixture.db_path));
    assert_eq!(state.db.total_conversations, conversations);
    assert_eq!(state.db.total_messages, messages);
    assert_eq!(state.indexed_docs, documents);
    assert_eq!(manifest.source_db_fingerprint, state.db.storage_fingerprint);
    assert_eq!(manifest.conversation_count, conversations as u64);
    assert_eq!(manifest.message_count, messages as u64);
    assert_eq!(manifest.indexed_doc_count, documents as u64);
    assert_eq!(
        manifest.build_state,
        lexical_generation::LexicalGenerationBuildState::Validated
    );
    assert_eq!(
        manifest.publish_state,
        lexical_generation::LexicalGenerationPublishState::Published
    );
    assert_eq!(evidence.document_count, documents as u64);
    assert_eq!(
        manifest.equivalence_manifest_fingerprint.as_ref(),
        Some(&evidence.manifest_fingerprint)
    );
    // Counts and paired JSON alone cannot prove that this native generation
    // contains every canonical projection with its current stored content.
    gh496_assert_exact(fixture, conversations);
    evidence
}

#[test]
#[serial_test::serial]
fn gh496_completed_revalidation_refreshes_artifact_pair_after_unindexed_growth() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let before = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    let old_evidence = gh496_assert_completed_artifact_pair(&fixture, 2, 4, 4);
    let native_manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let native_fingerprint = index_meta_fingerprint(&fixture.index_path).unwrap();
    let segments = gh496_segments(&fixture.index_path);

    let storage = FrankenStorage::open(&fixture.db_path).unwrap();
    gh496_insert_conversation(&storage, 2, 0, 32);
    let noise_conversation = gh496_insert_conversation(&storage, 3, 2, 32);
    storage
        .raw()
        .execute(&format!(
            "UPDATE messages SET content = '   ' WHERE conversation_id = {noise_conversation}"
        ))
        .unwrap();
    storage.close_without_checkpoint().unwrap();
    assert_eq!(gh496_documents(&fixture.db_path).len(), 4);

    let mut observed_messages = 0;
    let mut committed_batches = 0;
    let outcome = lexical_resume::revalidate_completed_with_observer(
        &fixture.db_path,
        &fixture.index_path,
        before.clone(),
        None,
        None,
        |event| {
            match event {
                lexical_resume::Event::CanonicalMessage { .. } => observed_messages += 1,
                lexical_resume::Event::CommittedBatch { .. } => committed_batches += 1,
                lexical_resume::Event::BeforeCandidateAdmission
                | lexical_resume::Event::CandidateReleased
                | lexical_resume::Event::BeforePublication => {}
            }
            Ok(())
        },
    )
    .unwrap()
    .expect("empty and noise-only growth preserves every native document");
    assert_eq!(observed_messages, 6);
    assert_eq!(committed_batches, 0);
    assert_eq!(outcome.observed_conversations, 4);
    assert_eq!(outcome.observed_messages, Some(6));
    assert_eq!(outcome.indexed_docs, 4);
    let evidence = gh496_assert_completed_artifact_pair(&fixture, 4, 6, 4);
    assert_eq!(outcome.equivalence.as_ref(), Some(&evidence));
    assert_ne!(
        evidence.manifest_fingerprint,
        old_evidence.manifest_fingerprint
    );
    let after = load_lexical_rebuild_state(&fixture.index_path)
        .unwrap()
        .unwrap();
    assert_ne!(after.db.storage_fingerprint, before.db.storage_fingerprint);
    let status = matching_lexical_rebuild_state_status(&fixture.index_path, &after.db).unwrap();
    assert_eq!(status.completed_exact_totals, Some((4, 6)));
    assert_eq!(status.completed_indexed_docs, Some(4));
    assert_eq!(
        fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
        native_manifest
    );
    assert_eq!(
        index_meta_fingerprint(&fixture.index_path).unwrap(),
        native_fingerprint
    );
    gh496_assert_segments_retained(&fixture.index_path, &segments);
}

#[test]
#[serial_test::serial]
fn gh496_completed_revalidation_repairs_missing_or_corrupt_artifact_pair() {
    let fixture = gh496_fixture();
    rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
    let native_manifest = fs::read(fixture.index_path.join("MANIFEST")).unwrap();
    let segments = gh496_segments(&fixture.index_path);
    for (name, path) in [
        (
            "generation",
            lexical_generation::manifest_path(&fixture.index_path),
        ),
        (
            "equivalence",
            lexical_rebuild_equivalence_evidence_path(&fixture.index_path),
        ),
    ] {
        for damage in ["missing", "corrupt"] {
            let before = load_lexical_rebuild_state(&fixture.index_path)
                .unwrap()
                .unwrap();
            assert!(before.completed_source_matches(&fixture.db_path));
            if damage == "missing" {
                fs::rename(
                    &path,
                    fixture._tmp.path().join(format!("held-{name}-artifact")),
                )
                .unwrap();
            } else {
                fs::write(&path, b"{ interrupted paired artifact").unwrap();
            }
            let mut observed_messages = 0;
            let outcome = lexical_resume::revalidate_completed_with_observer(
                &fixture.db_path,
                &fixture.index_path,
                before,
                None,
                None,
                |event| {
                    match event {
                        lexical_resume::Event::CanonicalMessage { .. } => observed_messages += 1,
                        lexical_resume::Event::CommittedBatch { .. } => {
                            panic!("repairing completion metadata must not commit native documents")
                        }
                        lexical_resume::Event::BeforeCandidateAdmission
                        | lexical_resume::Event::CandidateReleased
                        | lexical_resume::Event::BeforePublication => {}
                    }
                    Ok(())
                },
            )
            .unwrap()
            .expect("a verified native generation can repair its paired artifacts");
            assert_eq!(observed_messages, 4, "{name}/{damage} must force an audit");
            let evidence = gh496_assert_completed_artifact_pair(&fixture, 2, 4, 4);
            assert_eq!(outcome.equivalence.as_ref(), Some(&evidence));
            assert_eq!(
                fs::read(fixture.index_path.join("MANIFEST")).unwrap(),
                native_manifest
            );
            gh496_assert_segments_retained(&fixture.index_path, &segments);
        }
    }
}

/// A Codex home with one finished session, indexed by whole index runs (q0lcf).
struct IdleRunFixture {
    /// Without it a session counts as unfinished for two minutes after its last
    /// write, and every run reads and stores it again.
    _finished_sessions: EnvGuard,
    _tmp: TempDir,
    codex_home: PathBuf,
    session: PathBuf,
    data_dir: PathBuf,
    db_path: PathBuf,
}

/// `last_indexed_at`, `last_scan_ts` and Codex's own scan watermark.
type IndexTimes = [Option<i64>; 3];

impl IdleRunFixture {
    fn indexed() -> Result<Self> {
        let tmp = TempDir::new()?;
        let codex_home = tmp.path().join(".codex");
        let session = codex_home.join("sessions/2026/05/28/rollout-q0lcf.jsonl");
        write_semantic_watch_once_codex_session(&session, "q0lcf", "idlerunfirst")?;
        let data_dir = tmp.path().join("cass-data");
        fs::create_dir_all(&data_dir)?;
        let fixture = Self {
            codex_home,
            session,
            db_path: data_dir.join("agent_search.db"),
            data_dir,
            _finished_sessions: set_env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0"),
            _tmp: tmp,
        };
        assert_ne!(fixture.index(true)?.0, "unverified");
        assert!(!fixture.search("idlerunfirst")?.is_empty());
        Ok(fixture)
    }

    /// One whole `cass index`, and how it left the lexical certification.
    fn index(&self, full: bool) -> Result<(&'static str, &'static str)> {
        self.index_with(full, false)
    }

    fn index_with(&self, full: bool, force_rebuild: bool) -> Result<(&'static str, &'static str)> {
        // Two runs must not share a millisecond: the tests compare their times.
        std::thread::sleep(Duration::from_millis(5));
        let progress = Arc::new(IndexingProgress::default());
        run_index_with_local_connector_roots(
            IndexOptions {
                full,
                force_rebuild,
                watch: false,
                watch_once_paths: None,
                db_path: self.db_path.clone(),
                data_dir: self.data_dir.clone(),
                semantic: false,
                build_hnsw: false,
                embedder: "hash".into(),
                progress: Some(Arc::clone(&progress)),
                watch_interval_secs: 30,
            },
            HashMap::from([("codex".to_owned(), vec![self.codex_home.clone()])]),
            None,
        )?;
        let stats = progress.stats.lock().unwrap();
        let certification = stats
            .lexical_certification
            .as_ref()
            .context("the run must report its lexical certification")?;
        Ok((certification.status, certification.content_audit))
    }

    fn search(&self, query: &str) -> Result<Vec<String>> {
        Ok(gh496_search_signature(&index_dir(&self.data_dir)?, query))
    }

    /// The times as every reader of the archive gets them.
    fn reported_times(&self) -> Result<IndexTimes> {
        let storage = FrankenStorage::open_readonly(&self.db_path)?;
        let codex = storage.get_connector_last_scan_ts("codex")?;
        assert_eq!(
            storage.connector_scan_states(&["codex"])?["codex"].last_scan_ts,
            codex
        );
        Ok([
            storage.get_last_indexed_at()?,
            storage.get_last_scan_ts()?,
            codex,
        ])
    }

    /// The times in `meta`, whatever is recorded beside the archive.
    fn stored_times(&self) -> Result<IndexTimes> {
        let storage = FrankenStorage::open_readonly(&self.db_path)?;
        let stored = |key: &str| -> Result<Option<i64>> {
            Ok(storage
                .raw()
                .query_map_collect(
                    "SELECT value FROM meta WHERE key = ?1",
                    &[ParamValue::from(key.to_owned())],
                    |row| row.get_typed::<String>(0),
                )?
                .first()
                .map(|value| value.parse())
                .transpose()?)
        };
        Ok([
            stored("last_indexed_at")?,
            stored("last_scan_ts")?,
            stored("last_scan_ts:connector:codex")?,
        ])
    }
}

fn q0lcf_all_later(after: &IndexTimes, before: &IndexTimes) -> bool {
    after
        .iter()
        .zip(before)
        .all(|(after, before)| after.is_some() && after > before)
}

#[test]
#[serial_test::serial]
fn q0lcf_run_that_finds_nothing_new_leaves_the_certified_archive_alone() -> Result<()> {
    let fixture = IdleRunFixture::indexed()?;
    let stored = fixture.stored_times()?;
    let certified = ArchiveEpoch::capture(&fixture.db_path)?;
    let mut previous = fixture.reported_times()?;
    assert_eq!(previous, stored, "the first run records its times in meta");
    for run in 0..3 {
        assert_eq!(
            fixture.index(false)?,
            ("current", "not_needed"),
            "run {run} must not read the stored messages again"
        );
        assert_eq!(ArchiveEpoch::capture(&fixture.db_path)?, certified);
        assert_eq!(fixture.stored_times()?, stored);
        let reported = fixture.reported_times()?;
        assert!(
            q0lcf_all_later(&reported, &previous),
            "run {run}: {previous:?} -> {reported:?}"
        );
        previous = reported;
    }

    // `--full` may do maintenance of its own. Either way its times count.
    assert_ne!(fixture.index(true)?.0, "unverified");
    let reported = fixture.reported_times()?;
    assert!(
        q0lcf_all_later(&reported, &previous),
        "--full: {previous:?} -> {reported:?}"
    );
    Ok(())
}

/// A rebuild certifies the index before the run closes the archive, and finds
/// no new messages either. Its times must outlive that close.
#[test]
#[serial_test::serial]
fn q0lcf_run_that_only_rebuilds_the_index_still_records_its_times() -> Result<()> {
    let fixture = IdleRunFixture::indexed()?;
    for lose_index in [false, true] {
        let before = fixture.reported_times()?[0];
        if lose_index {
            fs::remove_dir_all(index_dir(&fixture.data_dir)?)?;
        }
        let (status, _) = fixture.index_with(!lose_index, !lose_index)?;
        assert_ne!(status, "unverified", "lose_index={lose_index}");
        let after = fixture.reported_times()?[0];
        assert!(
            after > before,
            "lose_index={lose_index}: {before:?} -> {after:?}"
        );
        assert!(!fixture.search("idlerunfirst")?.is_empty());
        assert_eq!(
            fixture.index(false)?,
            ("current", "not_needed"),
            "lose_index={lose_index}: the run after a rebuild is idle again"
        );
        assert!(fixture.reported_times()?[0] > after);
    }
    Ok(())
}

#[test]
#[serial_test::serial]
fn q0lcf_run_that_adds_messages_audits_them_and_stores_its_times() -> Result<()> {
    use std::io::Write;

    let fixture = IdleRunFixture::indexed()?;
    assert_eq!(fixture.index(false)?, ("current", "not_needed"));
    let idle = fixture.reported_times()?;
    std::thread::sleep(Duration::from_millis(5));
    fs::OpenOptions::new()
        .append(true)
        .open(&fixture.session)?
        .write_all(
            br#"{"timestamp":"2026-05-28T09:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"idlerunappended question"}]}}
{"timestamp":"2026-05-28T09:00:04.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"idlerunappended answer"}]}}
"#,
        )?;

    assert_eq!(fixture.index(false)?, ("renewed", "ran"));
    assert!(!fixture.search("idlerunappended")?.is_empty());
    assert!(crate::storage::sqlite::IdleRun::current(&fixture.db_path).is_none());
    let stored = fixture.stored_times()?;
    assert!(q0lcf_all_later(&stored, &idle), "{idle:?} -> {stored:?}");
    assert_eq!(fixture.reported_times()?, stored);

    assert_eq!(fixture.index(false)?, ("current", "not_needed"));
    Ok(())
}

#[test]
#[serial_test::serial]
fn q0lcf_edit_by_another_writer_ends_the_idle_record_and_is_still_found() -> Result<()> {
    let fixture = IdleRunFixture::indexed()?;
    let stored = fixture.stored_times()?;
    assert_eq!(fixture.index(false)?, ("current", "not_needed"));
    assert!(q0lcf_all_later(&fixture.reported_times()?, &stored));

    // As many rows and the same highest ids as before: only the write epoch
    // tells this archive from the certified one.
    let writer = FrankenStorage::open(&fixture.db_path)?;
    assert_eq!(
        writer
            .raw()
            .execute("UPDATE messages SET content = 'idlerunhiddenedit' WHERE idx = 0")?,
        1
    );
    writer.close_without_checkpoint()?;
    assert!(crate::storage::sqlite::IdleRun::current(&fixture.db_path).is_none());
    assert_eq!(
        fixture.reported_times()?,
        stored,
        "the older stored times must apply again"
    );

    let (status, content_audit) = fixture.index(false)?;
    assert!(
        status == "unverified" || !fixture.search("idlerunhiddenedit")?.is_empty(),
        "the edit was neither indexed nor reported: {status}, {content_audit}"
    );
    Ok(())
}

#[test]
#[serial_test::serial]
fn q0lcf_times_go_to_the_archive_when_they_are_not_all_that_changed() -> Result<()> {
    let fixture = IdleRunFixture::indexed()?;
    let index_path = index_dir(&fixture.data_dir)?;
    let now_ms = FrankenStorage::now_millis();
    let times = IndexRunTimes {
        now_ms,
        scan_start_ts: now_ms - 1,
        advances_global_watermark: true,
        scanned_connectors: BTreeSet::from(["codex".to_owned()]),
    };
    let certify = || -> Result<()> {
        assert!(lexical_resume::certify_after_index(
            &fixture.db_path,
            &index_path,
            true,
            None,
            None,
        )?);
        Ok(())
    };
    let unchanged = |storage: &FrankenStorage| {
        times.are_all_that_changed(storage, &fixture.db_path, &index_path)
    };
    // The answer for an archive that was closed and certified after `change`.
    let unchanged_after = |change: &dyn Fn(&FrankenStorage) -> Result<()>| -> Result<bool> {
        let storage = FrankenStorage::open(&fixture.db_path)?;
        change(&storage)?;
        close_storage_after_index(storage, &fixture.db_path, "idle-run test")?;
        certify()?;
        let storage = FrankenStorage::open(&fixture.db_path)?;
        let answer = unchanged(&storage);
        storage.close_without_checkpoint()?;
        Ok(answer)
    };
    let save_watermark =
        |storage: &FrankenStorage| record_connector_scan_watermark(storage, "codex", now_ms - 2);
    assert!(unchanged_after(&|_| Ok(()))?);

    // Certified content, but a watermark would also record a new exclusion
    // policy or scan contract. Those live only in the archive.
    for key in [
        format!("{WORKSPACE_EXCLUSION_SCAN_PREFIX}codex"),
        "scan_contract:connector:codex".to_owned(),
    ] {
        let earlier = |storage: &FrankenStorage| -> Result<()> {
            storage.raw().execute_compat(
                "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, 'an earlier one')",
                &[ParamValue::from(key.clone())],
            )?;
            Ok(())
        };
        assert!(!unchanged_after(&earlier)?, "{key}");
        assert!(unchanged_after(&save_watermark)?, "{key}");
    }

    // Certified while the WAL still holds frames, as after a rebuild: closing
    // the archive moves its epoch.
    let storage = FrankenStorage::open(&fixture.db_path)?;
    save_watermark(&storage)?;
    certify()?;
    assert!(certified_archive_epoch(&fixture.db_path, &index_path).is_some());
    assert!(!unchanged(&storage));

    // A write after that decision, before the times are recorded.
    storage
        .raw()
        .execute("UPDATE messages SET content = 'idlerunlateedit' WHERE idx = 0")?;
    close_storage_after_index(storage, &fixture.db_path, "idle-run test")?;
    assert!(!times.record_beside_archive(&fixture.db_path, &index_path));
    times.persist_in_closed_archive(&fixture.db_path);
    let expected = [Some(now_ms), Some(now_ms - 1), Some(now_ms - 1)];
    assert_eq!(fixture.stored_times()?, expected);
    assert_eq!(fixture.reported_times()?, expected);
    Ok(())
}

#[test]
fn q0lcf_idle_record_applies_only_to_the_exact_archive_it_names() -> Result<()> {
    use crate::storage::sqlite::{IdleRun, database_sidecar_path};

    let tmp = TempDir::new()?;
    let archive_at = |name: &str| -> Result<PathBuf> {
        let db_path = tmp.path().join(name);
        let storage = FrankenStorage::open(&db_path)?;
        storage.set_last_indexed_at(10)?;
        storage.set_last_scan_ts(5)?;
        storage.set_connector_last_scan_ts("codex", 5)?;
        storage.set_connector_last_scan_ts("claude", 7)?;
        storage.close()?;
        Ok(db_path)
    };
    let times = |db_path: &Path| -> Result<[Option<i64>; 4]> {
        let storage = FrankenStorage::open_readonly(db_path)?;
        Ok([
            storage.get_last_indexed_at()?,
            storage.get_last_scan_ts()?,
            storage.get_connector_last_scan_ts("codex")?,
            storage.get_connector_last_scan_ts("claude")?,
        ])
    };
    let sidecar = |db_path: &Path| {
        database_sidecar_path(
            &crate::normalize_path_identity(db_path),
            ".cass-idle-run.json",
        )
    };
    let stored = [Some(10), Some(5), Some(5), Some(7)];
    let db_path = archive_at("agent_search.db")?;
    assert_eq!(times(&db_path)?, stored);

    let archive = ArchiveEpoch::capture(&db_path)?;
    IdleRun::record(&db_path, archive.clone(), 20, Some(15), [("Codex", 15)])?;
    assert_eq!(times(&db_path)?, [Some(20), Some(15), Some(15), Some(7)]);
    // A run that advanced no watermark keeps those of the run before it.
    IdleRun::record(&db_path, archive, 30, None, std::iter::empty())?;
    let recorded = [Some(30), Some(15), Some(15), Some(7)];
    assert_eq!(times(&db_path)?, recorded);

    let record = fs::read_to_string(sidecar(&db_path))?;
    let newer = record.replace("\"version\":1", "\"version\":2");
    assert_ne!(newer, record);
    for unusable in ["", "{", &record[..record.len() / 2], &newer] {
        fs::write(sidecar(&db_path), unusable)?;
        assert_eq!(times(&db_path)?, stored, "{unusable:?}");
    }

    let other = archive_at("other.db")?;
    fs::write(sidecar(&other), &record)?;
    assert_eq!(times(&other)?, stored, "a record names one archive");

    fs::write(sidecar(&db_path), &record)?;
    assert_eq!(times(&db_path)?, recorded);
    let writer = FrankenStorage::open(&db_path)?;
    writer.set_connector_last_scan_ts("claude", 8)?;
    assert_eq!(
        times(&db_path)?,
        [Some(10), Some(5), Some(5), Some(8)],
        "any later write ends the record"
    );
    writer.close()?;
    Ok(())
}

#[test]
fn q0lcf_closing_an_unchanged_archive_keeps_its_epoch() -> Result<()> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("agent_search.db");
    let storage = FrankenStorage::open(&db_path)?;
    storage.set_last_indexed_at(1)?;
    close_storage_after_index(storage, &db_path, "idle-run test")?;
    assert!(wal_holds_no_frames(&db_path));
    let settled = ArchiveEpoch::capture(&db_path)?;
    for _ in 0..2 {
        close_storage_after_index(FrankenStorage::open(&db_path)?, &db_path, "idle-run test")?;
        assert_eq!(ArchiveEpoch::capture(&db_path)?, settled);
    }

    // Frames that an interrupted run left behind are still folded in.
    let storage = FrankenStorage::open(&db_path)?;
    storage.set_last_indexed_at(2)?;
    storage.close_without_checkpoint()?;
    assert!(!wal_holds_no_frames(&db_path));
    close_storage_after_index(FrankenStorage::open(&db_path)?, &db_path, "idle-run test")?;
    assert!(wal_holds_no_frames(&db_path));
    assert_eq!(
        FrankenStorage::open_readonly(&db_path)?.get_last_indexed_at()?,
        Some(2)
    );
    Ok(())
}

#[test]
#[serial_test::serial]
fn gh496_completed_fast_path_rechecks_source_and_native_generation_before_acceptance() {
    for mutation in ["source", "native"] {
        let fixture = gh496_fixture();
        rebuild_tantivy_from_db(&fixture.db_path, &fixture.data_dir, 2, None).unwrap();
        gh496_assert_completed_artifact_pair(&fixture, 2, 4, 4);
        let before = load_lexical_rebuild_state(&fixture.index_path)
            .unwrap()
            .unwrap();
        let checkpoint_bytes = fs::read(lexical_rebuild_state_path(&fixture.index_path)).unwrap();
        let mut documents = gh496_documents(&fixture.db_path);
        documents[0].content = "growthproof changednativeduringadmission".into();

        let mut unchanged_admissions = 0;
        let unchanged = lexical_resume::revalidate_completed_with_observer(
            &fixture.db_path,
            &fixture.index_path,
            before.clone(),
            None,
            None,
            |event| {
                match event {
                    lexical_resume::Event::BeforePublication => unchanged_admissions += 1,
                    _ => panic!("unchanged completion must use the shortcut without a source scan"),
                }
                Ok(())
            },
        )
        .unwrap()
        .expect("unchanged completed evidence admits the shortcut");
        assert_eq!(unchanged_admissions, 1);
        assert!(!unchanged.exact_checkpoint_persisted);
        assert!(unchanged.equivalence.is_none());

        let mut admission_callbacks = 0;
        let mut observed_messages = 0;
        let error = lexical_resume::revalidate_completed_with_observer(
            &fixture.db_path,
            &fixture.index_path,
            before.clone(),
            None,
            None,
            |event| {
                match event {
                    lexical_resume::Event::CanonicalMessage { .. } => observed_messages += 1,
                    lexical_resume::Event::CommittedBatch { .. } => {
                        panic!("completed admission must not write native documents")
                    }
                    lexical_resume::Event::BeforeCandidateAdmission
                    | lexical_resume::Event::CandidateReleased => {}
                    lexical_resume::Event::BeforePublication => {
                        admission_callbacks += 1;
                        if mutation == "source" {
                            let writer = FrankenStorage::open(&fixture.db_path)?;
                            writer.raw().execute(&format!(
                                "UPDATE messages SET content = 'growthproof changedsourceduringadmission' \
                                 WHERE conversation_id = {} AND idx = 0",
                                fixture.first_conversation_id,
                            ))?;
                            writer.close_without_checkpoint()?;
                        } else {
                            let mut writer = TantivyIndex::open_or_create(&fixture.index_path)?;
                            writer.upsert_prebuilt_documents_slice(&documents[..1])?;
                            writer.commit()?;
                            assert_eq!(writer.doc_count()?, 4);
                        }
                    }
                }
                Ok(())
            },
        )
        .expect_err("a change after initial admission must invalidate the shortcut");
        assert_eq!(admission_callbacks, 1);
        assert_eq!(observed_messages, 0, "the fast path must be exercised");
        if mutation == "source" {
            assert!(error.is::<lexical_resume::SourceChanged>(), "{error:#}");
        } else {
            assert!(
                format!("{error:#}")
                    .contains("native lexical generation changed during completed admission"),
                "{error:#}"
            );
        }
        assert_eq!(
            fs::read(lexical_rebuild_state_path(&fixture.index_path)).unwrap(),
            checkpoint_bytes
        );
        assert_eq!(
            load_lexical_rebuild_state(&fixture.index_path)
                .unwrap()
                .unwrap(),
            before
        );
        assert!(!published_lexical_index_validated_for_current_data(
            &fixture.index_path,
            &fixture.db_path
        ));
    }
}
