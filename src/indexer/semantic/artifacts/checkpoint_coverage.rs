//! Cardinality admission for recovery, not canonical-content validation.
//!
//! A replayed WAL can replace a still-live main row after interruption between
//! log durability and tombstoning. Those are two physical records but only one
//! document. Neither that overlap nor duplicate legacy main IDs may stand in
//! for another acknowledged document when retiring fallback copies.

use anyhow::{Context, Result, ensure};
use frankensearch::core::fnv1a_hash;
use frankensearch::index::VectorIndex;
use std::collections::HashSet;

pub(super) fn require_distinct_live(index: &VectorIndex, required: u64) -> Result<()> {
    if required == 0 {
        return Ok(());
    }
    // The native main table is ordered by (document hash, exact ID), so equal
    // live IDs are adjacent even with intervening tombstones. Count that stream
    // with one previous key instead of allocating a set for the entire archive
    // before bounded backfill can begin (GH #565). Only WAL identities need a
    // set: they may overlap main rows that were not tombstoned before a crash.
    // Both borrowed sources stay owned by the reader under the artifact lease.
    let mut wal_ids = HashSet::new();
    let mut distinct = 0u64;
    for (id, _) in index.wal_records() {
        if wal_ids.len() == wal_ids.capacity() {
            wal_ids
                .try_reserve(1)
                .context("cannot count checkpoint WAL identities; retaining fallback artifacts")?;
        }
        if wal_ids.insert(id) {
            distinct = distinct
                .checked_add(1)
                .context("checkpoint identity count overflow; retaining fallback artifacts")?;
            if distinct >= required {
                return Ok(());
            }
        }
    }
    let mut previous = None;
    for row in 0..index.record_count() {
        if index.is_deleted(row) {
            continue;
        }
        let id = index
            .doc_id_at(row)
            .context("cannot read checkpoint identity; retaining fallback artifacts")?;
        let key = (fnv1a_hash(id.as_bytes()), id);
        // An unordered file cannot use adjacency as evidence of uniqueness.
        // Refuse reclamation rather than counting repeated nonadjacent IDs.
        // Stop only once the prefix supplies the full acknowledged count.
        ensure!(
            previous.is_none_or(|prior| prior <= key),
            "checkpoint identities are not in native document order; retaining fallback artifacts"
        );
        if previous != Some(key) && !wal_ids.contains(id) {
            distinct = distinct
                .checked_add(1)
                .context("checkpoint identity count overflow; retaining fallback artifacts")?;
            if distinct >= required {
                return Ok(());
            }
        }
        previous = Some(key);
    }
    ensure!(
        distinct >= required,
        "resumable semantic checkpoint has only {distinct} distinct live documents, below its recorded {required}; retaining fallback artifacts"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use frankensearch::index::{Quantization, wal_path_for};
    use std::fs;
    use std::path::Path;

    fn write_main(path: &Path, ids: &[&str]) -> Result<()> {
        let mut writer = VectorIndex::create_with_revision(
            path,
            "checkpoint-cardinality",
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
    fn gh565_checkpoint_cardinality_matches_exact_main_wal_union() -> Result<()> {
        for delete_duplicate in [false, true] {
            for overlap in [false, true] {
                for updates in [
                    Vec::new(),
                    vec!["alpha"],
                    vec!["beta", "new", "alpha", "new"],
                ] {
                    let directory = tempfile::tempdir()?;
                    let path = directory.path().join("candidate.fsvi");
                    write_main(&path, &["alpha", "beta", "beta", "γ"])?;
                    let mut writer = VectorIndex::open_writer(&path)?;
                    if delete_duplicate {
                        assert_eq!(writer.soft_delete_batch(&["beta"])?, 2);
                    }
                    drop(writer);
                    let original_main = fs::read(&path)?;
                    let mut writer = VectorIndex::open_writer(&path)?;
                    for id in &updates {
                        writer.append(id, &[0.0, 1.0])?;
                    }
                    drop(writer);
                    if overlap {
                        // A real durable WAL with the fixture's pre-tombstone
                        // main image models interruption between those writes.
                        fs::write(&path, original_main)?;
                    }
                    let reader = VectorIndex::open_read_only(&path)?;
                    let mut expected = HashSet::new();
                    for row in 0..reader.record_count() {
                        if !reader.is_deleted(row) {
                            expected.insert(reader.doc_id_at(row)?.to_owned());
                        }
                    }
                    expected.extend(reader.wal_records().map(|(id, _)| id.to_owned()));
                    let main_before = fs::read(&path)?;
                    let wal_path = wal_path_for(&path);
                    let wal_before = wal_path
                        .is_file()
                        .then(|| fs::read(&wal_path))
                        .transpose()?;
                    for required in 0..=(reader.record_count() + reader.wal_record_count() + 1) {
                        assert_eq!(
                            require_distinct_live(&reader, required as u64).is_ok(),
                            required <= expected.len(),
                            "deleted={delete_duplicate}, overlap={overlap}, updates={updates:?}, required={required}"
                        );
                    }
                    assert_eq!(fs::read(&path)?, main_before);
                    assert_eq!(
                        wal_path
                            .is_file()
                            .then(|| fs::read(&wal_path))
                            .transpose()?,
                        wal_before,
                        "admission must not repair the retained main/WAL pair"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn gh565_compact_checkpoint_counts_large_duplicate_runs() -> Result<()> {
        const DISTINCT: usize = 32_768;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("large.fsvi");
        let mut writer = VectorIndex::create_with_revision(
            &path,
            "checkpoint-cardinality",
            "v1",
            2,
            Quantization::F16,
        )?;
        for number in 0..DISTINCT {
            let id = format!("canonical-document-{number:05}");
            for _ in 0..3 {
                writer.write_record(&id, &[1.0, 0.0])?;
            }
        }
        writer.finish()?;
        let reader = VectorIndex::open_read_only(&path)?;
        assert_eq!(reader.wal_record_count(), 0);
        assert_eq!(reader.record_count(), 3 * DISTINCT);
        require_distinct_live(&reader, 1)?;
        require_distinct_live(&reader, DISTINCT as u64)?;
        let error = require_distinct_live(&reader, DISTINCT as u64 + 1).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("{DISTINCT} distinct live documents")),
            "{error:#}"
        );
        Ok(())
    }
}
