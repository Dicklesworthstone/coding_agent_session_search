//! Canonical replay records membership in the compact candidate by physical row.
//! Compaction can renumber rows, but preserves native document order. A framed
//! digest of the retained subsequence therefore verifies the result after edits
//! without keeping every retained document string.

use super::*;

#[derive(Default)]
pub(super) struct RetainedRows {
    words: Vec<u64>,
    pub(super) count: usize,
}

impl RetainedRows {
    pub(super) fn insert(&mut self, row: usize) -> bool {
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

    pub(super) fn contains(&self, row: usize) -> bool {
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
}
