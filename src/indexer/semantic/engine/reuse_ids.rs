//! Resolve reusable identities against the private FSVI snapshot's own record
//! table. The table is sorted by (document hash, document ID), so validation
//! and duplicate detection need only the previous key, even for a large tier.

use super::{FsVectorIndex, Result};
use anyhow::ensure;
use frankensearch::core::fnv1a_hash;

pub(in crate::indexer::semantic) struct CandidateIds<'a> {
    index: &'a FsVectorIndex,
}

impl<'a> CandidateIds<'a> {
    pub(in crate::indexer::semantic) fn new(
        index: &'a FsVectorIndex,
        mut check_cancelled: impl FnMut() -> Result<()>,
    ) -> Result<Self> {
        ensure!(
            index.wal_record_count() == 0,
            "semantic backfill candidate must be compacted before identity lookup"
        );
        let mut previous = None;
        let mut has_live_row = false;
        for row in 0..index.record_count() {
            check_cancelled()?;
            let id = index.doc_id_at(row)?;
            let key = (fnv1a_hash(id.as_bytes()), id);
            if previous != Some(key) {
                ensure!(
                    previous.is_none_or(|prior| prior < key),
                    "semantic backfill candidate is not in native document order"
                );
                previous = Some(key);
                has_live_row = false;
            }
            if !index.is_deleted(row) {
                ensure!(
                    !has_live_row,
                    "semantic backfill candidate contains duplicate document {id}"
                );
                has_live_row = true;
            }
        }
        check_cancelled()?;
        Ok(Self { index })
    }

    pub(in crate::indexer::semantic) fn len(&self) -> usize {
        self.index.record_count()
    }

    pub(in crate::indexer::semantic) fn id(&self, row: usize) -> Result<&str> {
        Ok(self.index.doc_id_at(row)?)
    }

    pub(in crate::indexer::semantic) fn row(&self, id: &str) -> Result<Option<usize>> {
        let hash = fnv1a_hash(id.as_bytes());
        let Some(first) = self.index.find_index_by_doc_hash(hash) else {
            return Ok(None);
        };
        // The native lookup returns the first live row for the hash. Another
        // document in the same hash bucket can only match by exact ID.
        for row in first..self.len() {
            let candidate = self.id(row)?;
            if candidate == id {
                if !self.index.is_deleted(row) {
                    return Ok(Some(row));
                }
            } else if fnv1a_hash(candidate.as_bytes()) != hash || candidate > id {
                break;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frankensearch::index::Quantization;
    use std::path::Path;

    fn write_rows(path: &Path, ids: &[&str]) -> Result<()> {
        let mut writer = FsVectorIndex::create_with_revision(
            path,
            "lookup-fixture",
            "v1",
            2,
            Quantization::F16,
        )?;
        for id in ids {
            writer.write_record(id, &[1.0, 0.0])?;
        }
        writer.finish()?;
        Ok(())
    }

    #[test]
    fn exact_identity_lookup_respects_live_rows_and_cancellation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("reuse.fsvi");
        write_rows(&path, &["changed", "gone", "gone", "α", "preserved"])?;
        let mut writer = FsVectorIndex::open_writer(&path)?;
        assert_eq!(writer.soft_delete_batch(&["gone"])?, 2);
        drop(writer);

        let index = FsVectorIndex::open_read_only(&path)?;
        let ids = CandidateIds::new(&index, || Ok(()))?;
        assert_eq!(ids.len(), 5);
        for row in 0..ids.len() {
            let id = ids.id(row)?;
            assert_eq!(ids.row(id)?, (!index.is_deleted(row)).then_some(row));
        }
        assert_eq!(ids.row("missing")?, None);

        let mut visited = 0;
        let cancelled = CandidateIds::new(&index, || {
            visited += 1;
            ensure!(visited < 3, "cancelled");
            Ok(())
        });
        assert_eq!(
            cancelled.err().map(|e| e.to_string()).as_deref(),
            Some("cancelled")
        );
        Ok(())
    }

    #[test]
    fn duplicate_live_identity_is_rejected_before_reuse() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("duplicates.fsvi");
        write_rows(&path, &["duplicate", "other", "duplicate"])?;
        let index = FsVectorIndex::open_read_only(&path)?;
        let result = CandidateIds::new(&index, || Ok(()));
        assert!(
            result
                .err()
                .is_some_and(|error| error.to_string().contains("duplicate document duplicate"))
        );
        Ok(())
    }
}
