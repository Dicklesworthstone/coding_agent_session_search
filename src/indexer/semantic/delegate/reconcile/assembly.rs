//! The two ways to assemble a canonical generation. Both write the same file.
//!
//! [`Assembly::Rewrite`] hands every row to the native writer, which holds all
//! of them as `f32` until it finishes. For a few changes to a large index that
//! is far more memory than the changes need (GH #525: over 22 GiB for one
//! conversation among 16.5 million vectors).
//!
//! [`Assembly::Merge`] copies the source file, deletes and appends only what
//! changed, and compacts the copy once. The vectors of unchanged rows go from
//! file to file as they are stored. While it runs, the scratch folder needs
//! room for one more copy of the index.

use super::*;
use frankensearch::index::VectorIndexWriter;
use std::borrow::Cow;

const RETIRED_PER_CALL: usize = 4096;

pub(super) enum Assembly<'a> {
    Rewrite(Box<VectorIndexWriter>),
    Merge(Merge<'a>),
}

pub(super) struct Merge<'a> {
    source: &'a VectorIndex,
    source_path: &'a Path,
    changed: Vec<(String, Vec<f32>)>,
    retired: Vec<&'a str>,
    unchanged_row: Option<usize>,
}

/// Appending holds three copies of a changed vector for a moment, and a rewrite
/// holds one of every vector. Merging up to an eighth stays well below that.
pub(super) fn merges(changed: usize, current: usize) -> bool {
    changed.saturating_mul(8) <= current
}

impl<'a> Assembly<'a> {
    pub(super) fn merge(source: &'a VectorIndex, source_path: &'a Path) -> Self {
        Self::Merge(Merge {
            source,
            source_path,
            changed: Vec::new(),
            retired: Vec::new(),
            unchanged_row: None,
        })
    }

    /// Add a row whose vector is not in the source's main file.
    pub(super) fn write(&mut self, id: &str, vector: Cow<'_, [f32]>) -> Result<()> {
        match self {
            Self::Rewrite(writer) => writer.write_record(id, &vector)?,
            Self::Merge(merge) => merge.changed.push((id.to_owned(), vector.into_owned())),
        }
        Ok(())
    }

    /// Keep a live row of the source's main file as it is.
    pub(super) fn keep(&mut self, source: &VectorIndex, row: usize) -> Result<()> {
        match self {
            Self::Rewrite(writer) => {
                writer.write_record(source.doc_id_at(row)?, &source.vector_at_f32(row)?)?;
            }
            Self::Merge(merge) => merge.unchanged_row = Some(row),
        }
        Ok(())
    }

    /// Leave out a live row of the source's main file.
    pub(super) fn retire(&mut self, id: &'a str) {
        if let Self::Merge(merge) = self {
            merge.retired.push(id);
        }
    }

    /// Write the generation. `candidate` appears only once it is complete.
    pub(super) fn finish(
        self,
        candidate: &Path,
        check_cancelled: &mut impl FnMut() -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Rewrite(writer) => Ok(writer.finish()?),
            Self::Merge(merge) => merge.finish(candidate, check_cancelled),
        }
    }
}

impl Merge<'_> {
    fn finish(
        mut self,
        candidate: &Path,
        check_cancelled: &mut impl FnMut() -> Result<()>,
    ) -> Result<()> {
        if self.changed.is_empty() {
            // Only a compaction with something to merge starts a new
            // generation, so append one row that is already there.
            let row = self
                .unchanged_row
                .context("a merge has neither a changed nor an unchanged row")?;
            self.changed.push((
                self.source.doc_id_at(row)?.to_owned(),
                self.source.vector_at_f32(row)?,
            ));
        }
        let copy = candidate.with_file_name("merge.fsvi");
        // Without its log: the caller already added the rows that log holds.
        fs::copy(self.source_path, &copy).context("copy the source generation")?;
        check_cancelled()?;
        let mut index = VectorIndex::open_writer(&copy)?;
        // Delete before appending: each call copies the rows appended so far.
        for ids in self.retired.chunks(RETIRED_PER_CALL) {
            index.soft_delete_batch(ids)?;
            check_cancelled()?;
        }
        // Append once: every further batch would search the earlier ones.
        index.append_batch(&self.changed)?;
        drop(self.changed);
        check_cancelled()?;
        index.compact()?;
        drop(index);
        fs::rename(&copy, candidate).context("name the compacted generation")
    }
}
