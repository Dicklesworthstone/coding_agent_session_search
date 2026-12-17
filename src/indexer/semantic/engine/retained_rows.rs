//! Canonical replay records membership in the compact candidate by physical row.
//! Compaction can renumber rows, but preserves native document order. A framed
//! digest of the retained subsequence therefore verifies the result after edits
//! without keeping every retained document string.

use super::*;

#[derive(Default)]
pub(in crate::indexer::semantic) struct RetainedRows {
    words: Vec<u64>,
    pub(in crate::indexer::semantic) count: usize,
}

impl RetainedRows {
    pub(in crate::indexer::semantic) fn insert(&mut self, row: usize) -> bool {
        let word = row / 64;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let bit = 1 << (row % 64);
        if self.words[word] & bit != 0 {
            return false;
        }
        self.words[word] |= bit;
        self.count += 1;
        true
    }

    pub(in crate::indexer::semantic) fn contains(&self, row: usize) -> bool {
        self.words
            .get(row / 64)
            .is_some_and(|word| word & (1 << (row % 64)) != 0)
    }

    pub(super) fn documents(
        self,
        candidate: &reuse_ids::CandidateIds<'_>,
        selected: HashSet<String>,
        mut check_cancelled: impl FnMut() -> Result<()>,
    ) -> Result<ReconcileDocuments> {
        let mut digest = blake3::Hasher::new();
        for row in 0..candidate.len() {
            check_cancelled()?;
            if self.contains(row) {
                hash_id(&mut digest, candidate.id(row)?);
            }
        }
        Ok(ReconcileDocuments {
            rows: self,
            selected,
            retained_digest: digest.finalize(),
        })
    }
}

fn hash_id(digest: &mut blake3::Hasher, id: &str) {
    digest.update(&(id.len() as u64).to_le_bytes());
    digest.update(id.as_bytes());
}

pub(super) struct ReconcileDocuments {
    rows: RetainedRows,
    selected: HashSet<String>,
    retained_digest: blake3::Hash,
}

pub(super) trait SnapshotDocuments {
    fn len(&self) -> usize;
    fn replacement(&self, id: &str) -> Option<&str>;
    fn retains(&self, index: &FsVectorIndex, row: usize) -> Result<bool>;
    fn verify(self, index: &FsVectorIndex) -> Result<()>;
}

impl SnapshotDocuments for ReconcileDocuments {
    fn len(&self) -> usize {
        self.rows.count + self.selected.len()
    }

    fn replacement(&self, id: &str) -> Option<&str> {
        self.selected.get(id).map(String::as_str)
    }

    fn retains(&self, _index: &FsVectorIndex, row: usize) -> Result<bool> {
        Ok(self.rows.contains(row))
    }

    fn verify(mut self, index: &FsVectorIndex) -> Result<()> {
        ensure!(
            index.record_count() == self.len(),
            "semantic publication document count differs from the validated candidate"
        );
        let mut digest = blake3::Hasher::new();
        visit_compact_semantic_vectors(index, |id| {
            if !self.selected.remove(id) {
                hash_id(&mut digest, id);
            }
            Ok(())
        })?;
        ensure!(
            self.selected.is_empty() && digest.finalize() == self.retained_digest,
            "semantic publication differs from the canonical replay"
        );
        Ok(())
    }
}

// The eager reconciliation fixtures can supply their full canonical expectation.
#[cfg(test)]
impl SnapshotDocuments for HashSet<String> {
    fn len(&self) -> usize {
        HashSet::len(self)
    }

    fn replacement(&self, id: &str) -> Option<&str> {
        self.get(id).map(String::as_str)
    }

    fn retains(&self, index: &FsVectorIndex, row: usize) -> Result<bool> {
        Ok(self.contains(index.doc_id_at(row)?))
    }

