use super::*;
use std::collections::BTreeMap;
use std::io::ErrorKind;

fn interrupted() -> anyhow::Error {
    std::io::Error::new(ErrorKind::Interrupted, "cancelled canonical fixture").into()
}

fn assert_interrupted(error: &anyhow::Error) {
    assert_eq!(
        error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
        Some(ErrorKind::Interrupted),
        "{error:#}"
    );
}

fn id(row: &EmbeddedMessage) -> String {
    SemanticDocId {
        message_id: row.message_id,
        chunk_idx: row.chunk_idx,
        agent_id: row.agent_id,
        workspace_id: row.workspace_id,
        source_id: row.source_id,
        role: row.role,
        created_at_ms: row.created_at_ms,
        content_hash: Some(row.content_hash),
    }
    .to_doc_id_string()
}

fn bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn vectors(index: &VectorIndex) -> Result<BTreeMap<String, Vec<u32>>> {
    assert_eq!(index.wal_record_count(), 0);
    let mut values = BTreeMap::new();
    for row in 0..index.record_count() {
        assert!(!index.is_deleted(row));
        assert!(
            values
                .insert(
                    index.doc_id_at(row)?.to_owned(),
                    index
                        .vector_at_f32(row)?
                        .into_iter()
                        .map(f32::to_bits)
                        .collect(),
                )
                .is_none()
        );
    }
    Ok(values)
}

const MERGED: std::ops::Range<usize> = 6..10;

struct Fixture {
    root: tempfile::TempDir,
    path: PathBuf,
    before: Option<Vec<u8>>,
    wal_before: Option<Vec<u8>>,
    replacements: Vec<EmbeddedMessage>,
    current: HashSet<String>,
    expected: Vec<EmbeddedMessage>,
}

impl Fixture {
    // 0: first build, 1: full replacement, 2: delta, 3: WAL delta,
    // 4: unchanged (including opaque recovery protection), 5: delete all.
    // From MERGED on, a change small enough to be merged into a copy.
    fn new(indexer: &SemanticIndexer, scenario: usize) -> Result<Self> {
        if MERGED.contains(&scenario) {
            return Self::merged(indexer, scenario);
        }
        let root = tempfile::tempdir()?;
        let path = vector_index_path(root.path(), indexer.embedder_id());
        let original = indexer.embed_messages(&[
            EmbeddingInput::new(1, "compiler original message"),
            EmbeddingInput::new(2, "network retained message"),
            EmbeddingInput::new(3, "deleted third message"),
        ])?;
        let new = indexer.embed_messages(&[
            EmbeddingInput::new(1, "edited compiler replacement"),
            EmbeddingInput::new(90, "new checkpoint message"),
        ])?;
        if scenario != 0 {
            drop(indexer.build_and_save_index(original.clone(), root.path())?);
        }
        let (replacements, expected) = match scenario {
            0 | 1 => (new.clone(), new),
            2 => (
                new.clone(),
                vec![new[0].clone(), original[1].clone(), new[1].clone()],
            ),
            3 => {
                let mut writer = VectorIndex::open_writer(&path)?;
                let mut pending = original[1].clone();
                for value in &mut pending.embedding {
                    *value = -*value;
                }
                writer.append_batch(&[(id(&pending), pending.embedding.clone())])?;
                assert_eq!(writer.wal_record_count(), 1);
                drop(writer);
                (new.clone(), vec![new[0].clone(), pending, new[1].clone()])
            }
            4 => {
                fs::write(
                    path.with_extension("fsvi.fec"),
                    b"untouched recovery fixture",
                )?;
                (Vec::new(), original)
            }
            5 => (Vec::new(), Vec::new()),
            _ => unreachable!(),
        };
        Ok(Self {
            before: bytes(&path)?,
            wal_before: bytes(&wal_path_for(&path))?,
            current: expected.iter().map(id).collect(),
            root,
            path,
            replacements,
            expected,
        })
    }

