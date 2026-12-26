//! The times of an index run that changed nothing in the archive (q0lcf).
//!
//! `last_scan_ts`, `last_indexed_at` and the connectors' scan watermarks live
//! in `meta`. Writing them moved the archive's write epoch on every run, so a
//! run with nothing new no longer recognised the archive its lexical index was
//! certified against and read every stored message again to prove it unchanged.
//! Such a run now records its times beside the archive and leaves it alone.
//!
//! The record belongs to one exact [`ArchiveEpoch`]. After any write to the
//! archive, by any process, it no longer matches and the older `meta` values
//! apply again: they can widen the next scan, never narrow it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::database_sidecar_path;
use crate::indexer::{ArchiveEpoch, read_completed_artifact};

const SIDECAR_SUFFIX: &str = ".cass-idle-run.json";
const RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdleRun {
    version: u32,
    archive: ArchiveEpoch,
    /// `None`: the run did not advance it and `meta` still holds it.
    pub(crate) last_scan_ts: Option<i64>,
    pub(crate) last_indexed_at: i64,
    /// By normalized connector name; one that is absent is still in `meta`.
    connector_last_scan_ts: BTreeMap<String, i64>,
}

impl IdleRun {
    /// The record that still describes the archive, if there is one. A missing,
    /// unreadable or outdated record is no record.
    pub(crate) fn current(db_path: &Path) -> Option<Self> {
        let path = database_sidecar_path(&crate::normalize_path_identity(db_path), SIDECAR_SUFFIX);
        read_completed_artifact::<Self>(&path)
            .ok()
            .flatten()
            .filter(|run| run.version == RECORD_VERSION && run.archive.verify(db_path).is_ok())
    }

    pub(crate) fn connector_last_scan_ts(&self, normalized_name: &str) -> Option<i64> {
        self.connector_last_scan_ts.get(normalized_name).copied()
    }

    /// Record the times of a run that left the archive at `archive`. Times that
    /// this run did not advance carry over from the record it replaces.
    ///
    /// The file is not synced: losing it to a crash is the same as an outdated
    /// record.
    pub(crate) fn record<'a>(
        db_path: &Path,
        archive: ArchiveEpoch,
        last_indexed_at: i64,
        last_scan_ts: Option<i64>,
        connector_scans: impl IntoIterator<Item = (&'a str, i64)>,
    ) -> Result<()> {
        let previous = Self::current(db_path).filter(|run| run.archive == archive);
        let mut run = previous.unwrap_or_else(|| Self {
            version: RECORD_VERSION,
            archive,
            last_scan_ts: None,
            last_indexed_at,
            connector_last_scan_ts: BTreeMap::new(),
        });
        run.last_indexed_at = last_indexed_at;
        run.last_scan_ts = last_scan_ts.or(run.last_scan_ts);
        run.connector_last_scan_ts.extend(
            connector_scans
                .into_iter()
                .map(|(name, ts)| (name.trim().to_ascii_lowercase(), ts)),
        );

        let db_path = crate::normalize_path_identity(db_path);
        let directory = db_path
            .parent()
            .context("the archive has no parent directory for its idle-run record")?;
        let mut file = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("creating an idle-run record in {}", directory.display()))?;
        file.write_all(&serde_json::to_vec(&run).context("encoding the idle-run record")?)
            .context("writing the idle-run record")?;
        let path = database_sidecar_path(&db_path, SIDECAR_SUFFIX);
        file.persist(&path)
            .with_context(|| format!("publishing the idle-run record {}", path.display()))?;
        Ok(())
    }
}