    fn verify(self, index: &FsVectorIndex) -> Result<()> {
        verify_semantic_index_ids(index, self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const RECONCILE_ROWS: usize = 1_105;
    const RETAINED: [usize; 10] = [0, 62, 63, 64, 65, 127, 128, 1_023, 1_024, 1_104];

    struct ReconcileFixture {
        source: PathBuf,
        ordered_ids: Vec<String>,
        retained_vectors: BTreeMap<String, Vec<u32>>,
    }

    fn vector_bits(index: &FsVectorIndex) -> Result<BTreeMap<String, Vec<u32>>> {
        let mut vectors = BTreeMap::new();
        for row in 0..index.record_count() {
            ensure!(!index.is_deleted(row), "unexpected fixture tombstone");
            let id = index.doc_id_at(row)?.to_owned();
            let bits = index
                .vector_at_f32(row)?
                .into_iter()
                .map(f32::to_bits)
                .collect();
            ensure!(vectors.insert(id, bits).is_none(), "duplicate fixture ID");
        }
        Ok(vectors)
    }

    fn reconcile_fixture(root: &Path, indexer: &SemanticIndexer) -> Result<ReconcileFixture> {
        let inputs = (0..RECONCILE_ROWS)
            .map(|row| {
                EmbeddingInput::new(
                    row as u64 + 1,
                    format!("retained vector fixture message {row}"),
                )
            })
            .collect::<Vec<_>>();
        let source = root.join("source.fsvi");
        let index =
            indexer.build_and_save_index_at_path(indexer.embed_messages(&inputs)?, &source)?;
        assert_eq!(index.record_count(), RECONCILE_ROWS);
        let ordered_ids = (0..index.record_count())
            .map(|row| index.doc_id_at(row).map(str::to_owned))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let retained_vectors = vector_bits(&index)?
            .into_iter()
            .filter(|(id, _)| RETAINED.iter().any(|&row| ordered_ids[row] == *id))
            .collect();
        drop(index);

        // Capture row membership only after pre-existing tombstones are on
        // disk. These rows must not shift the live rows on either side of a
        // bitset word or the stale-ID deletion page boundary.
        let mut writer = FsVectorIndex::open_writer(&source)?;
        let tombstones = [1, 66, 126, 1_022, 1_103].map(|row| ordered_ids[row].as_str());
        assert_eq!(writer.soft_delete_batch(&tombstones)?, tombstones.len());
        assert_eq!(writer.record_count(), RECONCILE_ROWS);
        assert_eq!(writer.wal_record_count(), 0);
        drop(writer);
        Ok(ReconcileFixture {
            source,
            ordered_ids,
            retained_vectors,
        })
    }

    fn retained_snapshot(
        root: &Path,
        fixture: &ReconcileFixture,
        selected: HashSet<String>,
    ) -> Result<(tempfile::TempDir, ReconcileDocuments)> {
        let directory = tempfile::Builder::new()
            .prefix(".retained-rows-test-")
            .tempdir_in(root)?;
        let path = directory.path().join("candidate.fsvi");
        fs::copy(&fixture.source, &path)?;
        let index = FsVectorIndex::open_read_only(&path)?;
        let candidate = reuse_ids::CandidateIds::new(&index, || Ok(()))?;
        let mut rows = RetainedRows::default();
        for row in RETAINED {
            assert_eq!(candidate.id(row)?, fixture.ordered_ids[row]);
            assert_eq!(candidate.row(&fixture.ordered_ids[row])?, Some(row));
            assert!(rows.insert(row));
        }
        let documents = rows.documents(&candidate, selected, || Ok(()))?;
        drop(index);
        Ok((directory, documents))
    }

    fn index_with_ids(path: &Path, ids: &[String]) -> Result<FsVectorIndex> {
        let mut writer = FsVectorIndex::create_with_revision(
            path,
            "retention-fixture",
            "v1",
            2,
            FsQuantization::F16,
        )?;
        for id in ids {
            writer.write_record(id, &[1.0, 0.0])?;
        }
        writer.finish()?;
        Ok(FsVectorIndex::open_read_only(path)?)
    }

    #[test]
    fn retained_rows_verify_mixed_delta_across_word_boundaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ids = (0..133).map(|n| format!("old-{n}")).collect::<Vec<_>>();
        let index = index_with_ids(&temp.path().join("before.fsvi"), &ids)?;
        let candidate = reuse_ids::CandidateIds::new(&index, || Ok(()))?;
        let retained = [0, 62, 63, 64, 65, 127, 128, 132];
        let selected = HashSet::from(["fresh-A".to_owned(), "fresh-B".to_owned()]);
        let documents = || -> Result<ReconcileDocuments> {
            let mut rows = RetainedRows::default();
            for &row in &retained {
                assert!(rows.insert(row));
                assert!(!rows.insert(row));
                assert!(rows.contains(row));
            }
            assert_eq!(rows.count, retained.len());
            assert!(!rows.contains(66));
            assert!(!rows.contains(500));
            rows.documents(&candidate, selected.clone(), || Ok(()))
        };
        let mut expected = retained
            .into_iter()
            .map(|row| candidate.id(row).map(str::to_owned))
            .collect::<Result<Vec<_>>>()?;
        expected.extend(selected.iter().cloned());
        let correct = index_with_ids(&temp.path().join("correct.fsvi"), &expected)?;
        documents()?.verify(&correct)?;

        // Same physical count and both selected IDs, but a stale vector
        // silently took the place of a retained one during publication.
        expected[0] = candidate.id(1)?.to_owned();
        let wrong = index_with_ids(&temp.path().join("wrong.fsvi"), &expected)?;
        assert!(documents()?.verify(&wrong).is_err());
        Ok(())
    }

    #[test]
    fn retained_rows_reconcile_compacts_edits_and_preserves_reused_vector_bits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        let fixture = reconcile_fixture(root.path(), &indexer)?;
        let source_before = fs::read(&fixture.source)?;
        let generation_before = FsVectorIndex::peek_compaction_gen(&fixture.source)?;
        let edited = crate::search::vector_index::parse_semantic_doc_id(&fixture.ordered_ids[2])
            .context("fixture edited message identity")?;
        let replacements = indexer.embed_messages(&[
            EmbeddingInput::new(
                edited.message_id,
                "edited canonical passage replaces the old one",
            ),
            EmbeddingInput::new(RECONCILE_ROWS as u64 + 1, "new canonical passage"),
        ])?;
        let selected = replacements
            .iter()
            .map(semantic_doc_id_for_embedded)
            .collect();
        let reference = indexer.build_and_save_index_at_path(
            replacements.clone(),
            &root.path().join("replacement-reference.fsvi"),
        )?;
        let mut expected = fixture.retained_vectors.clone();
        expected.extend(vector_bits(&reference)?);
        drop(reference);
        assert_eq!(expected.len(), RETAINED.len() + 2);
        assert!(!expected.contains_key(&fixture.ordered_ids[2]));
        assert!(!expected.contains_key(&fixture.ordered_ids[3]));

        let (directory, documents) = retained_snapshot(root.path(), &fixture, selected)?;
        let output_path = root.path().join("compacted.fsvi");
        let output = indexer.reconcile_in_private_directory(
            replacements,
            &output_path,
            documents,
            || Ok(directory),
        )?;
        assert_eq!(output.record_count(), expected.len());
        assert_eq!(output.wal_record_count(), 0);
        assert_eq!(output.tombstone_count(), 0);
        assert_eq!(vector_bits(&output)?, expected);
        assert_ne!(
            FsVectorIndex::peek_compaction_gen(&output_path)?,
            generation_before,
            "replacement WAL must have been compacted into the main file"
        );
        assert_eq!(fs::read(&fixture.source)?, source_before);
        Ok(())
    }

    #[test]
    fn retained_rows_reconcile_vacuums_without_embedding_reused_vectors() -> Result<()> {
        let root = tempfile::tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        let fixture = reconcile_fixture(root.path(), &indexer)?;
        let source_before = fs::read(&fixture.source)?;
        let generation_before = FsVectorIndex::peek_compaction_gen(&fixture.source)?;
        let (directory, documents) = retained_snapshot(root.path(), &fixture, HashSet::new())?;
        let output_path = root.path().join("vacuumed.fsvi");
        let output =
            indexer.reconcile_in_private_directory(Vec::new(), &output_path, documents, || {
                Ok(directory)
            })?;
        assert_eq!(output.record_count(), RETAINED.len());
        assert_eq!(output.wal_record_count(), 0);
        assert_eq!(output.tombstone_count(), 0);
        assert_eq!(vector_bits(&output)?, fixture.retained_vectors);
        assert_eq!(
            FsVectorIndex::peek_compaction_gen(&output_path)?,
            generation_before,
            "a zero-delta reconciliation must vacuum without adding a WAL generation"
        );
        assert_eq!(fs::read(&fixture.source)?, source_before);
        Ok(())
    }
}