    // 6: one edit, one new and one deleted row among 40, 7: the same with two
    // rows in the WAL, one of them deleted, 8: only a deletion, 9: only a WAL.
    fn merged(indexer: &SemanticIndexer, scenario: usize) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = vector_index_path(root.path(), indexer.embedder_id());
        let texts: Vec<_> = (1..=40).map(|n| format!("retained message {n}")).collect();
        let inputs: Vec<_> = texts
            .iter()
            .zip(1..)
            .map(|(text, n)| EmbeddingInput::new(n, text))
            .collect();
        let mut expected = indexer.embed_messages(&inputs)?;
        drop(indexer.build_and_save_index(expected.clone(), root.path())?);
        if matches!(scenario, 7 | 9) {
            for row in &mut expected[10..12] {
                for value in &mut row.embedding {
                    *value = -*value;
                }
            }
            let pending: Vec<_> = expected[10..12]
                .iter()
                .map(|row| (id(row), row.embedding.clone()))
                .collect();
            let mut writer = VectorIndex::open_writer(&path)?;
            writer.append_batch(&pending)?;
            assert_eq!(writer.wal_record_count(), 2);
        }
        let mut replacements = Vec::new();
        if matches!(scenario, 6 | 7) {
            replacements = indexer.embed_messages(&[
                EmbeddingInput::new(3, "edited message 3"),
                EmbeddingInput::new(90, "new message"),
            ])?;
            expected[2] = replacements[0].clone();
            expected.push(replacements[1].clone());
        }
        if scenario != 9 {
            // Row 11 of the WAL scenario, so that its log entry is obsolete too.
            expected.remove(11);
        }
        Ok(Self {
            before: bytes(&path)?,
            wal_before: bytes(&wal_path_for(&path))?,
            current: expected.iter().map(id).collect(),
            root,
            path,
            replacements,
            expected,
        })
    }

    fn assert_preserved(&self) -> Result<()> {
        assert_eq!(bytes(&self.path)?, self.before);
        assert_eq!(bytes(&wal_path_for(&self.path))?, self.wal_before);
        if let Some(parent) = self.path.parent().filter(|parent| parent.exists()) {
            for entry in fs::read_dir(parent)? {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                assert!(
                    !name.starts_with(".semantic-reconcile-")
                        && !name.starts_with(".backfill-reuse-"),
                    "cancelled reconciliation left scratch: {name}"
                );
            }
        }
        Ok(())
    }

    fn run(
        &self,
        indexer: &SemanticIndexer,
        check: impl FnMut() -> Result<()>,
    ) -> Result<VectorIndex> {
        run(
            indexer,
            self.replacements.clone(),
            self.root.path(),
            TierKind::Fast,
            "canonical-cancellation-fixture",
            &self.current,
            check,
        )
    }

    fn run_streamed(
        &self,
        indexer: &SemanticIndexer,
        check: impl FnMut() -> Result<()>,
    ) -> Result<VectorIndex> {
        indexer.reconcile_index_with_producer_and_cancel(
            self.root.path(),
            CanonicalReconciliationPlan {
                tier: TierKind::Fast,
                db_fingerprint: "canonical-streaming-fixture",
                current_doc_ids: &self.current,
                replacement_count: self.replacements.len(),
            },
            |emit| {
                for replacement in &self.replacements {
                    emit(replacement.clone())?;
                }
                Ok(())
            },
            check,
        )
    }
}

#[test]
fn every_canonical_cancellation_boundary_preserves_main_wal_and_readers() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in 0..MERGED.end {
        let control = Fixture::new(&indexer, scenario)?;
        let mut probes = 0usize;
        let output = control.run(&indexer, || {
            probes += 1;
            Ok(())
        })?;
        let oracle_root = tempfile::tempdir()?;
        let oracle_path = oracle_root.path().join("reference.fsvi");
        let mut oracle = VectorIndex::create_with_revision(
            &oracle_path,
            indexer.embedder_id(),
            expected_vector_space_revision(indexer.embedder_id()).unwrap(),
            indexer.embedder_dimension(),
            Quantization::F16,
        )?;
        if MERGED.contains(&scenario) {
            oracle = oracle.with_generation(VectorIndex::peek_compaction_gen(&control.path)?);
        }
        for row in &control.expected {
            oracle.write_record(&id(row), &row.embedding)?;
        }
        oracle.finish()?;
        assert_eq!(
            vectors(&output)?,
            vectors(&VectorIndex::open_read_only(&oracle_path)?)?
        );
        if MERGED.contains(&scenario) {
            // Unchanged, edited, logged and new rows: the merge leaves the very
            // bytes that the writer leaves when it is handed every row.
            drop(output);
            assert_eq!(fs::read(&control.path)?, fs::read(&oracle_path)?);
            assert!(!wal_path_for(&control.path).exists());
        }
        assert!(probes >= 4);
        for fail_at in 1..=probes {
            let fixture = Fixture::new(&indexer, scenario)?;
            let retained = if fixture.before.is_some() {
                Some(VectorIndex::open_read_only(&fixture.path)?)
            } else {
                None
            };
            let mut observed = 0usize;
            let error = fixture
                .run(&indexer, || {
                    observed += 1;
                    if observed == fail_at {
                        Err(interrupted())
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err();
            assert_interrupted(&error);
            assert_eq!(observed, fail_at);
            fixture.assert_preserved()?;
            if let Some(retained) = retained {
                let fresh = VectorIndex::open_read_only(&fixture.path)?;
                assert_eq!(fresh.record_count(), retained.record_count());
                assert_eq!(fresh.wal_record_count(), retained.wal_record_count());
            }
            if scenario == 4 {
                assert_eq!(
                    fs::read(fixture.path.with_extension("fsvi.fec"))?,
                    b"untouched recovery fixture"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn cancellation_after_native_finish_does_not_install_complete_candidate() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in [0, 1, 2, 3, 5].into_iter().chain(MERGED) {
        let fixture = Fixture::new(&indexer, scenario)?;
        let mut observed_candidate = false;
        let error = fixture
            .run(&indexer, || {
                let parent = fixture.path.parent().unwrap();
                if parent.exists() {
                    for entry in fs::read_dir(parent)? {
                        let entry = entry?;
                        if entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".backfill-reuse-")
                            && entry.path().join("candidate.fsvi").exists()
                        {
                            // Observe a real finished candidate in the leased
                            // namespace, not a callback ordinal or retired name.
                            let candidate =
                                VectorIndex::open_read_only(&entry.path().join("candidate.fsvi"))?;
                            assert_eq!(candidate.wal_record_count(), 0);
                            assert_eq!(candidate.record_count(), fixture.current.len());
                            let mut observed = HashSet::new();
                            for row in 0..candidate.record_count() {
                                assert!(!candidate.is_deleted(row));
                                assert!(candidate.is_vector_usable(row));
                                assert!(observed.insert(candidate.doc_id_at(row)?.to_owned()));
                            }
                            assert_eq!(observed, fixture.current);
                            drop(candidate);
                            observed_candidate = true;
                            return Err(interrupted());
                        }
                    }
                }
                Ok(())
            })
            .unwrap_err();
        assert_interrupted(&error);
        assert!(observed_candidate, "must cancel after real writer finish");
        fixture.assert_preserved()?;
        // The cancelled operation must release its native handles and artifact
        // lease so a subsequent attempt can publish and reopen the full result.
        let retried = fixture.run(&indexer, || Ok(()))?;
        assert_eq!(retried.record_count(), fixture.current.len());
        let expected = vectors(&retried)?;
        drop(retried);
        assert_eq!(
            vectors(&VectorIndex::open_read_only(&fixture.path)?)?,
            expected
        );
    }
    Ok(())
}

#[test]
fn canonical_success_has_no_post_publication_cancellation_verdict() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in [0, 1, 2, 3, 5].into_iter().chain(MERGED) {
        let fixture = Fixture::new(&indexer, scenario)?;
        let result = fixture.run(&indexer, || {
            if bytes(&fixture.path)? != fixture.before {
                Err(interrupted())
            } else {
                Ok(())
            }
        })?;
        assert_eq!(result.record_count(), fixture.current.len());
        assert_ne!(bytes(&fixture.path)?, fixture.before);
    }
    Ok(())
}

#[test]
fn rejected_canonical_inputs_do_not_reclaim_recovery_artifacts() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for existing in [false, true] {
        for rejection in [
            "dimension",
            "nan",
            "zero",
            "duplicate",
            "foreign",
            "fingerprint",
            "missing",
            "cancelled",
        ] {
            // Incomplete deltas can legitimately reuse an existing generation;
            // only initial publication can reject missing coverage without I/O.
            if existing && rejection == "missing" {
                continue;
            }
            let fixture = Fixture::new(&indexer, usize::from(existing))?;
            let evidence = fixture
                .root
                .path()
                .join("vector_index/.backfill-reuse-Rejected123");
            fs::create_dir_all(&evidence)?;
            let retained = evidence.join("candidate.fsvi");
            fs::write(&retained, b"interrupted recovery evidence")?;
            let mut replacements = fixture.replacements.clone();
            let mut fingerprint = "rejected-input-fixture";
            match rejection {
                "dimension" => {
                    replacements[0].embedding.pop();
                }
                "nan" => replacements[0].embedding[0] = f32::NAN,
                "zero" => replacements[0].embedding.fill(0.0),
                "duplicate" => replacements.push(replacements[0].clone()),
                "foreign" => replacements[0].message_id = u64::MAX,
                "fingerprint" => fingerprint = "  ",
                "missing" => {
                    replacements.pop();
                }
                "cancelled" => {}
                _ => unreachable!(),
            }
            let mut checks = 0;
            let error = run(
                &indexer,
                replacements,
                fixture.root.path(),
                TierKind::Fast,
                fingerprint,
                &fixture.current,
                || {
                    checks += 1;
                    if rejection == "cancelled" && checks == 2 {
                        Err(interrupted())
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
            if rejection == "cancelled" {
                assert_interrupted(&error);
                assert_eq!(checks, 2);
            }
            assert_eq!(bytes(&fixture.path)?, fixture.before, "{rejection}");
            assert_eq!(
                bytes(&wal_path_for(&fixture.path))?,
                fixture.wal_before,
                "{rejection}"
            );
            assert_eq!(
                fs::read(&retained)
                    .with_context(|| format!("{rejection} reclaimed recovery evidence"))?,
                b"interrupted recovery evidence",
                "{rejection}"
            );
            if !existing {
                assert!(
                    !fixture
                        .root
                        .path()
                        .join("semantic-backfill-artifacts.lock")
                        .exists(),
                    "{rejection} created an artifact lease before input admission"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn replacement_handoff_borrows_canonical_keys_and_releases_original_vectors() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    let fixture = Fixture::new(&indexer, 0)?;
    let mut replacements = prepare_replacements(
        &indexer,
        fixture.replacements.clone(),
        &fixture.current,
        &mut || Ok(()),
    )?;
    for (&key, vector) in &replacements {
        assert!(vector.is_some());
        assert!(std::ptr::eq(
            key.as_ptr(),
            fixture.current.get(key).unwrap().as_ptr()
        ));
    }
    let output = fixture.root.path().join("handoff.fsvi");
    let mut writer = VectorIndex::create_with_revision(
        &output,
        indexer.embedder_id(),
        HASH_VECTOR_SPACE_REVISION,
        indexer.embedder_dimension(),
        Quantization::F16,
    )?;
    let mut remaining: HashSet<&str> = fixture.current.iter().map(String::as_str).collect();
    write_replacements(&mut replacements, &mut |id, vector| {
        writer.write_record(id, &vector)?;
        remaining.remove(id);
        Ok(())
    })?;
    assert!(remaining.is_empty());
    assert!(replacements.values().all(Option::is_none));
    assert_eq!(replacements.len(), fixture.current.len());
    assert!(!output.exists(), "writer is still uncommitted");
    writer.finish()?;
    let actual = VectorIndex::open_read_only(&output)?;
    assert_eq!(actual.record_count(), fixture.current.len());
    for row in 0..actual.record_count() {
        assert!(fixture.current.contains(actual.doc_id_at(row)?));
        assert!(actual.is_vector_usable(row));
    }
    Ok(())
}

#[test]
fn cancelled_handoff_never_finishes_a_partial_replacement() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    let fixture = Fixture::new(&indexer, 0)?;
    let mut replacements = prepare_replacements(
        &indexer,
        fixture.replacements.clone(),
        &fixture.current,
        &mut || Ok(()),
    )?;
    let output = fixture.root.path().join("partial.fsvi");
    let mut writer = VectorIndex::create_with_revision(
        &output,
        indexer.embedder_id(),
        HASH_VECTOR_SPACE_REVISION,
        indexer.embedder_dimension(),
        Quantization::F16,
    )?;
    let mut remaining: HashSet<&str> = fixture.current.iter().map(String::as_str).collect();
    let mut probes = 0;
    let error = write_replacements(&mut replacements, &mut |id, vector| {
        probes += 1;
        if probes == 2 {
            Err(interrupted())
        } else {
            writer.write_record(id, &vector)?;
            remaining.remove(id);
            Ok(())
        }
    })
    .unwrap_err();
    assert_interrupted(&error);
    assert_eq!(
        replacements
            .values()
            .filter(|value| value.is_none())
            .count(),
        2
    );
    assert_eq!(remaining.len(), fixture.current.len() - 1);
    drop(writer);
    assert!(!output.exists());
    fixture.assert_preserved()?;
    Ok(())
}

#[test]
fn streamed_reconciliation_matches_eager_for_reuse_wal_deletion_and_noop() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in 1..MERGED.end {
        let eager = Fixture::new(&indexer, scenario)?;
        let expected = vectors(&eager.run(&indexer, || Ok(()))?)?;
        let streamed = Fixture::new(&indexer, scenario)?;
        let mut calls = 0usize;
        let output = indexer.reconcile_index_with_producer_and_cancel(
            streamed.root.path(),
            CanonicalReconciliationPlan {
                tier: TierKind::Fast,
                db_fingerprint: "canonical-streaming-fixture",
                current_doc_ids: &streamed.current,
                replacement_count: streamed.replacements.len(),
            },
            |emit| {
                calls += 1;
                for replacement in &streamed.replacements {
                    assert_eq!(bytes(&streamed.path)?, streamed.before);
                    assert_eq!(bytes(&wal_path_for(&streamed.path))?, streamed.wal_before);
                    emit(replacement.clone())?;
                }
                Ok(())
            },
            || Ok(()),
        )?;
        assert_eq!(
            calls, 1,
            "an empty producer still owns a final source fence"
        );
        assert_eq!(vectors(&output)?, expected, "scenario {scenario}");
        drop(output);
        assert_eq!(
            vectors(&VectorIndex::open_read_only(&streamed.path)?)?,
            expected
        );
        if scenario == 4 {
            assert_eq!(bytes(&streamed.path)?, streamed.before);
            assert_eq!(
                fs::read(streamed.path.with_extension("fsvi.fec"))?,
                b"untouched recovery fixture"
            );
        }
    }
    Ok(())
}

#[test]
fn streamed_rejections_preserve_live_wal_and_unrelated_recovery_scratch() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in [1, 3] {
        for rejection in [
            "dimension",
            "nan",
            "zero",
            "foreign",
            "duplicate",
            "missing",
            "excess",
            "producer_error",
            "ignored_invalid",
            "ignored_duplicate",
            "unplanned",
        ] {
            let fixture = Fixture::new(&indexer, scenario)?;
            let evidence = fixture
                .root
                .path()
                .join("vector_index/.backfill-reuse-Streamed123");
            fs::create_dir_all(&evidence)?;
            let retained = evidence.join("candidate.fsvi");
            fs::write(&retained, b"interrupted recovery evidence")?;
            let mut replacements = fixture.replacements.clone();
            let replacement_count = if rejection == "unplanned" {
                0
            } else {
                replacements.len()
            };
            match rejection {
                "dimension" => {
                    replacements[1].embedding.pop();
                }
                "nan" | "ignored_invalid" => replacements[1].embedding[0] = f32::NAN,
                "zero" => replacements[1].embedding.fill(0.0),
                "foreign" => replacements[1].message_id = u64::MAX,
                "duplicate" | "ignored_duplicate" => replacements[1] = replacements[0].clone(),
                "missing" => {
                    replacements.pop();
                }
                "excess" => replacements.push(replacements[0].clone()),
                "producer_error" | "unplanned" => {}
                _ => unreachable!(),
            }
            let result = indexer.reconcile_index_with_producer_and_cancel(
                fixture.root.path(),
                CanonicalReconciliationPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: "canonical-streaming-fixture",
                    current_doc_ids: &fixture.current,
                    replacement_count,
                },
                |emit| {
                    for replacement in replacements {
                        let result = emit(replacement);
                        if !rejection.starts_with("ignored_") {
                            result?;
                        }
                        if rejection == "producer_error" {
                            anyhow::bail!("source replay failed after its first replacement");
                        }
                    }
                    Ok(())
                },
                || Ok(()),
            );
            assert!(result.is_err(), "accepted {rejection}, scenario {scenario}");
            assert_eq!(bytes(&fixture.path)?, fixture.before, "{rejection}");
            assert_eq!(
                bytes(&wal_path_for(&fixture.path))?,
                fixture.wal_before,
                "{rejection}"
            );
            assert_eq!(fs::read(&retained)?, b"interrupted recovery evidence");
            let scratch_count = fs::read_dir(fixture.path.parent().unwrap())?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?
                .iter()
                .filter(|name| name.to_string_lossy().starts_with(".backfill-reuse-"))
                .count();
            assert_eq!(scratch_count, 1, "a rejected stream left new scratch");
            let retried = fixture.run_streamed(&indexer, || Ok(()))?;
            assert_eq!(retried.record_count(), fixture.current.len());
            assert_eq!(fs::read(&retained)?, b"interrupted recovery evidence");
        }
    }
    Ok(())
}

#[test]
fn every_streamed_cancellation_boundary_preserves_main_wal_and_readers() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in 1..MERGED.end {
        let control = Fixture::new(&indexer, scenario)?;
        let mut probes = 0usize;
        let output = control.run_streamed(&indexer, || {
            probes += 1;
            Ok(())
        })?;
        let expected = vectors(&output)?;
        drop(output);
        for fail_at in 1..=probes {
            let fixture = Fixture::new(&indexer, scenario)?;
            let retained = VectorIndex::open_read_only(&fixture.path)?;
            let mut observed = 0usize;
            let error = fixture
                .run_streamed(&indexer, || {
                    observed += 1;
                    if observed == fail_at {
                        Err(interrupted())
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err();
            assert_interrupted(&error);
            assert_eq!(observed, fail_at);
            fixture.assert_preserved()?;
            assert_eq!(
                VectorIndex::open_read_only(&fixture.path)?.record_count(),
                retained.record_count()
            );
            drop(retained);
            let retried = fixture.run_streamed(&indexer, || Ok(()))?;
            assert_eq!(vectors(&retried)?, expected);
        }
    }
    Ok(())
}

#[test]
fn streaming_checks_cancellation_after_native_finish_and_never_after_install() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in [1, 2, 3, 5].into_iter().chain(MERGED) {
        let fixture = Fixture::new(&indexer, scenario)?;
        let mut finished = false;
        let error = fixture
            .run_streamed(&indexer, || {
                for entry in fs::read_dir(fixture.path.parent().unwrap())? {
                    let entry = entry?;
                    let candidate_path = entry.path().join("candidate.fsvi");
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".backfill-reuse-")
                        && candidate_path.exists()
                    {
                        let candidate = VectorIndex::open_read_only(&candidate_path)?;
                        assert_eq!(candidate.record_count(), fixture.current.len());
                        assert_eq!(candidate.wal_record_count(), 0);
                        finished = true;
                        return Err(interrupted());
                    }
                }
                Ok(())
            })
            .unwrap_err();
        assert_interrupted(&error);
        assert!(finished);
        fixture.assert_preserved()?;
        // Cancellation is checked immediately before installation. Once the
        // native rename commits, the result must remain an acknowledged success.
        let output = fixture.run_streamed(&indexer, || {
            if bytes(&fixture.path)? != fixture.before {
                Err(interrupted())
            } else {
                Ok(())
            }
        })?;
        assert_eq!(output.record_count(), fixture.current.len());
        assert_ne!(bytes(&fixture.path)?, fixture.before);
    }
    Ok(())
}

/// Which way a change is assembled decides whether every vector of the index is
/// held in memory, so the fixtures must cover both, and a large change must not
/// be appended.
#[test]
fn only_a_small_change_is_merged() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    for scenario in (1..6).chain(MERGED) {
        let fixture = Fixture::new(&indexer, scenario)?;
        let source = VectorIndex::open_read_only(&fixture.path)?;
        let changed = fixture.replacements.len() + source.wal_record_count();
        assert_eq!(
            assembly::merges(changed, fixture.current.len()),
            MERGED.contains(&scenario) || matches!(scenario, 4 | 5),
            "scenario {scenario}"
        );
    }
    assert!(assembly::merges(120_071, 16_500_000));
    assert!(assembly::merges(1, 8) && !assembly::merges(1, 7));
    assert!(!assembly::merges(usize::MAX, usize::MAX - 1));
    Ok(())
}

/// A document that is in neither the change nor the source must stop a merge,
/// as it stops a rewrite.
#[test]
fn a_merge_refuses_missing_coverage_and_leaves_the_source_alone() -> Result<()> {
    let indexer = SemanticIndexer::new("hash", None)?;
    let mut fixture = Fixture::new(&indexer, 6)?;
    fixture.current.insert("m|999|0|0|0|0|0|0".to_owned());
    let error = fixture.run(&indexer, || Ok(())).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("lacks vectors for 1 current documents"),
        "{error:#}"
    );
    fixture.assert_preserved()
}
