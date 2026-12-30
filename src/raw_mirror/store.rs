use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RAW_MIRROR_SCHEMA_VERSION: u32 = 1;
const RAW_MIRROR_ROOT_DIR: &str = "raw-mirror";
const RAW_MIRROR_VERSION_DIR: &str = "v1";
const RAW_MIRROR_MANIFEST_KIND: &str = "cass_raw_session_mirror_v1";
const RAW_MIRROR_HASH_ALGORITHM: &str = "blake3";
const RAW_MIRROR_BLOB_EXTENSION: &str = "raw";
const RAW_MIRROR_MANIFEST_MAX_BYTES: u64 = 16 * 1024 * 1024;
const RAW_MIRROR_CHUNK_SIZE_BYTES: usize = 4 * 1024 * 1024;
const RAW_MIRROR_CHUNK_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
const RAW_MIRROR_FIXED_CHUNKS_KIND: &str = "fixed_chunks_v1";
const RAW_MIRROR_FIXED_CHUNKS_V2_KIND: &str = "fixed_chunks_v2";
/// Chunks end where the content says so, for files that are rewritten.
const RAW_MIRROR_CONTENT_CHUNKS_KIND: &str = "content_chunks_v1";
const RAW_MIRROR_BLOB_CACHE_MAX_ENTRIES: usize = 16_384;
const RAW_MIRROR_MUTATION_LOCK_FILE: &str = ".mutation.lock";

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);
static BLOB_CAPTURE_CACHE: OnceLock<
    Mutex<HashMap<RawMirrorBlobSourceKey, CachedRawMirrorBlobRecord>>,
> = OnceLock::new();

#[derive(Clone)]
struct RawMirrorIoObserver {
    on_progress: Arc<dyn Fn() + Send + Sync>,
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}

thread_local! {
    static RAW_MIRROR_IO_OBSERVER: RefCell<Option<RawMirrorIoObserver>> = const { RefCell::new(None) };
}

/// The observer belongs to the thread doing the I/O, including connector
/// producer threads. Dropping a nested scope restores the previous observer.
pub(crate) struct RawMirrorIoScope {
    previous: Option<RawMirrorIoObserver>,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for RawMirrorIoScope {
    fn drop(&mut self) {
        RAW_MIRROR_IO_OBSERVER.with(|observer| {
            *observer.borrow_mut() = self.previous.take();
        });
    }
}

pub(crate) fn observe_raw_mirror_io(
    on_progress: Arc<dyn Fn() + Send + Sync>,
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> RawMirrorIoScope {
    let previous = RAW_MIRROR_IO_OBSERVER.with(|observer| {
        observer.replace(Some(RawMirrorIoObserver {
            on_progress,
            is_cancelled,
        }))
    });
    RawMirrorIoScope {
        previous,
        _thread_bound: std::marker::PhantomData,
    }
}

struct RawMirrorActiveIo {
    operation: &'static str,
    path: PathBuf,
    started: Instant,
}

static RAW_MIRROR_IO_NONCE: AtomicU64 = AtomicU64::new(0);
static RAW_MIRROR_ACTIVE_IO: OnceLock<Mutex<BTreeMap<u64, RawMirrorActiveIo>>> = OnceLock::new();

struct RawMirrorActiveIoGuard(u64);

impl Drop for RawMirrorActiveIoGuard {
    fn drop(&mut self) {
        if let Some(active) = RAW_MIRROR_ACTIVE_IO.get() {
            active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
}

/// This snapshot performs no filesystem I/O and never waits for a filesystem
/// operation or its lock. In particular it can name an lstat that has not
/// returned on macOS, even in a stripped release binary (GH #538).
pub(crate) fn raw_mirror_io_snapshot() -> Value {
    let Some(active) = RAW_MIRROR_ACTIVE_IO.get() else {
        return json!([]);
    };
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Value::Array(
        active
            .values()
            .map(|entry| {
                json!({
                    "operation": entry.operation,
                    "path": entry.path.to_string_lossy(),
                    "elapsed_ms": entry.started.elapsed().as_millis() as u64,
                })
            })
            .collect(),
    )
}

fn raw_mirror_checkpoint() -> std::io::Result<()> {
    let cancelled = RAW_MIRROR_IO_OBSERVER.with(|observer| {
        observer
            .borrow()
            .as_ref()
            .is_some_and(|observer| (observer.is_cancelled)())
    });
    if cancelled {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "raw-mirror operation cancelled",
        ));
    }
    Ok(())
}

fn raw_mirror_record_progress() {
    let observer = RAW_MIRROR_IO_OBSERVER.with(|observer| observer.borrow().clone());
    if let Some(observer) = observer {
        (observer.on_progress)();
    }
}

pub(super) fn raw_mirror_io<T>(
    operation: &'static str,
    path: &Path,
    perform: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    raw_mirror_checkpoint()?;
    raw_mirror_tracked_io(operation, path, perform)
}

/// Attribute an operation without introducing a cancellation boundary. In
/// particular, publication's durability steps and staging cleanup must still
/// finish when cancellation arrives after a link/rename. Cancellable work uses
/// `raw_mirror_io`; both paths report progress only after the operation returns.
fn raw_mirror_tracked_io<T>(
    operation: &'static str,
    path: &Path,
    perform: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let observed = RAW_MIRROR_IO_OBSERVER.with(|observer| observer.borrow().is_some());
    // The before-operation trace is useful even outside an index run. No
    // timer manufactures liveness while a syscall or lock is still blocked.
    tracing::trace!(operation, path = %path.display(), "raw-mirror filesystem operation");
    let guard = observed.then(|| {
        let id = RAW_MIRROR_IO_NONCE.fetch_add(1, Ordering::Relaxed);
        RAW_MIRROR_ACTIVE_IO
            .get_or_init(|| Mutex::new(BTreeMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                RawMirrorActiveIo {
                    operation,
                    path: path.to_path_buf(),
                    started: Instant::now(),
                },
            );
        RawMirrorActiveIoGuard(id)
    });
    let result = perform();
    drop(guard);
    raw_mirror_record_progress();
    result
}

fn raw_mirror_symlink_metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    raw_mirror_io("symlink_metadata", path, || fs::symlink_metadata(path))
}

#[derive(Debug)]
struct RawMirrorFileLockGuard {
    file: File,
}

// Locks here use std's `File` locking: it reports contention as
// `TryLockError::WouldBlock` on every platform, whereas fs2 surfaces Windows
// contention as a raw ERROR_LOCK_VIOLATION that no `ErrorKind` check matches
// (2l1b0.62). Both take the same flock/LockFileEx lock, so a lock held through
// fs2 by the indexer still excludes these.
impl Drop for RawMirrorFileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn raw_mirror_fsync_enabled() -> bool {
    dotenvy::var("CASS_RAW_MIRROR_FSYNC")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

#[derive(Debug, Clone)]
pub struct RawMirrorCaptureInput<'a> {
    pub data_dir: &'a Path,
    pub provider: &'a str,
    pub source_id: &'a str,
    pub origin_kind: &'a str,
    pub origin_host: Option<&'a str>,
    pub source_path: &'a Path,
    pub db_links: &'a [RawMirrorDbLink],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawMirrorCaptureRecord {
    pub manifest_id: String,
    pub manifest_relative_path: String,
    pub blob_relative_path: String,
    pub blob_blake3: String,
    pub blob_size_bytes: u64,
    pub source_content_blake3: String,
    pub source_size_bytes: u64,
    pub storage_kind: String,
    pub chunk_count: usize,
    pub captured_at_ms: i64,
    pub source_mtime_ms: Option<i64>,
    pub already_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawMirrorVerifiedCapture {
    pub storage_kind: String,
    pub source_content_blake3: String,
    pub source_size_bytes: u64,
    pub stored_blob_count: usize,
    pub stored_bytes: u64,
    pub stored_blobs: Vec<(String, u64)>,
    pub chunk_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawMirrorDbLink {
    pub conversation_id: Option<i64>,
    pub message_count: Option<usize>,
    pub source_path: Option<String>,
    pub started_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawMirrorStorageSummary {
    pub initialized: bool,
    pub root_path: String,
    pub total_storage_bytes: u64,
    pub manifest_count: u64,
    pub manifest_bytes: u64,
    pub unique_blob_count: u64,
    pub total_blob_bytes: u64,
    pub largest_blob_bytes: u64,
    pub orphan_blob_count: u64,
    pub orphan_blob_bytes: u64,
    pub missing_blob_count: u64,
    pub invalid_manifest_count: u64,
    pub oldest_capture_at_ms: Option<i64>,
    pub newest_capture_at_ms: Option<i64>,
    pub oldest_source_mtime_ms: Option<i64>,
    pub newest_source_mtime_ms: Option<i64>,
}

pub fn storage_summary(data_dir: &Path) -> RawMirrorStorageSummary {
    let root = raw_mirror_root(data_dir);
    let mut summary = RawMirrorStorageSummary {
        root_path: root.display().to_string(),
        ..RawMirrorStorageSummary::default()
    };
    let root_metadata = match fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(_) => return summary,
    };
    summary.initialized = true;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        summary.invalid_manifest_count = 1;
        return summary;
    }

    summary.total_storage_bytes = raw_mirror_dir_file_bytes(&root);

    let manifests_dir = root.join("manifests");
    let Ok(manifests_metadata) = fs::symlink_metadata(&manifests_dir) else {
        populate_raw_mirror_orphan_summary(&root, &HashSet::new(), &mut summary);
        return summary;
    };
    if manifests_metadata.file_type().is_symlink() || !manifests_metadata.is_dir() {
        summary.invalid_manifest_count = summary.invalid_manifest_count.saturating_add(1);
        return summary;
    }
    let entries = match fs::read_dir(&manifests_dir) {
        Ok(entries) => entries,
        Err(_) => return summary,
    };
    let mut seen_blobs = HashSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            summary.invalid_manifest_count = summary.invalid_manifest_count.saturating_add(1);
            continue;
        };
        let path = entry.path();
        let manifest_metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            _ => {
                summary.invalid_manifest_count = summary.invalid_manifest_count.saturating_add(1);
                continue;
            }
        };
        summary.manifest_bytes = summary
            .manifest_bytes
            .saturating_add(manifest_metadata.len());
        let manifest = match read_raw_mirror_manifest(&path) {
            Ok(manifest) if manifest.manifest_kind == RAW_MIRROR_MANIFEST_KIND => manifest,
            _ => {
                summary.invalid_manifest_count = summary.invalid_manifest_count.saturating_add(1);
                continue;
            }
        };
        summary.manifest_count = summary.manifest_count.saturating_add(1);
        let expected_path = root.join(raw_mirror_manifest_relative_path(&manifest.manifest_id));
        let blob_references = if path == expected_path {
            validate_raw_mirror_manifest_contents(&manifest, &manifest.manifest_id).ok()
        } else {
            None
        };
        let Some(blob_references) = blob_references else {
            summary.invalid_manifest_count = summary.invalid_manifest_count.saturating_add(1);
            continue;
        };
        merge_min_max(
            &mut summary.oldest_capture_at_ms,
            &mut summary.newest_capture_at_ms,
            Some(manifest.captured_at_ms),
        );
        merge_min_max(
            &mut summary.oldest_source_mtime_ms,
            &mut summary.newest_source_mtime_ms,
            manifest.source_mtime_ms,
        );

        for blob_reference in blob_references {
            if !seen_blobs.insert(blob_reference.blob_relative_path.clone()) {
                continue;
            }
            let blob_path = root.join(&blob_reference.blob_relative_path);
            if raw_mirror_path_has_symlink_below_root(&root, &blob_path) {
                summary.missing_blob_count = summary.missing_blob_count.saturating_add(1);
                continue;
            }
            match fs::symlink_metadata(&blob_path) {
                Ok(metadata)
                    if metadata.is_file()
                        && !metadata.file_type().is_symlink()
                        && metadata.len() == blob_reference.blob_size_bytes =>
                {
                    let size = metadata.len();
                    summary.unique_blob_count = summary.unique_blob_count.saturating_add(1);
                    summary.total_blob_bytes = summary.total_blob_bytes.saturating_add(size);
                    summary.largest_blob_bytes = summary.largest_blob_bytes.max(size);
                }
                _ => {
                    summary.missing_blob_count = summary.missing_blob_count.saturating_add(1);
                }
            }
        }
    }

    if summary.invalid_manifest_count == 0 {
        populate_raw_mirror_orphan_summary(&root, &seen_blobs, &mut summary);
    }

    summary
}

fn populate_raw_mirror_orphan_summary(
    root: &Path,
    referenced_blob_paths: &HashSet<String>,
    summary: &mut RawMirrorStorageSummary,
) {
    let Ok(physical_blobs) = collect_raw_mirror_physical_blobs(root) else {
        return;
    };
    for blob in physical_blobs {
        if !referenced_blob_paths.contains(&blob.relative_path) {
            summary.orphan_blob_count = summary.orphan_blob_count.saturating_add(1);
            summary.orphan_blob_bytes = summary.orphan_blob_bytes.saturating_add(blob.size_bytes);
        }
    }
}

pub(crate) fn physical_storage_bytes(data_dir: &Path) -> u64 {
    raw_mirror_dir_file_bytes(&raw_mirror_root(data_dir))
}

#[derive(Debug, Clone, Default)]
pub struct RawMirrorPruneOptions {
    pub older_than_ms: Option<i64>,
    pub max_size_bytes: Option<u64>,
    pub providers: Vec<String>,
    pub source_path: Option<String>,
    pub keep_tags: Vec<String>,
    /// Retire every capture of a source file except its newest N. Those N
    /// are also out of reach of the age and size rules.
    pub keep_latest: Option<usize>,
    pub safety_hold_down_ms: i64,
    pub apply: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RawMirrorPruneReport {
    pub initialized: bool,
    pub root_path: String,
    pub mode: String,
    pub manifest_count: u64,
    pub unique_blob_count: u64,
    pub current_blob_bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_blob_bytes: Option<u64>,
    pub orphan_blob_count: u64,
    pub orphan_blob_bytes: u64,
    pub safety_hold_down_ms: i64,
    pub keep_tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_latest: Option<usize>,
    pub pinned_manifest_count: u64,
    pub pinned_blob_count: u64,
    pub planned_manifest_count: u64,
    pub planned_blob_count: u64,
    pub planned_reclaim_bytes: u64,
    /// `tmp/capture.*` staging left by captures that were killed or failed
    /// before publishing; reclaimed only by an unscoped prune.
    pub planned_staging_count: u64,
    pub applied_manifest_count: u64,
    pub applied_blob_count: u64,
    pub applied_staging_count: u64,
    pub applied_reclaim_bytes: u64,
    pub audit_log_path: Option<String>,
    /// Preview details omitted from `entries`; aggregate counts still cover the full plan.
    pub omitted_entry_count: u64,
    pub entries: Vec<RawMirrorPruneEntry>,
}

const PRUNE_PREVIEW_ENTRY_LIMIT: usize = 1_000;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RawMirrorPruneEntry {
    pub kind: String,
    pub path: String,
    pub blob_blake3: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_blake3: Option<String>,
    pub size_bytes: u64,
    pub reason: String,
    pub applied: bool,
}

#[derive(Debug, Clone)]
struct RawMirrorPruneManifest {
    manifest_id: String,
    manifest_blake3: String,
    blob_blake3: String,
    relative_path: String,
    size_bytes: u64,
    blob_references: Vec<RawMirrorChunkRef>,
    captured_at_ms: i64,
    provider: String,
    source_id: String,
    origin_kind: String,
    origin_host: Option<String>,
    original_path: String,
    db_links: Vec<RawMirrorDbLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawMirrorPhysicalBlob {
    relative_path: String,
    blob_blake3: String,
    size_bytes: u64,
    modified_at_ms: Option<i64>,
}

pub fn prune(data_dir: &Path, options: RawMirrorPruneOptions) -> Result<RawMirrorPruneReport> {
    let providers = options
        .providers
        .iter()
        .map(|provider| provider.trim().to_string())
        .collect::<HashSet<_>>();
    if providers.contains("") {
        anyhow::bail!("raw-mirror prune provider selector must not be empty");
    }
    let source_pattern = options
        .source_path
        .as_deref()
        .map(|pattern| {
            if pattern.trim().is_empty() {
                anyhow::bail!("raw-mirror prune source-path selector must not be empty");
            }
            glob::Pattern::new(pattern).context("invalid raw-mirror prune source-path glob")
        })
        .transpose()?;
    if options.keep_latest == Some(0) {
        anyhow::bail!("raw-mirror prune keep-latest must keep at least one capture per source");
    }
    let scoped = !providers.is_empty() || source_pattern.is_some();
    let matches_scope = |manifest: &RawMirrorPruneManifest| {
        (providers.is_empty() || providers.contains(&manifest.provider))
            && source_pattern
                .as_ref()
                .is_none_or(|pattern| pattern.matches(&manifest.original_path))
    };
    let mut reported_providers = providers.iter().cloned().collect::<Vec<_>>();
    reported_providers.sort();
    let root = raw_mirror_root(data_dir);
    let mut report = RawMirrorPruneReport {
        initialized: false,
        root_path: root.display().to_string(),
        mode: if options.apply {
            "apply".to_string()
        } else {
            "dry-run".to_string()
        },
        manifest_count: 0,
        unique_blob_count: 0,
        current_blob_bytes: 0,
        providers: reported_providers,
        source_path: options.source_path.clone(),
        scope_blob_bytes: scoped.then_some(0),
        orphan_blob_count: 0,
        orphan_blob_bytes: 0,
        safety_hold_down_ms: options.safety_hold_down_ms,
        keep_tags: options.keep_tags.clone(),
        keep_latest: options.keep_latest,
        pinned_manifest_count: 0,
        pinned_blob_count: 0,
        planned_manifest_count: 0,
        planned_blob_count: 0,
        planned_reclaim_bytes: 0,
        planned_staging_count: 0,
        applied_manifest_count: 0,
        applied_blob_count: 0,
        applied_staging_count: 0,
        applied_reclaim_bytes: 0,
        audit_log_path: None,
        omitted_entry_count: 0,
        entries: Vec::new(),
    };

    let metadata = match fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(err) => {
            return Err(err).with_context(|| format!("stat raw mirror root {}", root.display()));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to prune invalid raw mirror root {}",
            root.display()
        );
    }
    report.initialized = true;
    // Both modes need one stable manifest/blob view. Applied prunes also
    // serialize their durable audit writes under this lock.
    let _mutation_lock = acquire_raw_mirror_mutation_lock(&root)?;
    let _index_run_lock = options
        .apply
        .then(|| try_acquire_index_run_lock_for_prune(data_dir))
        .transpose()?;

    let manifests = collect_prune_manifests(&root)?;
    report.manifest_count = manifests.len() as u64;
    let physical_blobs = collect_raw_mirror_physical_blobs(&root)?;
    let physical_blob_by_relative = physical_blobs
        .iter()
        .map(|blob| (blob.relative_path.clone(), blob))
        .collect::<BTreeMap<_, _>>();

    let mut blob_to_manifests: HashMap<String, Vec<String>> = HashMap::new();
    let mut manifest_by_id: HashMap<String, &RawMirrorPruneManifest> = HashMap::new();
    let mut blob_size_by_relative: HashMap<String, u64> = HashMap::new();
    for manifest in &manifests {
        manifest_by_id.insert(manifest.manifest_id.clone(), manifest);
        let mut seen_manifest_blobs = HashSet::new();
        for blob_reference in &manifest.blob_references {
            if !seen_manifest_blobs.insert(blob_reference.blob_relative_path.clone()) {
                continue;
            }
            blob_to_manifests
                .entry(blob_reference.blob_relative_path.clone())
                .or_default()
                .push(manifest.manifest_id.clone());
            let physical = physical_blob_by_relative
                .get(&blob_reference.blob_relative_path)
                .ok_or_else(|| {
                    anyhow!(
                        "refusing to prune because manifest {} references missing blob {}",
                        manifest.manifest_id,
                        blob_reference.blob_relative_path
                    )
                })?;
            if physical.size_bytes != blob_reference.blob_size_bytes
                || physical.blob_blake3 != blob_reference.blob_blake3
            {
                return Err(anyhow!(
                    "refusing to prune because manifest {} disagrees with physical blob {}",
                    manifest.manifest_id,
                    blob_reference.blob_relative_path
                ));
            }
            blob_size_by_relative
                .entry(blob_reference.blob_relative_path.clone())
                .or_insert(physical.size_bytes);
        }
    }
    let orphan_blobs = physical_blobs
        .iter()
        .filter(|blob| !blob_to_manifests.contains_key(&blob.relative_path))
        .collect::<Vec<_>>();
    report.unique_blob_count = physical_blobs.len() as u64;
    report.current_blob_bytes = physical_blobs
        .iter()
        .map(|blob| blob.size_bytes)
        .fold(0u64, u64::saturating_add);
    report.orphan_blob_count = orphan_blobs.len() as u64;
    report.orphan_blob_bytes = orphan_blobs
        .iter()
        .map(|blob| blob.size_bytes)
        .fold(0u64, u64::saturating_add);

    let now = now_ms();
    let mut pinned_manifests = pinned_prune_manifest_ids(
        data_dir,
        &manifests,
        &options.keep_tags,
        options.safety_hold_down_ms,
        now,
    )?;
    // Scope is an additional preservation boundary, including for blobs
    // shared with a capture outside the requested provider/path selection.
    pinned_manifests.extend(
        manifests
            .iter()
            .filter(|manifest| !matches_scope(manifest))
            .map(|manifest| manifest.manifest_id.clone()),
    );
    // The newest N captures of each source file are kept whatever the age
    // and size rules select, so a timer-driven prune can never retire the
    // only copy of a session whose provider has since deleted it (#522). A
    // source file is the same exact identity automatic retention uses:
    // provider, source, origin kind and host, and original path. `manifests`
    // is sorted oldest first, so walking it backwards meets each source's
    // newest captures first.
    let mut beyond_latest = Vec::new();
    if let Some(keep_latest) = options.keep_latest {
        type SourceIdentity<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, &'a str);
        let mut kept_per_source: HashMap<SourceIdentity<'_>, usize> = HashMap::new();
        for manifest in manifests.iter().rev() {
            let kept = kept_per_source
                .entry((
                    manifest.provider.as_str(),
                    manifest.source_id.as_str(),
                    manifest.origin_kind.as_str(),
                    manifest.origin_host.as_deref(),
                    manifest.original_path.as_str(),
                ))
                .or_default();
            if *kept < keep_latest {
                *kept += 1;
                pinned_manifests.insert(manifest.manifest_id.clone());
            } else {
                beyond_latest.push(manifest.manifest_id.clone());
            }
        }
    }
    let budget_bytes = if scoped {
        let scope_blobs = manifests
            .iter()
            .filter(|manifest| matches_scope(manifest))
            .flat_map(|manifest| &manifest.blob_references)
            .map(|reference| &reference.blob_relative_path)
            .collect::<HashSet<_>>();
        let bytes = scope_blobs
            .iter()
            .filter_map(|path| blob_size_by_relative.get(*path))
            .copied()
            .fold(0u64, u64::saturating_add);
        report.scope_blob_bytes = Some(bytes);
        bytes
    } else {
        report.current_blob_bytes
    };
    report.pinned_manifest_count = pinned_manifests.len() as u64;
    let mut pinned_blobs: HashSet<String> = blob_to_manifests
        .iter()
        .filter(|(_, manifest_ids)| manifest_ids.iter().any(|id| pinned_manifests.contains(id)))
        .map(|(blob_relative_path, _)| blob_relative_path.clone())
        .collect();
    if scoped {
        // Orphans have no trustworthy provider/path provenance. A scoped
        // request cannot authorize reclaiming them.
        pinned_blobs.extend(orphan_blobs.iter().map(|blob| blob.relative_path.clone()));
    }
    if options.safety_hold_down_ms > 0 {
        let hold_down_cutoff = now.saturating_sub(options.safety_hold_down_ms);
        pinned_blobs.extend(
            orphan_blobs
                .iter()
                .filter(|blob| {
                    blob.modified_at_ms
                        .is_none_or(|modified_at_ms| modified_at_ms > hold_down_cutoff)
                })
                .map(|blob| blob.relative_path.clone()),
        );
    }
    report.pinned_blob_count = pinned_blobs.len() as u64;

    let mut selected_manifests: HashSet<String> = HashSet::new();
    let mut manifest_reasons: HashMap<String, String> = HashMap::new();
    let mut selected_orphan_blobs: HashSet<String> = HashSet::new();
    let mut orphan_blob_reasons: HashMap<String, String> = HashMap::new();

    if let Some(older_than_ms) = options.older_than_ms {
        let cutoff_ms = now.saturating_sub(older_than_ms.max(0));
        for manifest in &manifests {
            if manifest.captured_at_ms <= cutoff_ms
                && !pinned_manifests.contains(&manifest.manifest_id)
            {
                selected_manifests.insert(manifest.manifest_id.clone());
                manifest_reasons
                    .entry(manifest.manifest_id.clone())
                    .or_insert_with(|| format!("captured_at_ms <= {cutoff_ms}"));
            }
        }
        for blob in &orphan_blobs {
            if !pinned_blobs.contains(&blob.relative_path)
                && blob
                    .modified_at_ms
                    .is_some_and(|modified_at_ms| modified_at_ms <= cutoff_ms)
            {
                selected_orphan_blobs.insert(blob.relative_path.clone());
                orphan_blob_reasons.insert(
                    blob.relative_path.clone(),
                    format!("unreferenced blob modified_at_ms <= {cutoff_ms}"),
                );
            }
        }
    }

    if let Some(keep_latest) = options.keep_latest {
        for manifest_id in beyond_latest {
            if pinned_manifests.contains(&manifest_id) {
                continue;
            }
            manifest_reasons
                .entry(manifest_id.clone())
                .or_insert_with(|| {
                    format!("superseded by the newest {keep_latest} captures of its source file")
                });
            selected_manifests.insert(manifest_id);
        }
    }

    if let Some(max_size_bytes) = options.max_size_bytes
        && budget_bytes > max_size_bytes
    {
        let mut projected_bytes = budget_bytes;
        for (blob_relative_path, manifest_ids) in &blob_to_manifests {
            if manifest_ids
                .iter()
                .all(|id| selected_manifests.contains(id))
            {
                projected_bytes = projected_bytes.saturating_sub(
                    blob_size_by_relative
                        .get(blob_relative_path)
                        .copied()
                        .unwrap_or(0),
                );
            }
        }
        for blob in &orphan_blobs {
            if selected_orphan_blobs.contains(&blob.relative_path) {
                projected_bytes = projected_bytes.saturating_sub(blob.size_bytes);
            }
        }

        for blob in &orphan_blobs {
            if projected_bytes <= max_size_bytes {
                break;
            }
            if pinned_blobs.contains(&blob.relative_path)
                || selected_orphan_blobs.contains(&blob.relative_path)
            {
                continue;
            }
            selected_orphan_blobs.insert(blob.relative_path.clone());
            orphan_blob_reasons
                .entry(blob.relative_path.clone())
                .or_insert_with(|| {
                    "max-size over budget; reclaiming oldest unreferenced blob".to_string()
                });
            projected_bytes = projected_bytes.saturating_sub(blob.size_bytes);
        }

        for manifest in &manifests {
            if projected_bytes <= max_size_bytes {
                break;
            }
            if pinned_manifests.contains(&manifest.manifest_id)
                || selected_manifests.contains(&manifest.manifest_id)
            {
                continue;
            }
            selected_manifests.insert(manifest.manifest_id.clone());
            manifest_reasons
                .entry(manifest.manifest_id.clone())
                .or_insert_with(|| {
                    "max-size over budget; retiring oldest unpinned capture".to_string()
                });

            let mut seen_manifest_blobs = HashSet::new();
            for blob_reference in &manifest.blob_references {
                if !seen_manifest_blobs.insert(blob_reference.blob_relative_path.clone()) {
                    continue;
                }
                let becomes_unreferenced = blob_to_manifests
                    .get(&blob_reference.blob_relative_path)
                    .is_some_and(|manifest_ids| {
                        manifest_ids
                            .iter()
                            .all(|id| selected_manifests.contains(id))
                    });
                if becomes_unreferenced {
                    projected_bytes = projected_bytes.saturating_sub(
                        blob_size_by_relative
                            .get(&blob_reference.blob_relative_path)
                            .copied()
                            .unwrap_or(0),
                    );
                }
            }
        }
    }

    let mut selected_blobs: HashSet<String> = blob_to_manifests
        .iter()
        .filter(|(_, manifest_ids)| {
            manifest_ids
                .iter()
                .all(|id| selected_manifests.contains(id))
        })
        .map(|(blob_relative_path, _)| blob_relative_path.clone())
        .collect();
    selected_blobs.extend(selected_orphan_blobs);

    let mut entries = Vec::new();
    let mut selected_manifest_ids = selected_manifests.into_iter().collect::<Vec<_>>();
    selected_manifest_ids.sort();
    for manifest_id in &selected_manifest_ids {
        let Some(manifest) = manifest_by_id.get(manifest_id) else {
            continue;
        };
        report.planned_manifest_count += 1;
        report.planned_reclaim_bytes = report
            .planned_reclaim_bytes
            .saturating_add(manifest.size_bytes);
        if !options.apply && entries.len() == PRUNE_PREVIEW_ENTRY_LIMIT {
            report.omitted_entry_count += 1;
            continue;
        }
        let reason = manifest_reasons
            .remove(manifest_id)
            .unwrap_or_else(|| "selected by retention policy".to_string());
        entries.push(RawMirrorPruneEntry {
            kind: "manifest".to_string(),
            path: manifest.relative_path.clone(),
            blob_blake3: Some(manifest.blob_blake3.clone()),
            manifest_blake3: Some(manifest.manifest_blake3.clone()),
            size_bytes: manifest.size_bytes,
            reason,
            applied: false,
        });
    }

    let mut selected_blob_paths = selected_blobs.into_iter().collect::<Vec<_>>();
    selected_blob_paths.sort();
    for blob_relative_path in selected_blob_paths {
        let size = physical_blob_by_relative
            .get(&blob_relative_path)
            .map(|blob| blob.size_bytes)
            .unwrap_or(0);
        report.planned_blob_count += 1;
        report.planned_reclaim_bytes = report.planned_reclaim_bytes.saturating_add(size);
        if !options.apply && entries.len() == PRUNE_PREVIEW_ENTRY_LIMIT {
            report.omitted_entry_count += 1;
            continue;
        }
        let blob_blake3 = blob_relative_path
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".raw"))
            .map(ToOwned::to_owned);
        let reason = orphan_blob_reasons
            .remove(&blob_relative_path)
            .unwrap_or_else(|| {
                "no retained manifest references this blob after prune plan".to_string()
            });
        entries.push(RawMirrorPruneEntry {
            kind: "blob".to_string(),
            path: blob_relative_path,
            blob_blake3,
            manifest_blake3: None,
            size_bytes: size,
            reason,
            applied: false,
        });
    }

    // Every capture creates its staging dir after taking the mutation lock this
    // prune holds, and keeps the lock until it publishes or fails, so a staging
    // dir seen here belongs to a capture that was killed (GH #523). A staging
    // dir cannot be attributed to a provider or source path, so only an
    // unscoped prune reclaims it.
    if !scoped {
        let staging_cutoff_ms = now.saturating_sub(ABANDONED_STAGING_MIN_AGE_MS);
        for staging in collect_capture_staging_dirs(&root)? {
            if staging.contains_symlink || staging.newest_modified_ms > staging_cutoff_ms {
                continue;
            }
            report.planned_staging_count += 1;
            report.planned_reclaim_bytes = report
                .planned_reclaim_bytes
                .saturating_add(staging.size_bytes);
            if !options.apply && entries.len() == PRUNE_PREVIEW_ENTRY_LIMIT {
                report.omitted_entry_count += 1;
                continue;
            }
            entries.push(RawMirrorPruneEntry {
                kind: "staging".to_string(),
                path: staging.relative_path,
                blob_blake3: None,
                manifest_blake3: None,
                size_bytes: staging.size_bytes,
                reason: "capture staging abandoned by a killed capture (no capture holds the raw-mirror lock; untouched for 1 h)".to_string(),
                applied: false,
            });
        }
    }

    report.entries = entries;
    if options.apply {
        // A destructive apply is authority-bearing. Re-read every selected
        // manifest and hash every blob it depends on before removing even the
        // first file, including shared chunks that the plan retains. This
        // prevents a prune from erasing the last useful pointer after latent
        // content corruption or manifest drift.
        let mut verified_blob_paths = HashSet::new();
        for manifest_id in &selected_manifest_ids {
            let manifest = read_validated_raw_mirror_manifest(&root, manifest_id)
                .with_context(|| format!("preflight selected raw mirror manifest {manifest_id}"))?;
            if manifest
                .content_storage
                .as_ref()
                .is_some_and(|storage| encodes_each_chunk(&storage.kind))
            {
                // A matching compressed-blob hash does not prove that its
                // frame can reconstruct the source. Refuse before erasing
                // any pointer when decoding or logical authentication fails.
                stream_verified_raw_mirror_content(&root, &manifest, |_| Ok(()))?;
                for reference in raw_mirror_manifest_blob_references(&manifest)? {
                    verified_blob_paths.insert(reference.blob_relative_path);
                }
            }
            for reference in raw_mirror_manifest_blob_references(&manifest)? {
                if verified_blob_paths.insert(reference.blob_relative_path.clone()) {
                    verify_existing_blob_reference(&root, &reference).with_context(|| {
                        format!("preflight content checksum for selected manifest {manifest_id}")
                    })?;
                }
            }
        }
        for entry in report.entries.iter().filter(|entry| entry.kind == "blob") {
            if !verified_blob_paths.insert(entry.path.clone()) {
                continue;
            }
            let physical = physical_blob_by_relative.get(&entry.path).ok_or_else(|| {
                anyhow!(
                    "preflight selected raw mirror blob disappeared: {}",
                    entry.path
                )
            })?;
            verify_existing_blob_reference(
                &root,
                &RawMirrorChunkRef {
                    blob_relative_path: physical.relative_path.clone(),
                    blob_blake3: physical.blob_blake3.clone(),
                    blob_size_bytes: physical.size_bytes,
                    encoding: None,
                    content_blake3: None,
                    content_size_bytes: None,
                },
            )
            .with_context(|| format!("preflight selected raw mirror blob {}", entry.path))?;
        }
        for entry in &report.entries {
            let path = root.join(&entry.path);
            if entry.kind == "staging" {
                validate_prune_target_staging(&root, &path)
            } else {
                validate_prune_target_file(&root, &path)
            }
            .with_context(|| format!("preflight raw mirror prune target {}", path.display()))?;
        }

        // Record and fsync the exact authority-bearing plan before removing
        // the first file. If the process crashes or a later result append
        // fails, the audit still contains a durable intent record for every
        // target that may have been touched.
        if !report.entries.is_empty() {
            policy::note_mutation(&root)?;
            let (audit_path, mut audit_file) = open_prune_audit_log(&root)?;
            report.audit_log_path = Some(audit_path.display().to_string());
            apply_prune_entries(&root, &mut report, &audit_path, &mut audit_file)?;
        }
    }
    // A preview returns its plan to the caller without writing one audit row
    // per candidate. Only applied operations need durable intent/result records;
    // repeated previews must not grow the archive they are meant to inspect.
    Ok(report)
}

fn apply_prune_entries(
    root: &Path,
    report: &mut RawMirrorPruneReport,
    audit_path: &Path,
    audit_file: &mut File,
) -> Result<()> {
    policy::forget_measured_usage(root);
    append_prune_audit_records(audit_file, audit_path, &report.entries, "intent")?;
    for entry in &mut report.entries {
        let path = root.join(&entry.path);
        let removed = remove_prune_entry_file(root, entry)
            .with_context(|| format!("applying raw mirror prune for {}", path.display()))?;
        entry.applied = removed;
        if removed {
            if entry.kind == "manifest" {
                report.applied_manifest_count = report.applied_manifest_count.saturating_add(1);
            } else if entry.kind == "blob" {
                report.applied_blob_count = report.applied_blob_count.saturating_add(1);
            } else if entry.kind == "staging" {
                report.applied_staging_count = report.applied_staging_count.saturating_add(1);
            }
            report.applied_reclaim_bytes = report
                .applied_reclaim_bytes
                .saturating_add(entry.size_bytes);
        }
        // Persist the completed prefix before advancing. A later validation or
        // removal error must not erase evidence of earlier successful removals.
        append_prune_audit_records(
            audit_file,
            audit_path,
            std::slice::from_ref(entry),
            "result",
        )?;
    }
    Ok(())
}

fn collect_prune_manifests(root: &Path) -> Result<Vec<RawMirrorPruneManifest>> {
    let manifests_dir = root.join("manifests");
    let metadata = match raw_mirror_symlink_metadata(&manifests_dir) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", manifests_dir.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to prune invalid raw mirror manifests directory {}",
            manifests_dir.display()
        );
    }

    let mut manifests = Vec::new();
    let mut entries = raw_mirror_io("read_dir", &manifests_dir, || fs::read_dir(&manifests_dir))
        .with_context(|| format!("read {}", manifests_dir.display()))?;
    while let Some(entry) = raw_mirror_io("read_dir_next", &manifests_dir, || {
        entries.next().transpose()
    })? {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let manifest_metadata = raw_mirror_symlink_metadata(&path)
            .with_context(|| format!("stat raw mirror manifest {}", path.display()))?;
        if manifest_metadata.file_type().is_symlink() || !manifest_metadata.is_file() {
            anyhow::bail!(
                "refusing to prune with non-regular raw mirror manifest {}",
                path.display()
            );
        }
        let parsed_manifest = read_raw_mirror_manifest(&path)?;
        let expected_path = root.join(raw_mirror_manifest_relative_path(
            &parsed_manifest.manifest_id,
        ));
        if path != expected_path {
            anyhow::bail!(
                "refusing to prune non-canonical raw mirror manifest path {}; expected {}",
                path.display(),
                expected_path.display()
            );
        }
        let blob_references =
            validate_raw_mirror_manifest_contents(&parsed_manifest, &parsed_manifest.manifest_id)
                .with_context(|| {
                format!(
                    "refusing to prune raw mirror manifest without valid identity and checksum {}",
                    path.display()
                )
            })?;
        let manifest_blake3 = parsed_manifest.manifest_blake3.clone().ok_or_else(|| {
            anyhow!(
                "validated raw mirror manifest {} is missing its descriptor checksum",
                path.display()
            )
        })?;
        // The path was just proven canonical, so report the canonical
        // `manifests/<id>.json` form capture reports use. `strip_prefix`
        // would render `manifests\<id>.json` on Windows (2l1b0.62).
        let relative_path = raw_mirror_manifest_relative_path(&parsed_manifest.manifest_id);
        manifests.push(RawMirrorPruneManifest {
            manifest_id: parsed_manifest.manifest_id,
            manifest_blake3,
            blob_blake3: parsed_manifest.blob_blake3,
            relative_path,
            size_bytes: manifest_metadata.len(),
            blob_references,
            captured_at_ms: parsed_manifest.captured_at_ms,
            provider: parsed_manifest.provider,
            source_id: parsed_manifest.source_id,
            origin_kind: parsed_manifest.origin_kind,
            origin_host: parsed_manifest.origin_host,
            original_path: parsed_manifest.original_path,
            db_links: parsed_manifest.db_links,
        });
    }
    manifests.sort_by(|left, right| {
        left.captured_at_ms
            .cmp(&right.captured_at_ms)
            .then_with(|| left.provider.cmp(&right.provider))
            .then_with(|| left.original_path.cmp(&right.original_path))
            .then_with(|| left.manifest_id.cmp(&right.manifest_id))
    });
    Ok(manifests)
}

fn pinned_prune_manifest_ids(
    data_dir: &Path,
    manifests: &[RawMirrorPruneManifest],
    keep_tags: &[String],
    safety_hold_down_ms: i64,
    now_ms: i64,
) -> Result<HashSet<String>> {
    let mut pinned = HashSet::new();
    if safety_hold_down_ms > 0 {
        let cutoff_ms = now_ms.saturating_sub(safety_hold_down_ms);
        for manifest in manifests {
            if manifest.captured_at_ms > cutoff_ms {
                pinned.insert(manifest.manifest_id.clone());
            }
        }
    }

    let normalized_keep_tags = keep_tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    if normalized_keep_tags.is_empty() {
        return Ok(pinned);
    }

    let keep_tag_conversation_ids =
        load_keep_tag_conversation_ids(data_dir, manifests, &normalized_keep_tags)?;
    for manifest in manifests {
        if manifest.db_links.iter().any(|link| {
            link.conversation_id
                .is_some_and(|id| keep_tag_conversation_ids.contains(&id))
        }) {
            pinned.insert(manifest.manifest_id.clone());
        }
    }
    Ok(pinned)
}

fn load_keep_tag_conversation_ids(
    data_dir: &Path,
    manifests: &[RawMirrorPruneManifest],
    keep_tags: &[String],
) -> Result<HashSet<i64>> {
    use crate::franken_sync::compat::{ConnectionExt as _, ParamValue, RowExt as _};

    let mut conversation_ids = manifests
        .iter()
        .flat_map(|manifest| manifest.db_links.iter())
        .filter_map(|link| link.conversation_id)
        .collect::<Vec<_>>();
    conversation_ids.sort_unstable();
    conversation_ids.dedup();
    if conversation_ids.is_empty() {
        return Ok(HashSet::new());
    }

    let db_path = data_dir.join("agent_search.db");
    let conn = crate::storage::sqlite::open_franken_raw_readonly_connection_with_timeout(
        &db_path,
        Duration::from_secs(30),
    )
    .with_context(|| {
        format!(
            "open {} to honor raw-mirror prune --keep-tag",
            db_path.display()
        )
    })?;
    let _ = conn.execute("PRAGMA query_only = 1;");

    let mut pinned = HashSet::new();
    for id_chunk in conversation_ids.chunks(400) {
        let tag_placeholders = (0..keep_tags.len())
            .map(|idx| format!("?{}", idx + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let id_offset = keep_tags.len();
        let id_placeholders = (0..id_chunk.len())
            .map(|idx| format!("?{}", id_offset + idx + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT ct.conversation_id \
             FROM conversation_tags ct \
             JOIN tags t ON t.id = ct.tag_id \
             WHERE t.name IN ({tag_placeholders}) \
               AND ct.conversation_id IN ({id_placeholders})"
        );
        let mut params = keep_tags
            .iter()
            .map(|tag| ParamValue::from(tag.as_str()))
            .collect::<Vec<_>>();
        params.extend(id_chunk.iter().copied().map(ParamValue::from));
        let rows: Vec<i64> = conn
            .query_map_collect(&sql, &params, |row: &crate::franken_sync::Row| {
                row.get_typed(0)
            })
            .with_context(|| "query raw-mirror prune keep-tag conversation pins")?;
        pinned.extend(rows);
    }

    Ok(pinned)
}

fn collect_raw_mirror_physical_blobs(root: &Path) -> Result<Vec<RawMirrorPhysicalBlob>> {
    let blobs_root = root.join("blobs").join(RAW_MIRROR_HASH_ALGORITHM);
    let metadata = match raw_mirror_symlink_metadata(&blobs_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat raw mirror blob root {}", blobs_root.display()));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(anyhow!(
            "refusing to inventory invalid raw mirror blob root {}",
            blobs_root.display()
        ));
    }

    let mut stack = vec![blobs_root];
    let mut blobs = Vec::new();
    while let Some(directory) = stack.pop() {
        let mut entries = raw_mirror_io("read_dir", &directory, || fs::read_dir(&directory))
            .with_context(|| format!("read raw mirror blob directory {}", directory.display()))?;
        while let Some(entry) =
            raw_mirror_io("read_dir_next", &directory, || entries.next().transpose())?
        {
            let path = entry.path();
            let metadata = raw_mirror_symlink_metadata(&path).with_context(|| {
                format!("stat raw mirror blob inventory path {}", path.display())
            })?;
            if metadata.file_type().is_symlink() {
                return Err(anyhow!(
                    "refusing to inventory symlinked raw mirror blob path {}",
                    path.display()
                ));
            }
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            if !metadata.is_file() {
                return Err(anyhow!(
                    "refusing to inventory non-file raw mirror blob path {}",
                    path.display()
                ));
            }
            if path.extension().and_then(|extension| extension.to_str())
                != Some(RAW_MIRROR_BLOB_EXTENSION)
            {
                continue;
            }

            let blob_blake3 = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| anyhow!("raw mirror blob filename is not valid UTF-8"))?
                .to_string();
            let expected_relative = raw_mirror_blob_relative_path(&blob_blake3)
                .ok_or_else(|| anyhow!("raw mirror blob filename has an invalid digest"))?;
            let actual_relative = path.strip_prefix(root).with_context(|| {
                format!("raw mirror blob escaped inventory root {}", path.display())
            })?;
            if actual_relative != Path::new(&expected_relative) {
                return Err(anyhow!(
                    "refusing non-canonical raw mirror blob path {}; expected {}",
                    path.display(),
                    root.join(&expected_relative).display()
                ));
            }
            blobs.push(RawMirrorPhysicalBlob {
                relative_path: expected_relative,
                blob_blake3,
                size_bytes: metadata.len(),
                modified_at_ms: metadata.modified().ok().and_then(system_time_to_ms),
            });
        }
    }
    blobs.sort_by(|left, right| {
        left.modified_at_ms
            .unwrap_or(i64::MAX)
            .cmp(&right.modified_at_ms.unwrap_or(i64::MAX))
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });
    Ok(blobs)
}

fn validate_prune_target_file(root: &Path, path: &Path) -> Result<bool> {
    if raw_mirror_path_has_symlink_below_root(root, path) {
        anyhow::bail!(
            "refusing to prune raw mirror path with a symlinked ancestor {}",
            path.display()
        );
    }
    let metadata = match raw_mirror_symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!(
            "refusing to prune non-regular raw mirror file {}",
            path.display()
        );
    }
    Ok(true)
}

fn remove_prune_entry_file(root: &Path, entry: &RawMirrorPruneEntry) -> Result<bool> {
    let path = root.join(&entry.path);
    if entry.kind == "staging" {
        return remove_abandoned_capture_staging(root, &path, entry.size_bytes);
    }
    if !validate_prune_target_file(root, &path)? {
        return Ok(false);
    }
    let metadata = raw_mirror_symlink_metadata(&path)
        .with_context(|| format!("restat raw mirror prune target {}", path.display()))?;
    if metadata.len() != entry.size_bytes {
        return Err(anyhow!(
            "raw mirror prune target {} changed size after preflight: observed {}, expected {}",
            path.display(),
            metadata.len(),
            entry.size_bytes
        ));
    }

    match entry.kind.as_str() {
        "blob" => {
            let expected_blake3 = entry.blob_blake3.as_deref().ok_or_else(|| {
                anyhow!(
                    "raw mirror prune blob target {} is missing its expected checksum",
                    path.display()
                )
            })?;
            verify_existing_blob_reference(
                root,
                &RawMirrorChunkRef {
                    blob_relative_path: entry.path.clone(),
                    blob_blake3: expected_blake3.to_string(),
                    blob_size_bytes: entry.size_bytes,
                    encoding: None,
                    content_blake3: None,
                    content_size_bytes: None,
                },
            )
            .with_context(|| {
                format!(
                    "revalidating raw mirror blob immediately before deletion {}",
                    path.display()
                )
            })?;
        }
        "manifest" => {
            let expected_blob_blake3 = entry.blob_blake3.as_deref().ok_or_else(|| {
                anyhow!(
                    "raw mirror prune manifest target {} is missing its expected content identity",
                    path.display()
                )
            })?;
            let expected_manifest_blake3 = entry.manifest_blake3.as_deref().ok_or_else(|| {
                anyhow!(
                    "raw mirror prune manifest target {} is missing its expected descriptor checksum",
                    path.display()
                )
            })?;
            let observed_manifest = validated_existing_manifest(root, &path, expected_blob_blake3)
                .with_context(|| {
                    format!(
                        "revalidating raw mirror manifest immediately before deletion {}",
                        path.display()
                    )
                })?;
            if observed_manifest.manifest_blake3.as_deref() != Some(expected_manifest_blake3) {
                return Err(anyhow!(
                    "raw mirror prune manifest checksum changed after preflight for {}: observed {:?}, expected {}",
                    path.display(),
                    observed_manifest.manifest_blake3,
                    expected_manifest_blake3
                ));
            }
        }
        kind => {
            return Err(anyhow!(
                "raw mirror prune target {} has unsupported kind {kind}",
                path.display()
            ));
        }
    }

    raw_mirror_tracked_io("remove_pruned_file", &path, || fs::remove_file(&path))
        .with_context(|| format!("remove raw mirror file {}", path.display()))?;
    sync_parent_unconditionally(&path)?;
    Ok(true)
}

/// Capture staging untouched for this long is reclaimed by an unscoped prune.
/// The mutation lock already proves no capture owns it; the age is a margin.
const ABANDONED_STAGING_MIN_AGE_MS: i64 = 60 * 60 * 1000;

struct CaptureStagingDir {
    relative_path: String,
    size_bytes: u64,
    newest_modified_ms: i64,
    contains_symlink: bool,
}

/// `capture.<pid>.<nanos>.<nonce>`, the name `unique_capture_temp_dir` gives.
fn is_capture_staging_name(name: &str) -> bool {
    let parts = name.split('.').collect::<Vec<_>>();
    parts.len() == 4
        && parts[0] == "capture"
        && parts[1..]
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn collect_capture_staging_dirs(root: &Path) -> Result<Vec<CaptureStagingDir>> {
    let tmp = root.join("tmp");
    let metadata = match fs::symlink_metadata(&tmp) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", tmp.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to prune invalid raw mirror staging directory {}",
            tmp.display()
        );
    }
    let mut staging = Vec::new();
    for entry in fs::read_dir(&tmp).with_context(|| format!("read {}", tmp.display()))? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if !is_capture_staging_name(&name) {
            continue;
        }
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let (size_bytes, newest_modified_ms, contains_symlink) = measure_capture_staging(&path)?;
        staging.push(CaptureStagingDir {
            relative_path: format!("tmp/{name}"),
            size_bytes,
            newest_modified_ms,
            contains_symlink,
        });
    }
    staging.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(staging)
}

/// File bytes below `path`, the newest mtime of it or anything in it (an
/// unknown mtime counts as now), and whether a symlink appears below it.
fn measure_capture_staging(path: &Path) -> Result<(u64, i64, bool)> {
    let mut size_bytes = 0_u64;
    let mut newest_modified_ms = i64::MIN;
    let mut contains_symlink = false;
    let mut pending = vec![path.to_path_buf()];
    while let Some(current) = pending.pop() {
        let metadata = fs::symlink_metadata(&current)
            .with_context(|| format!("stat {}", current.display()))?;
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(system_time_to_ms)
            .unwrap_or(i64::MAX);
        newest_modified_ms = newest_modified_ms.max(modified_ms);
        if metadata.file_type().is_symlink() {
            contains_symlink = true;
        } else if metadata.is_dir() {
            for entry in
                fs::read_dir(&current).with_context(|| format!("read {}", current.display()))?
            {
                pending.push(entry?.path());
            }
        } else {
            size_bytes = size_bytes.saturating_add(metadata.len());
        }
    }
    Ok((size_bytes, newest_modified_ms, contains_symlink))
}

fn validate_prune_target_staging(root: &Path, path: &Path) -> Result<bool> {
    if raw_mirror_path_has_symlink_below_root(root, path) {
        anyhow::bail!(
            "refusing to prune raw mirror path with a symlinked ancestor {}",
            path.display()
        );
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to prune non-directory raw mirror capture staging {}",
            path.display()
        );
    }
    Ok(true)
}

fn remove_abandoned_capture_staging(
    root: &Path,
    path: &Path,
    expected_size_bytes: u64,
) -> Result<bool> {
    if !validate_prune_target_staging(root, path)? {
        return Ok(false);
    }
    let (size_bytes, _, contains_symlink) = measure_capture_staging(path)?;
    if contains_symlink || size_bytes != expected_size_bytes {
        return Err(anyhow!(
            "raw mirror capture staging {} changed after preflight: observed {size_bytes} bytes, expected {expected_size_bytes}",
            path.display()
        ));
    }
    fs::remove_dir_all(path)
        .with_context(|| format!("remove raw mirror capture staging {}", path.display()))?;
    sync_parent_unconditionally(path)?;
    Ok(true)
}

fn open_prune_audit_log(root: &Path) -> Result<(PathBuf, File)> {
    ensure_private_dir(root)?;
    let audit_path = root.join("pruned.jsonl");
    ensure_prune_audit_log_appendable(&audit_path)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    configure_lock_open_options(&mut options);
    let file = raw_mirror_io("open_prune_audit", &audit_path, || {
        options.open(&audit_path)
    })
    .with_context(|| format!("open raw mirror prune audit {}", audit_path.display()))?;
    let opened_metadata =
        raw_mirror_tracked_io("fstat_prune_audit", &audit_path, || file.metadata()).with_context(
            || {
                format!(
                    "stat opened raw mirror prune audit {}",
                    audit_path.display()
                )
            },
        )?;
    let path_metadata = raw_mirror_symlink_metadata(&audit_path)
        .with_context(|| format!("restat raw mirror prune audit {}", audit_path.display()))?;
    if path_metadata.file_type().is_symlink()
        || !path_metadata.is_file()
        || !same_source_identity(&opened_metadata, &path_metadata)
    {
        return Err(anyhow!(
            "raw mirror prune audit {} changed identity while being opened",
            audit_path.display()
        ));
    }
    set_private_open_file_permissions(&file, &audit_path)?;
    Ok((audit_path, file))
}

fn append_prune_audit_records(
    file: &mut File,
    audit_path: &Path,
    entries: &[RawMirrorPruneEntry],
    phase: &str,
) -> Result<()> {
    let now = now_ms();
    for entry in entries {
        let record = json!({
            "schema_version": 1,
            "recorded_at_ms": now,
            "mode": "apply",
            "phase": phase,
            "kind": entry.kind,
            "path": entry.path,
            "blob_blake3": entry.blob_blake3,
            "manifest_blake3": entry.manifest_blake3,
            "size_bytes": entry.size_bytes,
            "reason": entry.reason,
            "applied": entry.applied,
        });
        raw_mirror_tracked_io("write_prune_audit", audit_path, || {
            writeln!(file, "{record}")
        })
        .with_context(|| format!("write raw mirror prune audit {}", audit_path.display()))?;
    }
    // Unlike optional capture durability, this journal authorizes deletion.
    // Never advance past an intent/result whose sync failed or was disabled.
    raw_mirror_tracked_io("sync_prune_audit", audit_path, || file.sync_all())
        .with_context(|| format!("sync raw mirror prune audit {}", audit_path.display()))?;
    sync_parent_unconditionally(audit_path)?;
    Ok(())
}

fn ensure_prune_audit_log_appendable(path: &Path) -> Result<()> {
    match raw_mirror_symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "refusing to append raw mirror prune audit through symlink {}",
                path.display()
            );
        }
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!(
                "refusing to append raw mirror prune audit to non-file {}",
                path.display()
            );
        }
        Ok(_) => Ok(()),
        Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound) => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "inspect raw mirror prune audit before append {}",
                path.display()
            )
        }),
    }
}

fn acquire_raw_mirror_mutation_lock(root: &Path) -> Result<RawMirrorFileLockGuard> {
    let lock_path = root.join(RAW_MIRROR_MUTATION_LOCK_FILE);
    if raw_mirror_path_has_symlink_below_root(root, &lock_path) {
        return Err(anyhow!(
            "raw mirror mutation lock path {} contains a symlink",
            lock_path.display()
        ));
    }
    match raw_mirror_symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(anyhow!(
                "raw mirror mutation lock path {} is not a regular file",
                lock_path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat raw mirror mutation lock {}", lock_path.display()));
        }
    }

    // bet45: first use of a mirror may acquire the mutation lock before the
    // root has ever been created; the root was just verified symlink-free
    // (or nonexistent) above, so creating it here is safe.
    raw_mirror_tracked_io("create_mutation_lock_parent", root, || {
        fs::create_dir_all(root)
    })
    .with_context(|| {
        format!(
            "create raw mirror root for mutation lock {}",
            root.display()
        )
    })?;

    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    configure_lock_open_options(&mut options);
    let file = raw_mirror_io("open_mutation_lock", &lock_path, || {
        options.open(&lock_path)
    })
    .with_context(|| format!("open raw mirror mutation lock {}", lock_path.display()))?;
    raw_mirror_io("acquire_mutation_lock", &lock_path, || {
        loop {
            raw_mirror_checkpoint()?;
            match file.try_lock() {
                Ok(()) => break Ok(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    // Waiting is not forward progress. Keep the operation visible
                    // to diagnostics and observe cancellation between attempts.
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(error)) => break Err(error),
            }
        }
    })
    .with_context(|| format!("acquire raw mirror mutation lock {}", lock_path.display()))?;

    let opened_metadata =
        raw_mirror_tracked_io("fstat_mutation_lock", &lock_path, || file.metadata()).with_context(
            || {
                format!(
                    "stat opened raw mirror mutation lock {}",
                    lock_path.display()
                )
            },
        )?;
    let path_metadata = raw_mirror_symlink_metadata(&lock_path)
        .with_context(|| format!("restat raw mirror mutation lock {}", lock_path.display()))?;
    if path_metadata.file_type().is_symlink()
        || !path_metadata.is_file()
        || !same_source_identity(&opened_metadata, &path_metadata)
    {
        let _ = file.unlock();
        return Err(anyhow!(
            "raw mirror mutation lock {} changed identity while being acquired",
            lock_path.display()
        ));
    }
    set_private_open_file_permissions(&file, &lock_path)?;

    Ok(RawMirrorFileLockGuard { file })
}

fn try_acquire_index_run_lock_for_prune(data_dir: &Path) -> Result<RawMirrorFileLockGuard> {
    let lock_path = data_dir.join("index-run.lock");
    match raw_mirror_symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(anyhow!(
                "refusing raw mirror prune because index-run lock {} is not a regular file",
                lock_path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat index-run lock {}", lock_path.display()));
        }
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    configure_lock_open_options(&mut options);
    let file = raw_mirror_io("open_index_run_lock_for_prune", &lock_path, || {
        options.open(&lock_path)
    })
    .with_context(|| format!("open index-run lock {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(anyhow!(
                "refusing raw mirror prune because an index run acquired {}",
                lock_path.display()
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(error)
                .with_context(|| format!("acquire index-run lock {}", lock_path.display()));
        }
    }
    let opened_metadata =
        raw_mirror_tracked_io("fstat_index_run_lock_for_prune", &lock_path, || {
            file.metadata()
        })
        .with_context(|| format!("stat opened index-run lock {}", lock_path.display()))?;
    let path_metadata = raw_mirror_symlink_metadata(&lock_path)
        .with_context(|| format!("restat index-run lock {}", lock_path.display()))?;
    if path_metadata.file_type().is_symlink()
        || !path_metadata.is_file()
        || !same_source_identity(&opened_metadata, &path_metadata)
    {
        let _ = file.unlock();
        return Err(anyhow!(
            "refusing raw mirror prune because index-run lock {} changed identity while being acquired",
            lock_path.display()
        ));
    }
    Ok(RawMirrorFileLockGuard { file })
}

fn configure_lock_open_options(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = options;
}

#[cfg(unix)]
fn set_private_open_file_permissions(file: &File, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if raw_mirror_tracked_io("fstat_permissions", path, || file.metadata())?
        .permissions()
        .mode()
        & 0o7777
        == 0o600
    {
        return Ok(());
    }
    raw_mirror_tracked_io("set_file_permissions", path, || {
        file.set_permissions(fs::Permissions::from_mode(0o600))
    })
    .with_context(|| format!("set raw mirror lock permissions {}", path.display()))
}

#[cfg(not(unix))]
fn set_private_open_file_permissions(_file: &File, _path: &Path) -> Result<()> {
    Ok(())
}

fn merge_min_max(min: &mut Option<i64>, max: &mut Option<i64>, value: Option<i64>) {
    let Some(value) = value else {
        return;
    };
    *min = Some(min.map_or(value, |current| current.min(value)));
    *max = Some(max.map_or(value, |current| current.max(value)));
}

fn raw_mirror_dir_file_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        } else if metadata.is_dir() {
            let Ok(entries) = fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    total
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct RawMirrorBlobCacheKey {
    data_dir: PathBuf,
    source_path: PathBuf,
    source_identity: Option<String>,
    source_size_bytes: u64,
    source_mtime_ns: Option<u128>,
    source_change_time_ns: Option<u128>,
    source_sidecars_fingerprint: Option<String>,
    chunk_threshold_bytes: u64,
    chunk_size_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct RawMirrorBlobSourceKey {
    data_dir: PathBuf,
    source_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CachedRawMirrorBlobRecord {
    cache_key: RawMirrorBlobCacheKey,
    record: RawMirrorBlobRecord,
    stored_blob_fingerprints: Vec<RawMirrorStoredBlobFingerprint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawMirrorStoredBlobFingerprint {
    blob_relative_path: String,
    file_identity: String,
    size_bytes: u64,
    modified_ns: u128,
    change_time_ns: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawMirrorBlobRecord {
    blob_blake3: String,
    blob_size_bytes: u64,
    source_content_blake3: String,
    source_size_bytes: u64,
    content_storage: Option<RawMirrorContentStorage>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedRawMirrorBlobCache {
    version: u32,
    entry: CachedRawMirrorBlobRecord,
    entry_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawMirrorChunkRef {
    blob_relative_path: String,
    blob_blake3: String,
    blob_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawMirrorContentStorage {
    kind: String,
    content_hash_algorithm: String,
    content_blake3: String,
    content_size_bytes: u64,
    chunk_size_bytes: u64,
    chunks: Vec<RawMirrorChunkRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawMirrorCompressionEnvelope {
    state: String,
    algorithm: Option<String>,
    uncompressed_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawMirrorEncryptionEnvelope {
    state: String,
    algorithm: Option<String>,
    key_id: Option<String>,
    envelope_version: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawMirrorVerificationRecord {
    status: String,
    verifier: String,
    content_blake3: Option<String>,
    verified_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawMirrorManifestFile {
    schema_version: u32,
    manifest_kind: String,
    manifest_id: String,
    blob_hash_algorithm: String,
    blob_relative_path: String,
    blob_blake3: String,
    blob_size_bytes: u64,
    provider: String,
    source_id: String,
    origin_kind: String,
    origin_host: Option<String>,
    original_path: String,
    redacted_original_path: String,
    original_path_blake3: String,
    captured_at_ms: i64,
    source_mtime_ms: Option<i64>,
    source_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_storage: Option<RawMirrorContentStorage>,
    compression: RawMirrorCompressionEnvelope,
    encryption: RawMirrorEncryptionEnvelope,
    db_links: Vec<RawMirrorDbLink>,
    verification: RawMirrorVerificationRecord,
    manifest_blake3: Option<String>,
}

// Store codec tests route through `policy::capture` so test and production share
// a single capture and admission implementation.
#[cfg(test)]
pub fn capture_source_file(input: RawMirrorCaptureInput<'_>) -> Result<RawMirrorCaptureRecord> {
    capture_source_file_with_chunk_policy(
        input,
        RAW_MIRROR_CHUNK_THRESHOLD_BYTES,
        RAW_MIRROR_CHUNK_SIZE_BYTES,
    )
}

#[cfg(test)]
pub(crate) fn capture_source_file_with_chunk_policy(
    input: RawMirrorCaptureInput<'_>,
    chunk_threshold_bytes: u64,
    chunk_size_bytes: usize,
) -> Result<RawMirrorCaptureRecord> {
    policy::capture(
        input,
        chunk_threshold_bytes,
        chunk_size_bytes,
        policy::RawMirrorRetentionPolicy::from_env()?,
    )
}

pub fn merge_manifest_db_links(
    data_dir: &Path,
    manifest_relative_path: &str,
    links: &[RawMirrorDbLink],
) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let root = raw_mirror_root(data_dir);
    let _mutation_lock = acquire_raw_mirror_mutation_lock(&root)?;
    let manifest_path = raw_mirror_manifest_path_from_relative(&root, manifest_relative_path)?;
    merge_raw_mirror_manifest_db_links(&root, &manifest_path, links, None)
}

struct CopyToTempResult {
    temp_path: PathBuf,
    blob_blake3: String,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read only by chunk-preparation unit assertions")
    )]
    bytes_copied: u64,
}

struct PreparedRawMirrorContent {
    record: RawMirrorBlobRecord,
    files: Vec<CopyToTempResult>,
}

#[cfg(test)]
fn prepare_source_content(
    root: &Path,
    source_path: &Path,
    _temp_dir: &Path,
    source_metadata: &fs::Metadata,
    chunk_threshold_bytes: u64,
    chunk_size_bytes: usize,
) -> Result<PreparedRawMirrorContent> {
    policy::prepare_for_test(
        root,
        source_path,
        source_metadata,
        chunk_threshold_bytes,
        chunk_size_bytes,
    )
}

fn content_addressed_blob_is_verified(root: &Path, reference: &RawMirrorChunkRef) -> Result<bool> {
    let path = root.join(&reference.blob_relative_path);
    if let Some(parent) = path.parent()
        && raw_mirror_path_has_symlink_below_root(root, parent)
    {
        return Err(anyhow!(
            "refusing to use symlink raw mirror dir {}; raw mirror blob path {} contains a symlink",
            parent.display(),
            path.display()
        ));
    }
    if raw_mirror_path_has_symlink_below_root(root, &path) {
        return Err(anyhow!(
            "raw mirror blob path {} contains a symlink",
            path.display()
        ));
    }
    match raw_mirror_symlink_metadata(&path) {
        Ok(_) => {
            verify_existing_blob_reference(root, reference)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("stat raw mirror blob {}", path.display()))
        }
    }
}

pub(super) fn open_stable_source_file(
    source_path: &Path,
    expected_metadata: &fs::Metadata,
) -> Result<File> {
    // The producer can rotate a file after lstat. Do not follow a replacement
    // symlink or wait for a FIFO writer while the archive mutation lock is held.
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let source = raw_mirror_io("open_source", source_path, || options.open(source_path))
        .with_context(|| format!("open raw mirror source {}", source_path.display()))?;
    let opened_metadata = raw_mirror_tracked_io("fstat_source", source_path, || source.metadata())
        .with_context(|| format!("stat opened raw mirror source {}", source_path.display()))?;
    if !same_source_identity(expected_metadata, &opened_metadata) {
        return Err(anyhow!(
            "raw mirror source {} changed identity before capture",
            source_path.display()
        ));
    }
    let current_path_metadata = raw_mirror_symlink_metadata(source_path)
        .with_context(|| format!("restat raw mirror source {}", source_path.display()))?;
    if current_path_metadata.file_type().is_symlink() {
        return Err(anyhow!(
            "refusing to raw-mirror symlink source {}",
            source_path.display()
        ));
    }
    if !same_source_identity(expected_metadata, &current_path_metadata) {
        return Err(anyhow!(
            "raw mirror source {} changed identity before capture",
            source_path.display()
        ));
    }
    Ok(source)
}

#[cfg(unix)]
fn same_source_identity(expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    actual.is_file() && expected.dev() == actual.dev() && expected.ino() == actual.ino()
}

#[cfg(not(unix))]
fn same_source_identity(_expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
    actual.is_file()
}

#[cfg(unix)]
fn source_identity_token(metadata: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn source_identity_token(_metadata: &fs::Metadata) -> Option<String> {
    None
}

#[cfg(unix)]
fn source_change_time_ns(metadata: &fs::Metadata) -> Option<u128> {
    use std::os::unix::fs::MetadataExt;

    let seconds = u128::try_from(metadata.ctime()).ok()?;
    let nanoseconds = u128::try_from(metadata.ctime_nsec()).ok()?;
    Some(
        seconds
            .saturating_mul(1_000_000_000)
            .saturating_add(nanoseconds),
    )
}

#[cfg(not(unix))]
fn source_change_time_ns(_metadata: &fs::Metadata) -> Option<u128> {
    None
}

fn source_file_changed_during_capture(
    initial: &fs::Metadata,
    final_metadata: &fs::Metadata,
) -> bool {
    if !same_source_identity(initial, final_metadata) {
        return true;
    }
    if initial.len() != final_metadata.len() {
        return true;
    }
    if let (Some(initial_change), Some(final_change)) = (
        source_change_time_ns(initial),
        source_change_time_ns(final_metadata),
    ) && initial_change != final_change
    {
        return true;
    }
    match (initial.modified().ok(), final_metadata.modified().ok()) {
        (Some(initial_mtime), Some(final_mtime)) => initial_mtime != final_mtime,
        _ => false,
    }
}

fn source_path_changed_identity_during_capture(source_path: &Path, initial: &fs::Metadata) -> bool {
    match raw_mirror_symlink_metadata(source_path) {
        Ok(current) => current.file_type().is_symlink() || !same_source_identity(initial, &current),
        Err(_) => true,
    }
}

fn publish_content_addressed_temp(
    root: &Path,
    temp_path: &Path,
    final_path: &Path,
    expected_blake3: &str,
) -> Result<bool> {
    let expected_relative_path = raw_mirror_blob_relative_path(expected_blake3)
        .ok_or_else(|| anyhow!("computed invalid raw mirror blake3 digest"))?;
    if final_path != root.join(&expected_relative_path) {
        return Err(anyhow!(
            "raw mirror blob publish target {} is not the canonical path for {}",
            final_path.display(),
            expected_blake3
        ));
    }
    let temp_size_bytes = raw_mirror_symlink_metadata(temp_path)
        .with_context(|| format!("stat raw mirror temp {}", temp_path.display()))?
        .len();
    let reference = RawMirrorChunkRef {
        blob_relative_path: expected_relative_path,
        blob_blake3: expected_blake3.to_string(),
        blob_size_bytes: temp_size_bytes,
        encoding: None,
        content_blake3: None,
        content_size_bytes: None,
    };
    ensure_private_dir_descendant(
        root,
        final_path
            .parent()
            .ok_or_else(|| anyhow!("raw mirror blob path has no parent"))?,
    )?;
    match raw_mirror_symlink_metadata(final_path) {
        Ok(_) => {
            verify_existing_blob_reference(root, &reference)?;
            remove_temp_best_effort(temp_path);
            return Ok(true);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat raw mirror blob {}", final_path.display()));
        }
    }

    match raw_mirror_tracked_io("publish_blob", final_path, || {
        fs::hard_link(temp_path, final_path)
    }) {
        Ok(()) => {
            sync_file(final_path)?;
            sync_parent(final_path)?;
            remove_temp_best_effort(temp_path);
            Ok(false)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            verify_existing_blob_reference(root, &reference)?;
            remove_temp_best_effort(temp_path);
            Ok(true)
        }
        Err(err) => Err(anyhow!(
            "publish raw mirror blob {} from {}: {err}",
            final_path.display(),
            temp_path.display()
        )),
    }
}

fn publish_manifest_bytes_create_new(
    root: &Path,
    manifest_path: &Path,
    manifest_bytes: &[u8],
    blob_blake3: &str,
) -> Result<bool> {
    ensure_private_dir_descendant(
        root,
        manifest_path
            .parent()
            .ok_or_else(|| anyhow!("raw mirror manifest path has no parent"))?,
    )?;
    match raw_mirror_symlink_metadata(manifest_path) {
        Ok(_) => {
            verify_existing_manifest(root, manifest_path, blob_blake3)?;
            return Ok(true);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "inspect raw mirror manifest {} before publication",
                    manifest_path.display()
                )
            });
        }
    }

    let temp_dir = unique_capture_temp_dir(root);
    ensure_private_dir_descendant(root, &temp_dir)?;
    let temp_path = unique_temp_path(&temp_dir, "manifest");
    let mut temp = private_create_new_file(&temp_path)?;
    raw_mirror_tracked_io("write_manifest", &temp_path, || {
        temp.write_all(manifest_bytes)
    })
    .with_context(|| format!("write raw mirror manifest temp {}", temp_path.display()))?;
    sync_open_file_if_required(&temp, &temp_path, || {
        format!("sync raw mirror manifest temp {}", temp_path.display())
    })?;

    match raw_mirror_tracked_io("publish_manifest", manifest_path, || {
        fs::hard_link(&temp_path, manifest_path)
    }) {
        Ok(()) => {
            sync_file(manifest_path)?;
            sync_parent(manifest_path)?;
            remove_temp_best_effort(&temp_path);
            remove_empty_temp_dir_best_effort(&temp_dir);
            Ok(false)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            verify_existing_manifest(root, manifest_path, blob_blake3)?;
            remove_temp_best_effort(&temp_path);
            remove_empty_temp_dir_best_effort(&temp_dir);
            Ok(true)
        }
        Err(err) => Err(anyhow!(
            "publish raw mirror manifest {} from {}: {err}",
            manifest_path.display(),
            temp_path.display()
        )),
    }
}

fn merge_raw_mirror_manifest_db_links(
    root: &Path,
    manifest_path: &Path,
    links: &[RawMirrorDbLink],
    expected_blob_blake3: Option<&str>,
) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }

    // All callers hold this root's mutation file lock. A second process-wide
    // mutex held across the read/write used to stall unrelated mirrors behind
    // a slow filesystem without exposing the waiter or observing cancellation.
    if raw_mirror_path_has_symlink_below_root(root, manifest_path) {
        return Err(anyhow!("raw mirror manifest path contains a symlink"));
    }
    let mut manifest = read_raw_mirror_manifest(manifest_path)?;
    let expected_manifest_path =
        root.join(raw_mirror_manifest_relative_path(&manifest.manifest_id));
    if manifest_path != expected_manifest_path {
        return Err(anyhow!(
            "raw mirror manifest {} is not at its canonical path {}",
            manifest_path.display(),
            expected_manifest_path.display()
        ));
    }
    // Validate the snapshot already read. A second read both repeats metadata
    // work for every conversation and needlessly separates identity validation
    // from the descriptor whose links are being changed.
    validate_raw_mirror_manifest_contents(&manifest, &manifest.manifest_id)?;
    if let Some(expected_blob_blake3) = expected_blob_blake3
        && manifest.blob_blake3 != expected_blob_blake3
    {
        return Err(anyhow!(
            "existing raw mirror manifest {} points at blob {}, expected {}",
            manifest_path.display(),
            manifest.blob_blake3,
            expected_blob_blake3
        ));
    }

    let mut merged_links = manifest.db_links.clone();
    merged_links.extend_from_slice(links);
    let merged_links = unique_db_links(&merged_links);
    if merged_links == manifest.db_links {
        return Ok(());
    }

    manifest.db_links = merged_links;
    manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    if manifest_bytes.len() as u64 > RAW_MIRROR_MANIFEST_MAX_BYTES {
        return Err(anyhow!(
            "refusing to replace raw mirror manifest {} with {} bytes because the validation limit is {} bytes",
            manifest_path.display(),
            manifest_bytes.len(),
            RAW_MIRROR_MANIFEST_MAX_BYTES
        ));
    }
    // An already-linked conversation is a read-only no-op, including the
    // cross-process usage fence. Fence only an actual replacement.
    policy::note_mutation(root)?;
    replace_raw_mirror_bytes(root, manifest_path, &manifest_bytes)
}

fn replace_raw_mirror_bytes(
    root: &Path,
    manifest_path: &Path,
    manifest_bytes: &[u8],
) -> Result<()> {
    let previous_size = match raw_mirror_symlink_metadata(manifest_path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error).context("inspect raw mirror replacement size"),
    };
    let result = (|| -> Result<()> {
        ensure_private_dir_descendant(
            root,
            manifest_path
                .parent()
                .ok_or_else(|| anyhow!("raw mirror manifest path has no parent"))?,
        )?;
        let temp_dir = unique_capture_temp_dir(root);
        ensure_private_dir_descendant(root, &temp_dir)?;
        let temp_path = unique_temp_path(&temp_dir, "manifest-update");
        let mut temp = private_create_new_file(&temp_path)?;
        raw_mirror_tracked_io("write_manifest", &temp_path, || {
            temp.write_all(manifest_bytes)
        })
        .with_context(|| {
            format!(
                "write raw mirror manifest update temp {}",
                temp_path.display()
            )
        })?;
        sync_open_file_if_required(&temp, &temp_path, || {
            format!(
                "sync raw mirror manifest update temp {}",
                temp_path.display()
            )
        })?;
        drop(temp);

        raw_mirror_tracked_io("replace_manifest", manifest_path, || {
            fs::rename(&temp_path, manifest_path)
        })
        .with_context(|| {
            format!(
                "replace raw mirror manifest {} from {}",
                manifest_path.display(),
                temp_path.display()
            )
        })?;
        sync_parent(manifest_path)?;
        remove_empty_temp_dir_best_effort(&temp_dir);
        Ok(())
    })();
    if result.is_ok() {
        policy::record_file_size_change(root, previous_size, manifest_bytes.len() as u64);
    } else {
        // Failed replacement may leave retained staging bytes. Never reuse a
        // total that cannot account for the actual error outcome.
        policy::forget_measured_usage(root);
    }
    result
}

fn raw_mirror_manifest_path_from_relative(root: &Path, relative_path: &str) -> Result<PathBuf> {
    let relative = Path::new(relative_path);
    if relative.is_absolute() {
        return Err(anyhow!(
            "raw mirror manifest path must be relative: {relative_path}"
        ));
    }

    let mut normal_components = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => normal_components.push(part),
            _ => {
                return Err(anyhow!(
                    "raw mirror manifest path must use only normal relative components: {relative_path}"
                ));
            }
        }
    }

    if normal_components.len() != 2
        || normal_components[0] != std::ffi::OsStr::new("manifests")
        || Path::new(normal_components[1])
            .extension()
            .and_then(|ext| ext.to_str())
            != Some("json")
    {
        return Err(anyhow!(
            "raw mirror manifest path must match manifests/<id>.json: {relative_path}"
        ));
    }

    Ok(root.join(relative))
}

fn verify_existing_file(path: &Path, expected_blake3: &str) -> Result<()> {
    let metadata = raw_mirror_symlink_metadata(path)
        .with_context(|| format!("stat raw mirror blob {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow!(
            "refusing to read symlink raw mirror blob {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(anyhow!(
            "refusing to read non-file raw mirror blob {}",
            path.display()
        ));
    }
    let actual = file_blake3(path)?;
    if actual == expected_blake3 {
        Ok(())
    } else {
        Err(anyhow!(
            "raw mirror blob checksum mismatch for {}: observed blake3 {}, expected {}",
            path.display(),
            actual,
            expected_blake3
        ))
    }
}

fn verify_existing_manifest(root: &Path, path: &Path, expected_blob_blake3: &str) -> Result<()> {
    validated_existing_manifest(root, path, expected_blob_blake3).map(|_| ())
}

/// Read exactly one descriptor snapshot, then bind its canonical path,
/// self-checksum, derived identity, and source-content identity together.
/// Callers authorizing deletion must not validate one read and compare fields
/// from a later read of the same path.
fn validated_existing_manifest(
    root: &Path,
    path: &Path,
    expected_blob_blake3: &str,
) -> Result<RawMirrorManifestFile> {
    let parsed_manifest = read_raw_mirror_manifest(path)?;
    let expected_manifest_path = root.join(raw_mirror_manifest_relative_path(
        &parsed_manifest.manifest_id,
    ));
    if path != expected_manifest_path {
        return Err(anyhow!(
            "existing raw mirror manifest {} is not at its canonical path {}",
            path.display(),
            expected_manifest_path.display()
        ));
    }
    validate_raw_mirror_manifest_contents(&parsed_manifest, &parsed_manifest.manifest_id)?;
    if parsed_manifest.blob_blake3 != expected_blob_blake3 {
        return Err(anyhow!(
            "existing raw mirror manifest {} points at blob {}, expected {}",
            path.display(),
            parsed_manifest.blob_blake3,
            expected_blob_blake3
        ));
    }
    Ok(parsed_manifest)
}

fn read_raw_mirror_manifest(path: &Path) -> Result<RawMirrorManifestFile> {
    let metadata = raw_mirror_symlink_metadata(path)
        .with_context(|| format!("stat raw mirror manifest {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow!(
            "refusing to read symlink raw mirror manifest {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(anyhow!(
            "refusing to read non-file raw mirror manifest {}",
            path.display()
        ));
    }
    if metadata.len() > RAW_MIRROR_MANIFEST_MAX_BYTES {
        return Err(anyhow!(
            "refusing to read raw mirror manifest {} larger than {} bytes",
            path.display(),
            RAW_MIRROR_MANIFEST_MAX_BYTES
        ));
    }
    let mut file = open_stable_source_file(path, &metadata)?;
    read_raw_mirror_manifest_from_open_file(path, &mut file)
}

fn read_raw_mirror_manifest_from_open_file(
    path: &Path,
    file: &mut File,
) -> Result<RawMirrorManifestFile> {
    // A metadata check alone does not bound a file that grows before/during
    // reading. Read one sentinel byte beyond the limit, then reject before JSON
    // parsing rather than accepting a truncated prefix.
    let mut bytes = Vec::new();
    raw_mirror_io("read_manifest", path, || {
        file.take(RAW_MIRROR_MANIFEST_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
    })
    .with_context(|| format!("read raw mirror manifest {}", path.display()))?;
    if bytes.len() as u64 > RAW_MIRROR_MANIFEST_MAX_BYTES {
        anyhow::bail!(
            "refusing to read raw mirror manifest {} larger than {} bytes",
            path.display(),
            RAW_MIRROR_MANIFEST_MAX_BYTES
        );
    }
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parse raw mirror manifest {}", path.display()))
}

fn raw_mirror_root(data_dir: &Path) -> PathBuf {
    data_dir
        .join(RAW_MIRROR_ROOT_DIR)
        .join(RAW_MIRROR_VERSION_DIR)
}

fn ensure_raw_mirror_root(data_dir: &Path) -> Result<PathBuf> {
    let root_parent = data_dir.join(RAW_MIRROR_ROOT_DIR);
    ensure_private_dir(&root_parent)?;
    let root = root_parent.join(RAW_MIRROR_VERSION_DIR);
    ensure_private_dir(&root)?;
    Ok(root)
}

fn raw_mirror_blob_cache_key(
    input: &RawMirrorCaptureInput<'_>,
    source_metadata: &fs::Metadata,
    chunk_threshold_bytes: u64,
    chunk_size_bytes: usize,
) -> RawMirrorBlobCacheKey {
    RawMirrorBlobCacheKey {
        data_dir: input.data_dir.to_path_buf(),
        source_path: input.source_path.to_path_buf(),
        source_identity: source_identity_token(source_metadata),
        source_size_bytes: source_metadata.len(),
        source_mtime_ns: source_metadata.modified().ok().and_then(system_time_to_ns),
        source_change_time_ns: source_change_time_ns(source_metadata),
        source_sidecars_fingerprint: raw_mirror_source_sidecars_fingerprint(input.source_path),
        chunk_threshold_bytes,
        chunk_size_bytes,
    }
}

fn raw_mirror_source_sidecars_fingerprint(source_path: &Path) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut path = source_path.as_os_str().to_os_string();
        path.push(suffix);
        hasher.update(suffix.as_bytes());
        match raw_mirror_symlink_metadata(Path::new(&path)) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                let fingerprint = format!(
                    "{}:{}:{}:{};",
                    source_identity_token(&metadata)?,
                    metadata.len(),
                    metadata.modified().ok().and_then(system_time_to_ns)?,
                    source_change_time_ns(&metadata)?
                );
                hasher.update(fingerprint.as_bytes());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"absent;");
            }
            _ => return None,
        }
    }
    Some(hasher.finalize().to_hex().to_string())
}

fn raw_mirror_blob_cache_path(root: &Path, key: &RawMirrorBlobCacheKey) -> Option<PathBuf> {
    let source_key = serde_json::to_vec(&raw_mirror_blob_source_key(key)).ok()?;
    Some(
        root.join("capture-cache")
            .join(format!("{}.json", blake3::hash(&source_key).to_hex())),
    )
}

fn read_persisted_raw_mirror_blob_cache(
    root: &Path,
    key: &RawMirrorBlobCacheKey,
) -> Option<CachedRawMirrorBlobRecord> {
    read_persisted_raw_mirror_blob_cache_for_source(root, key)
        .filter(|entry| entry.cache_key == *key)
}

/// A previous capture may still certify immutable blobs after its source
/// changes. This lookup binds the source namespace, but does not authorize
/// reuse of source bytes: that requires the exact key check above.
fn read_persisted_raw_mirror_blob_cache_for_source(
    root: &Path,
    key: &RawMirrorBlobCacheKey,
) -> Option<CachedRawMirrorBlobRecord> {
    let path = raw_mirror_blob_cache_path(root, key)?;
    if raw_mirror_path_has_symlink_below_root(root, &path) {
        return None;
    }
    let metadata = raw_mirror_symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > RAW_MIRROR_MANIFEST_MAX_BYTES {
        return None;
    }
    let file = open_stable_source_file(&path, &metadata).ok()?;
    let mut bytes = Vec::new();
    raw_mirror_io("read_capture_cache", &path, || {
        file.take(RAW_MIRROR_MANIFEST_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
    })
    .ok()?;
    if bytes.len() as u64 > RAW_MIRROR_MANIFEST_MAX_BYTES {
        return None;
    }
    let persisted: PersistedRawMirrorBlobCache = serde_json::from_slice(&bytes).ok()?;
    if persisted.version != 1
        || raw_mirror_blob_source_key(&persisted.entry.cache_key) != raw_mirror_blob_source_key(key)
    {
        return None;
    }
    let entry_bytes = serde_json::to_vec(&persisted.entry).ok()?;
    if blake3::hash(&entry_bytes).to_hex().as_str() != persisted.entry_blake3 {
        return None;
    }
    Some(persisted.entry)
}

#[cfg(test)]
fn persist_raw_mirror_blob_cache(root: &Path, entry: &CachedRawMirrorBlobRecord) -> Result<()> {
    let path = raw_mirror_blob_cache_path(root, &entry.cache_key)
        .ok_or_else(|| anyhow!("raw mirror cache source path is not serializable"))?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("raw mirror cache has no parent"))?;
    ensure_private_dir_descendant(root, parent)?;
    if raw_mirror_path_has_symlink_below_root(root, &path) {
        return Err(anyhow!("raw mirror cache path contains a symlink"));
    }
    let entry_bytes = serde_json::to_vec(entry)?;
    let bytes = serde_json::to_vec(&PersistedRawMirrorBlobCache {
        version: 1,
        entry: entry.clone(),
        entry_blake3: blake3::hash(&entry_bytes).to_hex().to_string(),
    })?;
    if bytes.len() as u64 > RAW_MIRROR_MANIFEST_MAX_BYTES {
        return Err(anyhow!("raw mirror cache entry exceeds its size limit"));
    }
    let temporary = unique_temp_path(parent, "cache");
    let mut file = private_create_new_file(&temporary)?;
    file.write_all(&bytes)?;
    sync_open_file_if_required(&file, &temporary, || {
        "sync raw mirror capture cache".to_string()
    })?;
    drop(file);
    fs::rename(&temporary, &path)?;
    sync_parent(&path)?;
    Ok(())
}

#[cfg(all(test, unix))]
fn cached_raw_mirror_blob_record(
    key: &RawMirrorBlobCacheKey,
    root: &Path,
) -> Option<RawMirrorBlobRecord> {
    if !raw_mirror_blob_cache_key_is_strong(key) {
        return None;
    }
    let cache = BLOB_CAPTURE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let source_key = raw_mirror_blob_source_key(key);
    let cached = {
        let guard = cache.lock().ok()?;
        let cached = guard
            .get(&source_key)
            .filter(|entry| entry.cache_key == *key)
            .cloned();
        drop(guard);
        let cached = cached.or_else(|| read_persisted_raw_mirror_blob_cache(root, key))?;
        let mut guard = cache.lock().ok()?;
        if cached.cache_key != *key {
            guard.remove(&source_key);
            return None;
        }
        if raw_mirror_blob_relative_path(&cached.record.blob_blake3).is_none() {
            guard.remove(&source_key);
            return None;
        }
        cached
    };
    let record = cached.record.clone();

    if raw_mirror_stored_blob_fingerprints(root, &record)
        .is_some_and(|current| current == cached.stored_blob_fingerprints)
    {
        if !raw_mirror_blob_cache_source_is_current(key) {
            return None;
        }
        remember_cached_raw_mirror_blob_record(cache, cached);
        return Some(record);
    }

    match cached_raw_mirror_blob_record_is_verified(root, &record) {
        Ok(()) => {
            if !raw_mirror_blob_cache_source_is_current(key) {
                return None;
            }
            cache_raw_mirror_blob_record(key.clone(), record.clone());
            Some(record)
        }
        Err(err) => {
            let blob_relative_path = raw_mirror_blob_relative_path(&record.blob_blake3)?;
            let blob_path = root.join(blob_relative_path);
            tracing::warn!(
                path = %blob_path.display(),
                expected_blake3 = %record.blob_blake3,
                error = %err,
                "discarding raw mirror blob cache entry with mismatched content"
            );
            remove_cached_raw_mirror_blob_record_if_unchanged(cache, key, &record);
            None
        }
    }
}

fn raw_mirror_blob_cache_source_is_current(key: &RawMirrorBlobCacheKey) -> bool {
    raw_mirror_symlink_metadata(&key.source_path)
        .ok()
        .is_some_and(|metadata| {
            !metadata.file_type().is_symlink()
                && metadata.is_file()
                && source_identity_token(&metadata) == key.source_identity
                && metadata.len() == key.source_size_bytes
                && metadata.modified().ok().and_then(system_time_to_ns) == key.source_mtime_ns
                && source_change_time_ns(&metadata) == key.source_change_time_ns
                && raw_mirror_source_sidecars_fingerprint(&key.source_path)
                    == key.source_sidecars_fingerprint
        })
}

fn raw_mirror_stored_blob_fingerprints(
    root: &Path,
    record: &RawMirrorBlobRecord,
) -> Option<Vec<RawMirrorStoredBlobFingerprint>> {
    validate_raw_mirror_blob_record(record).ok()?;
    let mut references = vec![RawMirrorChunkRef {
        blob_relative_path: raw_mirror_blob_relative_path(&record.blob_blake3)?,
        blob_blake3: record.blob_blake3.clone(),
        blob_size_bytes: record.blob_size_bytes,
        encoding: None,
        content_blake3: None,
        content_size_bytes: None,
    }];
    if let Some(storage) = &record.content_storage {
        references.extend(storage.chunks.iter().cloned());
    }

    let mut seen = HashSet::new();
    let mut fingerprints = Vec::with_capacity(references.len());
    for reference in references {
        if raw_mirror_blob_relative_path(&reference.blob_blake3).as_deref()
            != Some(reference.blob_relative_path.as_str())
        {
            return None;
        }
        if !seen.insert(reference.blob_relative_path.clone()) {
            continue;
        }
        fingerprints.push(raw_mirror_stored_blob_fingerprint(root, &reference)?);
    }
    Some(fingerprints)
}

fn raw_mirror_stored_blob_fingerprint(
    root: &Path,
    reference: &RawMirrorChunkRef,
) -> Option<RawMirrorStoredBlobFingerprint> {
    if raw_mirror_blob_relative_path(&reference.blob_blake3).as_deref()
        != Some(reference.blob_relative_path.as_str())
    {
        return None;
    }
    let path = root.join(&reference.blob_relative_path);
    if raw_mirror_path_has_symlink_below_root(root, &path) {
        return None;
    }
    let metadata = raw_mirror_symlink_metadata(&path).ok()?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() != reference.blob_size_bytes
    {
        return None;
    }
    Some(RawMirrorStoredBlobFingerprint {
        blob_relative_path: reference.blob_relative_path.clone(),
        file_identity: source_identity_token(&metadata)?,
        size_bytes: metadata.len(),
        modified_ns: metadata.modified().ok().and_then(system_time_to_ns)?,
        change_time_ns: source_change_time_ns(&metadata)?,
    })
}

fn cached_raw_mirror_blob_record_is_verified(
    root: &Path,
    record: &RawMirrorBlobRecord,
) -> Result<()> {
    validate_raw_mirror_blob_record(record)?;
    let descriptor = RawMirrorChunkRef {
        blob_relative_path: raw_mirror_blob_relative_path(&record.blob_blake3)
            .ok_or_else(|| anyhow!("cached raw mirror blob has an invalid digest"))?,
        blob_blake3: record.blob_blake3.clone(),
        blob_size_bytes: record.blob_size_bytes,
        encoding: None,
        content_blake3: None,
        content_size_bytes: None,
    };
    if let Some(storage) = &record.content_storage {
        let bytes = read_bounded_raw_mirror_blob(root, &descriptor, RAW_MIRROR_MANIFEST_MAX_BYTES)?;
        let observed: RawMirrorContentStorage = serde_json::from_slice(&bytes)?;
        if &observed != storage {
            return Err(anyhow!(
                "cached raw mirror descriptor differs from its stored bytes"
            ));
        }
        let mut content_hasher = blake3::Hasher::new();
        for chunk in &storage.chunks {
            stream_verified_raw_mirror_chunk(root, chunk, |bytes| {
                content_hasher.update(bytes);
                Ok(())
            })?;
        }
        if content_hasher.finalize().to_hex().as_str() != record.source_content_blake3 {
            return Err(anyhow!(
                "cached raw mirror chunks do not reconstruct the source digest"
            ));
        }
    } else {
        verify_existing_blob_reference(root, &descriptor)?;
    }
    Ok(())
}

fn validate_raw_mirror_blob_record(record: &RawMirrorBlobRecord) -> Result<()> {
    if raw_mirror_blob_relative_path(&record.blob_blake3).is_none() {
        return Err(anyhow!("raw mirror cache has an invalid stored digest"));
    }
    if let Some(storage) = &record.content_storage {
        validate_raw_mirror_content_storage(storage)?;
        let bytes = serde_json::to_vec(storage)?;
        if bytes.len() as u64 > RAW_MIRROR_MANIFEST_MAX_BYTES
            || bytes.len() as u64 != record.blob_size_bytes
            || blake3::hash(&bytes).to_hex().as_str() != record.blob_blake3
            || storage.content_size_bytes != record.source_size_bytes
            || storage.content_blake3 != record.source_content_blake3
        {
            return Err(anyhow!(
                "raw mirror cache has inconsistent source or descriptor identity"
            ));
        }
    } else if record.source_content_blake3 != record.blob_blake3
        || record.source_size_bytes != record.blob_size_bytes
    {
        return Err(anyhow!(
            "raw mirror whole-blob cache has inconsistent source identity"
        ));
    }
    Ok(())
}

fn remove_cached_raw_mirror_blob_record_if_unchanged(
    cache: &Mutex<HashMap<RawMirrorBlobSourceKey, CachedRawMirrorBlobRecord>>,
    key: &RawMirrorBlobCacheKey,
    stale_record: &RawMirrorBlobRecord,
) {
    let source_key = raw_mirror_blob_source_key(key);
    if let Ok(mut guard) = cache.lock()
        && guard
            .get(&source_key)
            .is_some_and(|current| current.cache_key == *key && current.record == *stale_record)
    {
        guard.remove(&source_key);
    }
}

#[cfg(test)]
fn cache_raw_mirror_blob_record(key: RawMirrorBlobCacheKey, record: RawMirrorBlobRecord) {
    if !raw_mirror_blob_cache_key_is_strong(&key) {
        return;
    }
    let root = raw_mirror_root(&key.data_dir);
    let Some(stored_blob_fingerprints) = raw_mirror_stored_blob_fingerprints(&root, &record) else {
        return;
    };
    let cached = CachedRawMirrorBlobRecord {
        cache_key: key.clone(),
        record,
        stored_blob_fingerprints,
    };
    if let Err(error) = persist_raw_mirror_blob_cache(&root, &cached) {
        tracing::debug!(%error, "raw mirror capture cache was not persisted; capture remains valid");
    }
    let cache = BLOB_CAPTURE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    remember_cached_raw_mirror_blob_record(cache, cached);
}

fn remember_cached_raw_mirror_blob_record(
    cache: &Mutex<HashMap<RawMirrorBlobSourceKey, CachedRawMirrorBlobRecord>>,
    cached: CachedRawMirrorBlobRecord,
) {
    if let Ok(mut guard) = cache.lock() {
        let source_key = raw_mirror_blob_source_key(&cached.cache_key);
        if !guard.contains_key(&source_key)
            && guard.len() >= RAW_MIRROR_BLOB_CACHE_MAX_ENTRIES
            && let Some(evicted) = guard.keys().next().cloned()
        {
            guard.remove(&evicted);
        }
        guard.insert(source_key, cached);
    }
}

fn raw_mirror_blob_cache_key_is_strong(key: &RawMirrorBlobCacheKey) -> bool {
    key.source_identity.is_some()
        && key.source_mtime_ns.is_some()
        && key.source_change_time_ns.is_some()
        && key.source_sidecars_fingerprint.is_some()
}

fn raw_mirror_blob_source_key(key: &RawMirrorBlobCacheKey) -> RawMirrorBlobSourceKey {
    RawMirrorBlobSourceKey {
        data_dir: key.data_dir.clone(),
        source_path: key.source_path.clone(),
    }
}

fn raw_mirror_blob_relative_path(blob_blake3: &str) -> Option<String> {
    if blob_blake3.len() != 64 || !blob_blake3.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let lower = blob_blake3.to_ascii_lowercase();
    Some(format!(
        "blobs/{}/{}/{}.{}",
        RAW_MIRROR_HASH_ALGORITHM,
        &lower[..2],
        lower,
        RAW_MIRROR_BLOB_EXTENSION
    ))
}

fn raw_mirror_chunk_content_size(chunk: &RawMirrorChunkRef) -> u64 {
    chunk.content_size_bytes.unwrap_or(chunk.blob_size_bytes)
}

fn raw_mirror_chunk_content_hash(chunk: &RawMirrorChunkRef) -> &str {
    chunk
        .content_blake3
        .as_deref()
        .unwrap_or(&chunk.blob_blake3)
}

fn validate_raw_mirror_chunk_encoding(chunk: &RawMirrorChunkRef, version_two: bool) -> Result<()> {
    match (
        chunk.encoding.as_deref(),
        chunk.content_blake3.as_deref(),
        chunk.content_size_bytes,
    ) {
        (None, None, None) if !version_two => Ok(()),
        (Some(encoding @ ("none" | "zstd")), Some(digest), Some(size)) if version_two => {
            if size == 0
                || size > crate::raw_mirror::codec::MAX_DECODED_CHUNK_BYTES as u64
                || raw_mirror_blob_relative_path(digest).is_none()
            {
                return Err(anyhow!(
                    "raw mirror chunk has invalid decoded content metadata"
                ));
            }
            if encoding == "none" && (size != chunk.blob_size_bytes || digest != chunk.blob_blake3)
            {
                return Err(anyhow!(
                    "plain raw mirror chunk has conflicting content identity"
                ));
            }
            if encoding == "zstd"
                && (chunk.blob_size_bytes == 0
                    || chunk.blob_size_bytes
                        > crate::raw_mirror::codec::MAX_ENCODED_CHUNK_BYTES as u64)
            {
                return Err(anyhow!("raw mirror encoded chunk exceeds its bounded size"));
            }
            Ok(())
        }
        _ => Err(anyhow!(
            "raw mirror chunk encoding metadata is unsupported or incomplete"
        )),
    }
}

/// Kinds whose chunks each declare an encoding and the digest of their content.
fn encodes_each_chunk(kind: &str) -> bool {
    matches!(
        kind,
        RAW_MIRROR_FIXED_CHUNKS_V2_KIND | RAW_MIRROR_CONTENT_CHUNKS_KIND
    )
}

fn validate_raw_mirror_content_storage(storage: &RawMirrorContentStorage) -> Result<()> {
    let version_two = match storage.kind.as_str() {
        RAW_MIRROR_FIXED_CHUNKS_KIND => false,
        kind if encodes_each_chunk(kind) => true,
        _ => return Err(anyhow!("unsupported raw mirror content-storage version")),
    };
    if storage.content_hash_algorithm != RAW_MIRROR_HASH_ALGORITHM
        || storage.chunk_size_bytes == 0
        || storage.chunks.is_empty()
        || raw_mirror_blob_relative_path(&storage.content_blake3).is_none()
        || (version_two
            && storage.chunk_size_bytes > crate::raw_mirror::codec::MAX_DECODED_CHUNK_BYTES as u64)
    {
        return Err(anyhow!(
            "raw mirror fixed-chunk storage metadata is invalid"
        ));
    }
    // Chunks cut by content differ in size; `chunk_size_bytes` is their limit.
    let equal_sizes = storage.kind != RAW_MIRROR_CONTENT_CHUNKS_KIND;
    let mut content_size_bytes = 0_u64;
    for (index, chunk) in storage.chunks.iter().enumerate() {
        validate_raw_mirror_chunk_encoding(chunk, version_two)?;
        let expected_chunk_path = raw_mirror_blob_relative_path(&chunk.blob_blake3)
            .ok_or_else(|| anyhow!("raw mirror chunk has an invalid digest"))?;
        let size = raw_mirror_chunk_content_size(chunk);
        let is_last = index + 1 == storage.chunks.len();
        if chunk.blob_relative_path != expected_chunk_path
            || chunk.blob_size_bytes == 0
            || size == 0
            || size > storage.chunk_size_bytes
            || (equal_sizes && !is_last && size != storage.chunk_size_bytes)
        {
            return Err(anyhow!("raw mirror fixed-chunk entry is invalid"));
        }
        content_size_bytes = content_size_bytes
            .checked_add(size)
            .ok_or_else(|| anyhow!("raw mirror fixed-chunk sizes overflow the source size"))?;
    }
    if content_size_bytes != storage.content_size_bytes {
        return Err(anyhow!(
            "raw mirror fixed-chunk sizes do not reconstruct the source size"
        ));
    }
    Ok(())
}

/// Validate the versioned chunk contract without reading evidence bytes. Doctor
/// uses this only for bounded metadata inventory, never as a verification proof.
pub(crate) fn validate_content_storage_metadata(storage: &Value) -> Result<()> {
    let storage: RawMirrorContentStorage = serde_json::from_value(storage.clone())
        .context("parse raw mirror content-storage metadata")?;
    validate_raw_mirror_content_storage(&storage)
}

fn raw_mirror_manifest_blob_references(
    manifest: &RawMirrorManifestFile,
) -> Result<Vec<RawMirrorChunkRef>> {
    let version_two = manifest
        .content_storage
        .as_ref()
        .is_some_and(|storage| encodes_each_chunk(&storage.kind));
    let expected_compression = if version_two { "per_chunk" } else { "none" };
    if manifest.compression.state != expected_compression
        || manifest.compression.algorithm.is_some()
        || manifest
            .compression
            .uncompressed_size_bytes
            .is_some_and(|size| size != manifest.source_size_bytes)
        || (version_two
            && manifest.compression.uncompressed_size_bytes != Some(manifest.source_size_bytes))
        || manifest.encryption.state != "none"
        || manifest.encryption.algorithm.is_some()
        || manifest.encryption.key_id.is_some()
        || manifest.encryption.envelope_version.is_some()
    {
        return Err(anyhow!(
            "raw mirror compression or encryption envelope is unsupported or inconsistent"
        ));
    }
    let expected_descriptor_path = raw_mirror_blob_relative_path(&manifest.blob_blake3)
        .ok_or_else(|| anyhow!("raw mirror manifest has an invalid blob digest"))?;
    if manifest.blob_relative_path != expected_descriptor_path {
        return Err(anyhow!(
            "raw mirror manifest blob path does not match its digest"
        ));
    }

    let descriptor = RawMirrorChunkRef {
        blob_relative_path: manifest.blob_relative_path.clone(),
        blob_blake3: manifest.blob_blake3.clone(),
        blob_size_bytes: manifest.blob_size_bytes,
        encoding: None,
        content_blake3: None,
        content_size_bytes: None,
    };
    let Some(storage) = manifest.content_storage.as_ref() else {
        if manifest.source_size_bytes != manifest.blob_size_bytes {
            return Err(anyhow!(
                "whole-blob raw mirror source size does not match blob size"
            ));
        }
        if manifest
            .verification
            .content_blake3
            .as_deref()
            .is_some_and(|digest| digest != manifest.blob_blake3)
        {
            return Err(anyhow!(
                "whole-blob raw mirror content digest does not match blob digest"
            ));
        }
        return Ok(vec![descriptor]);
    };

    validate_raw_mirror_content_storage(storage)?;
    if storage.content_size_bytes != manifest.source_size_bytes
        || manifest.verification.content_blake3.as_deref() != Some(storage.content_blake3.as_str())
    {
        return Err(anyhow!(
            "raw mirror fixed-chunk storage metadata is invalid"
        ));
    }
    let descriptor_bytes = serde_json::to_vec(storage)?;
    if descriptor_bytes.len() as u64 != manifest.blob_size_bytes
        || blake3::hash(&descriptor_bytes).to_hex().as_str() != manifest.blob_blake3.as_str()
    {
        return Err(anyhow!(
            "raw mirror fixed-chunk descriptor does not match the manifest blob"
        ));
    }

    let mut references = Vec::with_capacity(storage.chunks.len() + 1);
    references.push(descriptor);
    references.extend(storage.chunks.iter().cloned());
    Ok(references)
}

/// A legacy whole blob stays on disk; only one bounded compressed chunk is
/// decoded at a time. Retention uses this after verifying both capture proofs.
enum RawMirrorChunkReader {
    Plain(File),
    Decoded(Cursor<Vec<u8>>),
}

impl Read for RawMirrorChunkReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(file) => file.read(bytes),
            Self::Decoded(bytes_reader) => bytes_reader.read(bytes),
        }
    }
}

impl Seek for RawMirrorChunkReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::Plain(file) => file.seek(position),
            Self::Decoded(bytes_reader) => bytes_reader.seek(position),
        }
    }
}

fn open_raw_mirror_blob_file(root: &Path, reference: &RawMirrorChunkRef) -> Result<File> {
    validate_existing_blob_metadata(root, reference)?;
    let path = root.join(&reference.blob_relative_path);
    let metadata = raw_mirror_symlink_metadata(&path)?;
    let file = open_stable_source_file(&path, &metadata)?;
    if file.metadata()?.len() != reference.blob_size_bytes {
        return Err(anyhow!("raw mirror blob changed size while opening"));
    }
    Ok(file)
}

fn read_bounded_raw_mirror_blob(
    root: &Path,
    reference: &RawMirrorChunkRef,
    maximum: u64,
) -> Result<Vec<u8>> {
    if reference.blob_size_bytes > maximum {
        return Err(anyhow!("raw mirror blob exceeds the bounded read size"));
    }
    let file = open_raw_mirror_blob_file(root, reference)?;
    let mut reader = file.take(reference.blob_size_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        raw_mirror_checkpoint()?;
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if (bytes.len() as u64).saturating_add(read as u64) > reference.blob_size_bytes {
            return Err(anyhow!("raw mirror blob grew past its recorded size"));
        }
        bytes
            .try_reserve(read)
            .context("reserve bounded raw mirror blob buffer")?;
        bytes.extend_from_slice(&buffer[..read]);
    }
    if bytes.len() as u64 != reference.blob_size_bytes
        || blake3::hash(&bytes).to_hex().as_str() != reference.blob_blake3
    {
        return Err(anyhow!(
            "raw mirror blob has the wrong stored size or digest"
        ));
    }
    Ok(bytes)
}

fn open_raw_mirror_chunk_reader(
    root: &Path,
    chunk: &RawMirrorChunkRef,
) -> Result<RawMirrorChunkReader> {
    validate_raw_mirror_chunk_encoding(chunk, chunk.encoding.is_some())?;
    if chunk.encoding.as_deref() != Some("zstd") {
        return open_raw_mirror_blob_file(root, chunk).map(RawMirrorChunkReader::Plain);
    }
    let stored = read_bounded_raw_mirror_blob(
        root,
        chunk,
        crate::raw_mirror::codec::MAX_ENCODED_CHUNK_BYTES as u64,
    )?;
    let decoded =
        crate::raw_mirror::codec::decode_chunk(&stored, raw_mirror_chunk_content_size(chunk))?;
    if blake3::hash(&decoded).to_hex().as_str() != raw_mirror_chunk_content_hash(chunk) {
        return Err(anyhow!(
            "raw mirror decoded chunk failed content verification"
        ));
    }
    Ok(RawMirrorChunkReader::Decoded(Cursor::new(decoded)))
}

fn stream_verified_raw_mirror_chunk(
    root: &Path,
    chunk: &RawMirrorChunkRef,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let chunk_path = root.join(&chunk.blob_relative_path);
    let mut reader = open_raw_mirror_chunk_reader(root, chunk)?;
    let mut chunk_hasher = blake3::Hasher::new();
    let mut observed_chunk_bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = raw_mirror_io("read_decoded_chunk", &chunk_path, || {
            reader.read(&mut buffer)
        })?;
        if read == 0 {
            break;
        }
        observed_chunk_bytes = observed_chunk_bytes
            .checked_add(read as u64)
            .ok_or_else(|| anyhow!("raw mirror decoded size overflow"))?;
        if observed_chunk_bytes > raw_mirror_chunk_content_size(chunk) {
            return Err(anyhow!(
                "raw mirror chunk exceeds its recorded decoded size"
            ));
        }
        chunk_hasher.update(&buffer[..read]);
        consume(&buffer[..read])?;
    }
    if observed_chunk_bytes != raw_mirror_chunk_content_size(chunk)
        || chunk_hasher.finalize().to_hex().as_str() != raw_mirror_chunk_content_hash(chunk)
    {
        return Err(anyhow!(
            "raw mirror chunk {} failed content verification",
            chunk_path.display()
        ));
    }
    Ok(())
}

fn stream_verified_raw_mirror_content(
    root: &Path,
    manifest: &RawMirrorManifestFile,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
) -> Result<RawMirrorVerifiedCapture> {
    let references = raw_mirror_manifest_blob_references(manifest)?;
    let (chunks, kind, expected_content) = if let Some(storage) = &manifest.content_storage {
        let descriptor_bytes =
            read_bounded_raw_mirror_blob(root, &references[0], RAW_MIRROR_MANIFEST_MAX_BYTES)?;
        let descriptor: RawMirrorContentStorage = serde_json::from_slice(&descriptor_bytes)
            .context("parse raw mirror chunk descriptor")?;
        if &descriptor != storage {
            return Err(anyhow!(
                "raw mirror chunk descriptor disagrees with its manifest"
            ));
        }
        (
            storage.chunks.as_slice(),
            storage.kind.as_str(),
            storage.content_blake3.as_str(),
        )
    } else {
        (
            references.as_slice(),
            "whole_blob_v1",
            manifest.blob_blake3.as_str(),
        )
    };

    let mut content_hasher = blake3::Hasher::new();
    let mut content_size_bytes = 0_u64;
    let mut stored_paths = HashSet::new();
    stored_paths.insert(manifest.blob_relative_path.clone());
    let mut stored_bytes = manifest.blob_size_bytes;
    let mut stored_blobs = vec![(manifest.blob_blake3.clone(), manifest.blob_size_bytes)];
    for chunk in chunks {
        stream_verified_raw_mirror_chunk(root, chunk, |bytes| {
            content_hasher.update(bytes);
            consume(bytes)
        })?;
        content_size_bytes =
            content_size_bytes.saturating_add(raw_mirror_chunk_content_size(chunk));
        if stored_paths.insert(chunk.blob_relative_path.clone()) {
            stored_bytes = stored_bytes.saturating_add(chunk.blob_size_bytes);
            stored_blobs.push((chunk.blob_blake3.clone(), chunk.blob_size_bytes));
        }
    }
    let observed_content_blake3 = content_hasher.finalize().to_hex().to_string();
    if content_size_bytes != manifest.source_size_bytes
        || observed_content_blake3 != expected_content
    {
        return Err(anyhow!(
            "raw mirror chunks do not reconstruct the recorded source content"
        ));
    }
    Ok(RawMirrorVerifiedCapture {
        storage_kind: kind.to_string(),
        source_content_blake3: expected_content.to_string(),
        source_size_bytes: content_size_bytes,
        stored_blob_count: stored_paths.len(),
        stored_bytes,
        stored_blobs,
        chunk_count: chunks.len(),
    })
}

pub(crate) fn read_source_bytes(data_dir: &Path, manifest_id: &str) -> Result<Vec<u8>> {
    let root = raw_mirror_root(data_dir);
    let manifest = read_validated_raw_mirror_manifest(&root, manifest_id)?;
    let mut content = Vec::new();
    stream_verified_raw_mirror_content(&root, &manifest, |bytes| {
        content
            .try_reserve(bytes.len())
            .context("reserve reconstructed raw mirror content")?;
        content.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok(content)
}

pub(crate) fn verify_source_capture(
    data_dir: &Path,
    manifest_id: &str,
) -> Result<RawMirrorVerifiedCapture> {
    let root = raw_mirror_root(data_dir);
    let manifest = read_validated_raw_mirror_manifest(&root, manifest_id)?;
    stream_verified_raw_mirror_content(&root, &manifest, |_| Ok(()))
}

fn read_validated_raw_mirror_manifest(
    root: &Path,
    manifest_id: &str,
) -> Result<RawMirrorManifestFile> {
    let manifest_relative_path = raw_mirror_manifest_relative_path(manifest_id);
    let manifest_path = raw_mirror_manifest_path_from_relative(root, &manifest_relative_path)?;
    if raw_mirror_path_has_symlink_below_root(root, &manifest_path) {
        return Err(anyhow!("raw mirror manifest path contains a symlink"));
    }
    let manifest = read_raw_mirror_manifest(&manifest_path)?;
    validate_raw_mirror_manifest_contents(&manifest, manifest_id)?;
    Ok(manifest)
}

fn validate_raw_mirror_manifest_contents(
    manifest: &RawMirrorManifestFile,
    expected_manifest_id: &str,
) -> Result<Vec<RawMirrorChunkRef>> {
    let expected_manifest_checksum = raw_mirror_manifest_blake3(manifest);
    let expected_original_path_blake3 = raw_mirror_original_path_blake3(&manifest.original_path);
    let derived_manifest_id = raw_mirror_manifest_id(
        &manifest.provider,
        &manifest.source_id,
        &manifest.origin_kind,
        manifest.origin_host.as_deref(),
        &manifest.original_path_blake3,
        &manifest.blob_blake3,
    );
    if manifest.manifest_id != expected_manifest_id
        || manifest.manifest_id != derived_manifest_id
        || manifest.original_path_blake3 != expected_original_path_blake3
        || manifest.manifest_kind != RAW_MIRROR_MANIFEST_KIND
        || manifest.schema_version != RAW_MIRROR_SCHEMA_VERSION
        || manifest.blob_hash_algorithm != RAW_MIRROR_HASH_ALGORITHM
        || manifest.manifest_blake3.as_deref() != Some(expected_manifest_checksum.as_str())
    {
        return Err(anyhow!(
            "raw mirror manifest identity or checksum is invalid"
        ));
    }
    raw_mirror_manifest_blob_references(manifest)
        .context("raw mirror manifest storage metadata is invalid")
}

fn verify_existing_blob_reference(root: &Path, reference: &RawMirrorChunkRef) -> Result<()> {
    validate_existing_blob_metadata(root, reference)?;
    verify_existing_file(
        &root.join(&reference.blob_relative_path),
        &reference.blob_blake3,
    )
}

fn validate_existing_blob_metadata(root: &Path, reference: &RawMirrorChunkRef) -> Result<()> {
    let expected_relative_path = raw_mirror_blob_relative_path(&reference.blob_blake3)
        .ok_or_else(|| anyhow!("raw mirror blob reference has an invalid digest"))?;
    if reference.blob_relative_path != expected_relative_path {
        return Err(anyhow!(
            "raw mirror blob reference path does not match its digest"
        ));
    }
    let path = root.join(&reference.blob_relative_path);
    if raw_mirror_path_has_symlink_below_root(root, &path) {
        return Err(anyhow!(
            "raw mirror blob path {} contains a symlink",
            path.display()
        ));
    }
    let metadata = raw_mirror_symlink_metadata(&path)
        .with_context(|| format!("stat raw mirror blob {}", path.display()))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() != reference.blob_size_bytes
    {
        return Err(anyhow!(
            "raw mirror blob {} is missing, unsafe, or has the wrong size",
            path.display()
        ));
    }
    Ok(())
}

fn raw_mirror_path_has_symlink_below_root(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    // bet45: a NONEXISTENT root is not a symlink — first-use callers (e.g.
    // acquiring the mutation lock before the mirror root has ever been
    // created) must not be refused with a misleading symlink error. This
    // mirrors the component walk below, where NotFound => false. Any other
    // metadata error stays fail-closed.
    match raw_mirror_symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() => return true,
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    }
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return true;
        };
        current.push(part);
        match raw_mirror_symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

fn raw_mirror_manifest_relative_path(manifest_id: &str) -> String {
    format!("manifests/{manifest_id}.json")
}

fn raw_mirror_original_path_blake3(original_path: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"doctor-raw-mirror-original-path-v1");
    hasher.update(&[0]);
    hasher.update(original_path.as_bytes());
    hasher.finalize().to_hex().to_string()
}

fn raw_mirror_manifest_id(
    provider: &str,
    source_id: &str,
    origin_kind: &str,
    origin_host: Option<&str>,
    original_path_blake3: &str,
    blob_blake3: &str,
) -> String {
    canonical_blake3(
        "doctor-raw-mirror-manifest-id-v1",
        json!({
            "provider": provider,
            "source_id": source_id,
            "origin_kind": origin_kind,
            "origin_host": origin_host,
            "original_path_blake3": original_path_blake3,
            "blob_blake3": blob_blake3,
        }),
    )
}

fn raw_mirror_manifest_blake3(manifest: &RawMirrorManifestFile) -> String {
    let mut value = serde_json::to_value(manifest).unwrap_or_default();
    if let Value::Object(map) = &mut value {
        map.remove("manifest_blake3");
    }
    canonical_blake3("doctor-raw-mirror-manifest-v1", value)
}

fn canonical_blake3(prefix: &str, value: Value) -> String {
    let encoded = serde_json::to_vec(&canonical_json_value(value)).unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(prefix.as_bytes());
    hasher.update(&[0]);
    hasher.update(&encoded);
    format!("{prefix}-{}", hasher.finalize().to_hex())
}

fn canonical_json_value(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonical_json_value).collect()),
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut canonical = serde_json::Map::new();
            for (key, value) in entries {
                canonical.insert(key, canonical_json_value(value));
            }
            Value::Object(canonical)
        }
        other => other,
    }
}

fn unique_db_links(links: &[RawMirrorDbLink]) -> Vec<RawMirrorDbLink> {
    let mut dedup = links.to_vec();
    dedup.sort_by(|left, right| {
        (
            left.conversation_id,
            left.message_count,
            left.started_at_ms,
            left.source_path.as_deref().unwrap_or(""),
        )
            .cmp(&(
                right.conversation_id,
                right.message_count,
                right.started_at_ms,
                right.source_path.as_deref().unwrap_or(""),
            ))
    });
    dedup.dedup();
    dedup
}

fn file_blake3(path: &Path) -> Result<String> {
    let expected_metadata = raw_mirror_symlink_metadata(path)
        .with_context(|| format!("stat {} before hashing", path.display()))?;
    if expected_metadata.file_type().is_symlink() || !expected_metadata.is_file() {
        return Err(anyhow!(
            "refusing to hash non-regular raw mirror file {}",
            path.display()
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    configure_lock_open_options(&mut options);
    let mut file = raw_mirror_io("open_blob", path, || options.open(path))
        .with_context(|| format!("open {}", path.display()))?;
    let opened_metadata = raw_mirror_tracked_io("fstat_blob", path, || file.metadata())
        .with_context(|| format!("stat opened raw mirror file {}", path.display()))?;
    let current_path_metadata = raw_mirror_symlink_metadata(path)
        .with_context(|| format!("restat raw mirror file {}", path.display()))?;
    if current_path_metadata.file_type().is_symlink()
        || !same_source_identity(&expected_metadata, &opened_metadata)
        || !same_source_identity(&opened_metadata, &current_path_metadata)
    {
        return Err(anyhow!(
            "raw mirror file {} changed identity while being opened for hashing",
            path.display()
        ));
    }
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = raw_mirror_io("hash_blob_read", path, || file.read(&mut buffer))
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    raw_mirror_io("create_dir", path, || create_private_dir_all(path))
        .with_context(|| format!("create raw mirror dir {}", path.display()))?;
    let metadata = raw_mirror_symlink_metadata(path)
        .with_context(|| format!("stat raw mirror dir {}", path.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(anyhow!(
            "refusing to use symlink raw mirror dir {}",
            path.display()
        ));
    }
    if !file_type.is_dir() {
        return Err(anyhow!(
            "refusing to use non-directory raw mirror path {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o700 {
            set_private_dir_permissions(path)?;
        }
    }
    #[cfg(not(unix))]
    {
        set_private_dir_permissions(path)?;
    }
    Ok(())
}

fn ensure_private_dir_descendant(root: &Path, path: &Path) -> Result<()> {
    let relative = path.strip_prefix(root).with_context(|| {
        format!(
            "raw mirror private dir {} is not under root {}",
            path.display(),
            root.display()
        )
    })?;

    if let Some(root_parent) = root.parent() {
        ensure_private_dir(root_parent)?;
    }
    ensure_private_dir(root)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                ensure_private_dir(&current)?;
            }
            Component::CurDir => {}
            _ => {
                return Err(anyhow!(
                    "raw mirror private dir contains non-normal component: {}",
                    path.display()
                ));
            }
        }
    }

    Ok(())
}

fn private_create_new_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    set_private_create_file_mode(&mut options);
    let file = raw_mirror_tracked_io("create_file", path, || options.open(path))
        .with_context(|| format!("create raw mirror file {}", path.display()))?;
    Ok(file)
}

#[cfg(unix)]
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn set_private_create_file_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.mode(0o600);
}

#[cfg(not(unix))]
fn set_private_create_file_mode(_options: &mut OpenOptions) {}

fn sync_open_file_if_required(
    message_file: &File,
    path: &Path,
    context: impl FnOnce() -> String,
) -> Result<()> {
    if !raw_mirror_fsync_enabled() {
        return Ok(());
    }
    raw_mirror_tracked_io("sync_file", path, || message_file.sync_all()).with_context(context)
}

fn sync_file(path: &Path) -> Result<()> {
    if !raw_mirror_fsync_enabled() {
        return Ok(());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.write(true);
    let file = raw_mirror_tracked_io("open_file_for_sync", path, || options.open(path))
        .with_context(|| format!("open raw mirror file {} for sync", path.display()))?;
    raw_mirror_tracked_io("sync_file", path, || file.sync_all())
        .with_context(|| format!("sync raw mirror file {}", path.display()))
}

fn sync_parent(path: &Path) -> Result<()> {
    if !raw_mirror_fsync_enabled() {
        return Ok(());
    }
    sync_parent_unconditionally(path)
}

#[cfg(not(windows))]
fn sync_parent_unconditionally(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let directory = raw_mirror_tracked_io("open_parent_for_sync", parent, || File::open(parent))
        .with_context(|| format!("open raw mirror parent {} for sync", parent.display()))?;
    raw_mirror_tracked_io("sync_parent", parent, || directory.sync_all())
        .with_context(|| format!("sync raw mirror parent {}", parent.display()))
}

#[cfg(windows)]
fn sync_parent_unconditionally(_path: &Path) -> Result<()> {
    Ok(())
}

fn unique_temp_path(dir: &Path, label: &str) -> PathBuf {
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    dir.join(format!(
        ".{label}.{}.{}.{}.tmp",
        std::process::id(),
        nanos,
        nonce
    ))
}

fn unique_capture_temp_dir(root: &Path) -> PathBuf {
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    root.join("tmp").join(format!(
        "capture.{}.{}.{}",
        std::process::id(),
        nanos,
        nonce
    ))
}

/// Whether the file was there and is gone now.
fn remove_temp_best_effort(path: &Path) -> bool {
    let removed = raw_mirror_tracked_io("remove_temp_file", path, || fs::remove_file(path));
    if let Err(err) = &removed {
        tracing::debug!(
            path = %path.display(),
            error = %err,
            "failed to remove raw mirror temp file"
        );
    }
    removed.is_ok()
}

fn remove_empty_temp_dir_best_effort(path: &Path) {
    if let Err(err) = raw_mirror_tracked_io("remove_temp_dir", path, || fs::remove_dir(path)) {
        tracing::debug!(
            path = %path.display(),
            error = %err,
            "failed to remove raw mirror temp directory"
        );
    }
}

fn redacted_original_path(provider: &str, source_path: &Path) -> String {
    let file_name = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    format!("[{provider}]/{file_name}")
}

fn now_ms() -> i64 {
    system_time_to_ms(SystemTime::now()).unwrap_or(0)
}

fn system_time_to_ms(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

fn system_time_to_ns(time: SystemTime) -> Option<u128> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    raw_mirror_tracked_io("set_dir_permissions", path, || {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    })
    .with_context(|| format!("set raw mirror dir permissions {}", path.display()))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod codec_store_tests {
    include!("codec_store_tests.rs");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct RawMirrorTraceBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for RawMirrorTraceBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn gh538_capture_and_link_publication_trace_real_operation_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let source = temp.path().join("session.jsonl");
        let original = b"{\"message\":\"diagnose publication without losing recovery evidence\"}\n";
        fs::write(&source, original)?;
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = RawMirrorTraceBuffer(Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let completed = Arc::new(AtomicU64::new(0));
        let progress = Arc::clone(&completed);
        let record = tracing::subscriber::with_default(subscriber, || -> Result<_> {
            // Other tests install scoped subscribers concurrently, and one of
            // them can recompute the global level and callsite interest from a
            // dispatcher list that predates this one, which silently drops the
            // TRACE events below. Recompute them with this subscriber in place,
            // as the other tracing-capture tests in this crate do.
            tracing::callsite::rebuild_interest_cache();
            let _observer = observe_raw_mirror_io(
                Arc::new(move || {
                    progress.fetch_add(1, Ordering::Relaxed);
                }),
                Arc::new(|| false),
            );
            let record = policy::capture_default(
                RawMirrorCaptureInput {
                    data_dir: &data,
                    provider: "codex",
                    source_id: "local",
                    origin_kind: "local",
                    origin_host: None,
                    source_path: &source,
                    db_links: &[],
                },
                policy::RawMirrorRetentionPolicy {
                    max_bytes: 1024 * 1024,
                    min_free_bytes: 0,
                },
            )?;
            merge_manifest_db_links(
                &data,
                &record.manifest_relative_path,
                &[RawMirrorDbLink {
                    conversation_id: Some(538),
                    message_count: Some(1),
                    source_path: Some(source.display().to_string()),
                    started_at_ms: None,
                }],
            )?;
            // Exercise the actual directory flush without changing process-wide
            // CASS_RAW_MIRROR_FSYNC or requiring any test-only filesystem path.
            sync_parent_unconditionally(
                &raw_mirror_root(&data).join(&record.manifest_relative_path),
            )?;
            Ok(record)
        })?;
        let log = String::from_utf8(bytes.lock().unwrap().clone())?;
        let events = log
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let observed = |operation: &str, path: &Path| {
            events.iter().any(|event| {
                event["fields"]["operation"] == operation
                    && event["fields"]["path"] == path.display().to_string()
            })
        };
        let root = raw_mirror_root(&data);
        let manifest = root.join(&record.manifest_relative_path);
        assert!(observed("fstat_source", &source));
        assert!(observed(
            "fstat_mutation_lock",
            &root.join(RAW_MIRROR_MUTATION_LOCK_FILE)
        ));
        assert!(observed(
            "publish_blob",
            &root.join(&record.blob_relative_path)
        ));
        assert!(observed("publish_manifest", &manifest));
        assert!(observed("replace_manifest", &manifest));
        assert!(observed(
            "replace_manifest",
            &root.join(".usage-generation")
        ));
        for operation in [
            "create_file",
            "write_manifest",
            "remove_temp_file",
            "remove_temp_dir",
        ] {
            assert!(
                events.iter().any(|event| {
                    event["fields"]["operation"] == operation
                        && event["fields"]["path"]
                            .as_str()
                            .is_some_and(|path| Path::new(path).starts_with(root.join("tmp")))
                }),
                "missing staging trace for {operation}"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(observed("open_parent_for_sync", &root.join("manifests")));
            assert!(observed("sync_parent", &root.join("manifests")));
        }
        assert!(completed.load(Ordering::Relaxed) > 0);
        assert!(
            raw_mirror_io_snapshot()
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| {
                    !entry["path"]
                        .as_str()
                        .is_some_and(|path| Path::new(path).starts_with(&root))
                })
        );
        assert_eq!(read_source_bytes(&data, &record.manifest_id)?, original);
        assert_eq!(fs::read_dir(root.join("tmp"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn gh538_cancellation_does_not_skip_publication_cleanup_or_durability() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let staging = temp.path().join("staging");
        fs::create_dir(&staging)?;
        let path = staging.join("staged.raw");
        fs::write(&path, b"a completed write still needs cleanup")?;
        let completed = Arc::new(AtomicU64::new(0));
        let progress = Arc::clone(&completed);
        let _observer = observe_raw_mirror_io(
            Arc::new(move || {
                progress.fetch_add(1, Ordering::Relaxed);
            }),
            Arc::new(|| true),
        );
        assert_eq!(
            raw_mirror_symlink_metadata(&path).unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(completed.load(Ordering::Relaxed), 0);
        sync_parent_unconditionally(&path)?;
        #[cfg(not(windows))]
        assert_eq!(
            completed.load(Ordering::Relaxed),
            2,
            "the directory open and sync must still complete"
        );
        let before_cleanup = completed.load(Ordering::Relaxed);
        remove_temp_best_effort(&path);
        remove_empty_temp_dir_best_effort(&staging);
        assert_eq!(completed.load(Ordering::Relaxed), before_cleanup + 2);
        assert!(!path.try_exists()?);
        assert!(!staging.try_exists()?);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn gh538_dangling_manifest_symlink_is_refused_before_staging() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = ensure_raw_mirror_root(temp.path())?;
        let manifests = root.join("manifests");
        ensure_private_dir_descendant(&root, &manifests)?;
        let manifest = manifests.join("pending.json");
        let absent = temp.path().join("absent.json");
        std::os::unix::fs::symlink(&absent, &manifest)?;
        let error = publish_manifest_bytes_create_new(&root, &manifest, b"{}", &"a".repeat(64))
            .expect_err("a dangling symlink is an existing unsafe manifest, not an absent path");
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert!(fs::symlink_metadata(&manifest)?.file_type().is_symlink());
        assert!(!absent.try_exists()?);
        let staging = root.join("tmp");
        assert!(
            !staging.try_exists()? || fs::read_dir(staging)?.count() == 0,
            "refusing a symlink must not leak an unowned manifest staging file"
        );
        Ok(())
    }

    #[test]
    fn gh538_blocked_io_names_its_path_without_fabricating_progress() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("blocked-manifest.json");
        let completed = Arc::new(AtomicU64::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_path = path.clone();
        let worker_completed = Arc::clone(&completed);
        let worker = std::thread::spawn(move || {
            let _observer = observe_raw_mirror_io(
                Arc::new(move || {
                    worker_completed.fetch_add(1, Ordering::Relaxed);
                }),
                Arc::new(|| false),
            );
            raw_mirror_io("symlink_metadata", &worker_path, || {
                started_tx.send(()).map_err(std::io::Error::other)?;
                release_rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(std::io::Error::other)?;
                Ok(())
            })
        });
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let snapshot = raw_mirror_io_snapshot();
        let active = snapshot
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == json!(path))
            .expect("the blocked operation must remain attributable");
        assert_eq!(active["operation"], "symlink_metadata");
        assert!(active["elapsed_ms"].is_u64());
        assert_eq!(completed.load(Ordering::Relaxed), 0);
        release_tx.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(completed.load(Ordering::Relaxed), 1);
        assert!(
            raw_mirror_io_snapshot()
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["path"] != json!(path))
        );
    }

    #[test]
    fn gh538_blob_verification_observes_cancellation_between_real_reads() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("blob.raw");
        fs::write(&path, vec![b'x'; 256 * 1024]).unwrap();
        let completed = Arc::new(AtomicU64::new(0));
        let tick_completed = Arc::clone(&completed);
        let cancel_completed = Arc::clone(&completed);
        let _observer = observe_raw_mirror_io(
            Arc::new(move || {
                tick_completed.fetch_add(1, Ordering::Relaxed);
            }),
            Arc::new(move || cancel_completed.load(Ordering::Relaxed) >= 5),
        );
        // Metadata, open, fstat, identity restat and one 64 KiB read complete; the
        // next read is cancelled, so a large verification is interruptible.
        let error = file_blake3(&path).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(completed.load(Ordering::Relaxed), 5);
        assert_eq!(fs::metadata(&path).unwrap().len(), 256 * 1024);
    }

    #[test]
    fn gh538_repeated_db_links_do_not_mutate_the_mirror() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("archive");
        let source = temp.path().join("session.jsonl");
        fs::write(&source, b"{\"message\":\"retained recovery evidence\"}\n").unwrap();
        // This checks repeated link updates, independently of the machine's
        // production retention settings. Keep real admission and a nonzero
        // reserve while budgeting for this tiny fixture.
        let record = policy::capture(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source,
                db_links: &[],
            },
            RAW_MIRROR_CHUNK_THRESHOLD_BYTES,
            RAW_MIRROR_CHUNK_SIZE_BYTES,
            policy::RawMirrorRetentionPolicy {
                max_bytes: 1024 * 1024,
                min_free_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();
        let links = [RawMirrorDbLink {
            conversation_id: Some(42),
            message_count: Some(1),
            source_path: Some(source.display().to_string()),
            started_at_ms: Some(123),
        }];
        merge_manifest_db_links(&data_dir, &record.manifest_relative_path, &links).unwrap();
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&record.manifest_relative_path);
        let generation_path = root.join(".usage-generation");
        let before = fs::read(&manifest_path).unwrap();
        let generation = fs::read(&generation_path).unwrap();
        let manifest_mtime = fs::metadata(&manifest_path).unwrap().modified().unwrap();
        let tmp_mtime = fs::metadata(root.join("tmp")).unwrap().modified().unwrap();
        for _ in 0..128 {
            merge_manifest_db_links(&data_dir, &record.manifest_relative_path, &links).unwrap();
        }
        assert_eq!(fs::read(&manifest_path).unwrap(), before);
        assert_eq!(fs::read(&generation_path).unwrap(), generation);
        assert_eq!(
            fs::metadata(&manifest_path).unwrap().modified().unwrap(),
            manifest_mtime
        );
        assert_eq!(
            fs::metadata(root.join("tmp")).unwrap().modified().unwrap(),
            tmp_mtime
        );
        assert_eq!(
            read_validated_raw_mirror_manifest(&root, &record.manifest_id)
                .unwrap()
                .db_links,
            links
        );
    }

    #[test]
    fn gh447_sensitive_containers_refuse_capture_before_reading_or_creating_mirrors() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("archive");
        let source = temp.path().join("replica.blob");
        let bytes = br#"{"schemaVersion":1,"value":{"entries":[{"kind":"secret-request","content":"excluded-secret"}]}}"#;
        fs::write(&source, bytes).unwrap();
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        for provider in [
            "grok_bot",
            "shelley",
            "pi_durable",
            "bonsai",
            "zcode",
            "alma",
            "maka",
        ] {
            for source_path in [&source, &temp.path().join("missing.blob")] {
                let result = capture_source_file(RawMirrorCaptureInput {
                    data_dir: &data_dir,
                    provider,
                    source_id: "local",
                    origin_kind: "local",
                    origin_host: None,
                    source_path,
                    db_links: &[],
                });
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .starts_with("disabled_sensitive_container:")
                );
                assert!(!data_dir.exists(), "denial cannot initialize a raw mirror");
            }
        }
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), modified);
        let control = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source,
            db_links: &[],
        })
        .unwrap();
        assert!(
            !control.already_present,
            "ordinary providers remain capturable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_refuses_a_sidecar_with_a_nonregular_owner() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let owner = temp.path().join("store");
        let _listener = std::os::unix::net::UnixListener::bind(&owner)?;
        let sidecar = temp.path().join("store-wal");
        fs::write(&sidecar, b"fixture sidecar")?;
        let data = temp.path().join("archive");
        let result = crate::raw_mirror::capture_source_file(RawMirrorCaptureInput {
            data_dir: &data,
            provider: "opencode",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &sidecar,
            db_links: &[],
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not a regular file")
        );
        assert!(!data.exists());
        Ok(())
    }

    #[test]
    fn capture_retries_a_source_rotated_after_admission() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("archive");
        let source = temp.path().join("session.jsonl");
        fs::write(&source, b"old log\n")?;
        let rotated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observer = observe_raw_mirror_io(
            Arc::new({
                let source = source.clone();
                let data = data.clone();
                let rotated = Arc::clone(&rotated);
                move || {
                    // The mirror is initialized after source classification.
                    if data.is_dir() && !rotated.swap(true, Ordering::Relaxed) {
                        fs::rename(&source, source.with_extension("old")).unwrap();
                        fs::write(&source, b"replacement log\n").unwrap();
                    }
                }
            }),
            Arc::new(|| false),
        );
        let input = RawMirrorCaptureInput {
            data_dir: &data,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source,
            db_links: &[],
        };
        let error = crate::raw_mirror::capture_source_file(input.clone()).unwrap_err();
        drop(observer);
        assert!(rotated.load(Ordering::Relaxed));
        assert!(error.to_string().contains("changed identity"));
        assert_eq!(storage_summary(&data).manifest_count, 0);
        let fresh = crate::raw_mirror::capture_source_file(input)?;
        assert_eq!(
            read_source_bytes(&data, &fresh.manifest_id)?,
            b"replacement log\n"
        );
        Ok(())
    }

    #[test]
    fn gh573_zcode_identity_refuses_other_provider_capture_and_future_schema() -> Result<()> {
        use crate::franken_sync::Connection;

        let temp = tempfile::tempdir()?;
        let data_dir = temp.path().join("archive");
        let source = temp.path().join("custom-history");
        let connection = Connection::open(source.to_string_lossy().as_ref())?;
        connection.execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE zcode_database_identity (id TEXT PRIMARY KEY);
             CREATE TABLE local_setting (value TEXT);
             INSERT INTO local_setting VALUES ('private-setting-must-not-be-mirrored');",
        )?;
        drop(connection);
        let bytes = fs::read(&source)?;
        // This is deliberately not a currently supported session schema.
        // The privacy boundary depends only on the identity table.
        for provider in ["opencode", "claude", "unknown"] {
            let result = crate::raw_mirror::capture_source_file(RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider,
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source,
                db_links: &[],
            });
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .starts_with("disabled_sensitive_container:"),
                "another connector's pre-parse fallback must not copy ZCode"
            );
            assert!(!data_dir.exists());
        }

        for suffix in ["-wal", "-shm", "-journal"] {
            let mut filename = source.as_os_str().to_os_string();
            filename.push(suffix);
            let sidecar = PathBuf::from(filename);
            fs::write(&sidecar, b"private-database-sidecar")?;
            let result = crate::raw_mirror::capture_source_file(RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "opencode",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &sidecar,
                db_links: &[],
            });
            // An unreadable owner is refused too: no guessed safe identity.
            assert!(result.is_err());
            assert!(!data_dir.exists());
        }
        assert_eq!(fs::read(&source)?, bytes);
        Ok(())
    }

    #[test]
    fn gh572_gh570_alma_and_maka_databases_refuse_capture_under_any_provider() -> Result<()> {
        use crate::franken_sync::Connection;

        let temp = tempfile::tempdir()?;
        let data_dir = temp.path().join("archive");
        let write = |path: &Path, schema: &str| -> Result<Vec<u8>> {
            let connection = Connection::open(path.to_string_lossy().as_ref())?;
            connection.execute_batch(&format!("PRAGMA journal_mode=DELETE; {schema}"))?;
            drop(connection);
            Ok(fs::read(path)?)
        };
        // Renamed copies outside the apps' own folders: only the session
        // tables identify the stores, whatever else they hold.
        for (store, schema) in [
            (
                "Alma",
                "CREATE TABLE chat_threads (id TEXT PRIMARY KEY);
                 CREATE TABLE chat_messages (id TEXT PRIMARY KEY, thread_id TEXT);
                 CREATE TABLE settings (value TEXT);
                 INSERT INTO settings VALUES ('provider-key-must-not-be-mirrored');",
            ),
            (
                "Maka",
                "CREATE TABLE session_metadata (id TEXT PRIMARY KEY);
                 CREATE TABLE session_messages (id TEXT PRIMARY KEY);
                 CREATE TABLE capability_grants (value TEXT);
                 INSERT INTO capability_grants VALUES ('grant-must-not-be-mirrored');",
            ),
        ] {
            let source = temp.path().join(format!("{store}-copy"));
            let bytes = write(&source, schema)?;
            for provider in ["opencode", "claude", "unknown"] {
                let error = crate::raw_mirror::capture_source_file(RawMirrorCaptureInput {
                    data_dir: &data_dir,
                    provider,
                    source_id: "local",
                    origin_kind: "local",
                    origin_host: None,
                    source_path: &source,
                    db_links: &[],
                })
                .unwrap_err()
                .to_string();
                assert!(
                    error.starts_with(&format!("disabled_sensitive_container: {store} database")),
                    "another connector's pre-parse fallback must not copy {store}: {error}"
                );
                assert!(!data_dir.exists());
            }
            assert_eq!(fs::read(&source)?, bytes);
        }

        // Control: an ordinary SQLite store with neither pair of tables is
        // still captured under its own provider.
        let ordinary = temp.path().join("opencode.db");
        write(
            &ordinary,
            "CREATE TABLE session (id TEXT PRIMARY KEY);
             CREATE TABLE chat_threads (id TEXT PRIMARY KEY);",
        )?;
        crate::raw_mirror::capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "opencode",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &ordinary,
            db_links: &[],
        })
        .expect("an ordinary SQLite store is captured");
        Ok(())
    }

    #[test]
    fn capture_source_file_writes_doctor_compatible_manifest_idempotently() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("rollout-fixture.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"hello\"}\n";
        fs::write(&source_path, source_bytes).expect("write source");
        let db_link = RawMirrorDbLink {
            conversation_id: Some(42),
            message_count: Some(1),
            source_path: Some(source_path.display().to_string()),
            started_at_ms: Some(1_733_000_000_000),
        };

        let first = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: std::slice::from_ref(&db_link),
        })
        .expect("first capture");
        let second = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: std::slice::from_ref(&db_link),
        })
        .expect("second capture");

        assert_eq!(first.manifest_id, second.manifest_id);
        assert_eq!(first.blob_blake3, second.blob_blake3);
        assert_eq!(first.captured_at_ms, second.captured_at_ms);
        assert_eq!(first.source_mtime_ms, second.source_mtime_ms);
        assert!(!first.already_present);
        assert!(second.already_present);
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);

        let blob_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&first.blob_relative_path);
        let manifest_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&first.manifest_relative_path);
        assert_eq!(fs::read(blob_path).expect("blob bytes"), source_bytes);

        let manifest: Value =
            serde_json::from_slice(&fs::read(&manifest_path).expect("manifest bytes"))
                .expect("manifest json");
        assert_eq!(
            manifest["manifest_kind"].as_str(),
            Some(RAW_MIRROR_MANIFEST_KIND)
        );
        assert_eq!(manifest["provider"].as_str(), Some("codex"));
        assert_eq!(
            manifest["blob_blake3"].as_str(),
            Some(first.blob_blake3.as_str())
        );
        assert_eq!(
            manifest["redacted_original_path"].as_str(),
            Some("[codex]/rollout-fixture.jsonl")
        );
        assert_eq!(
            manifest["db_links"][0]["conversation_id"].as_i64(),
            Some(42)
        );
        assert_eq!(manifest["db_links"][0]["message_count"].as_u64(), Some(1));
        assert!(
            manifest["manifest_blake3"]
                .as_str()
                .is_some_and(|value| value.starts_with("doctor-raw-mirror-manifest-v1-"))
        );
        let tmp_root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join("tmp");
        assert_eq!(
            fs::read_dir(&tmp_root)
                .expect("raw mirror tmp root")
                .collect::<Vec<_>>()
                .len(),
            0,
            "successful captures must not leave doctor-visible interrupted temp artifacts"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let root = data_dir
                .join(RAW_MIRROR_ROOT_DIR)
                .join(RAW_MIRROR_VERSION_DIR);
            assert_eq!(
                fs::metadata(&root)
                    .expect("raw mirror root metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&manifest_path)
                    .expect("manifest metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(root.join(RAW_MIRROR_MUTATION_LOCK_FILE))
                    .expect("mutation lock metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn growing_sources_reuse_fixed_chunks_and_reconstruct_every_snapshot() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("growing-rollout.jsonl");
        let first_bytes = b"0123456789abcdefABCDEFGHIJKLMNOPqrstuvwxyz!@#$%^";
        assert_eq!(first_bytes.len(), 48);
        fs::write(&source_path, first_bytes).expect("write first source version");

        let first = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture first chunked version");

        let mut second_bytes = first_bytes.to_vec();
        second_bytes.extend_from_slice(b"tail!");
        fs::write(&source_path, &second_bytes).expect("append next source version");
        let second = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture appended chunked version");

        assert_eq!(first.storage_kind, RAW_MIRROR_FIXED_CHUNKS_V2_KIND);
        assert_eq!(first.chunk_count, 3);
        assert_eq!(second.storage_kind, RAW_MIRROR_FIXED_CHUNKS_V2_KIND);
        assert_eq!(second.chunk_count, 4);
        assert_eq!(
            read_source_bytes(&data_dir, &first.manifest_id).expect("reconstruct first version"),
            first_bytes
        );
        assert_eq!(
            read_source_bytes(&data_dir, &second.manifest_id).expect("reconstruct second version"),
            second_bytes
        );

        let root = raw_mirror_root(&data_dir);
        let first_manifest = read_raw_mirror_manifest(&root.join(&first.manifest_relative_path))
            .expect("first manifest");
        let second_manifest = read_raw_mirror_manifest(&root.join(&second.manifest_relative_path))
            .expect("second manifest");
        let first_storage = first_manifest.content_storage.expect("first chunk storage");
        let second_storage = second_manifest
            .content_storage
            .expect("second chunk storage");
        assert_eq!(
            first_storage.chunks,
            second_storage.chunks[..3],
            "an append must reuse every complete prior chunk instead of copying the full file"
        );
        assert_eq!(second_storage.chunks[3].blob_size_bytes, 5);

        let mut third_bytes = second_bytes.clone();
        third_bytes[20] ^= 0x20;
        fs::write(&source_path, &third_bytes).expect("write in-place-mutated source version");
        let third = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "cursor",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture in-place-mutated chunked version");
        assert_eq!(
            read_source_bytes(&data_dir, &third.manifest_id).expect("reconstruct third version"),
            third_bytes
        );
        let third_manifest = read_raw_mirror_manifest(&root.join(&third.manifest_relative_path))
            .expect("third manifest");
        let third_storage = third_manifest.content_storage.expect("third chunk storage");
        assert_eq!(third_storage.chunks.len(), 4);
        assert_eq!(third_storage.chunks[0], second_storage.chunks[0]);
        assert_ne!(third_storage.chunks[1], second_storage.chunks[1]);
        assert_eq!(third_storage.chunks[2], second_storage.chunks[2]);
        assert_eq!(third_storage.chunks[3], second_storage.chunks[3]);

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 3);
        assert_eq!(summary.unique_blob_count, 8);
        assert_eq!(
            summary.total_blob_bytes,
            69 + first.blob_size_bytes + second.blob_size_bytes + third.blob_size_bytes,
            "physical inventory must count shared content chunks once plus one descriptor per snapshot"
        );

        let first_manifest_path = root.join(&first.manifest_relative_path);
        let mut old_first_manifest =
            read_raw_mirror_manifest(&first_manifest_path).expect("re-read first manifest");
        old_first_manifest.captured_at_ms = 0;
        old_first_manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&old_first_manifest));
        fs::write(
            &first_manifest_path,
            serde_json::to_vec_pretty(&old_first_manifest).expect("serialize old manifest"),
        )
        .expect("age first manifest fixture");
        let prune_report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(now_ms() / 2),
                safety_hold_down_ms: 0,
                apply: false,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("plan chunk-aware prune");
        assert_eq!(prune_report.planned_manifest_count, 1);
        assert_eq!(prune_report.planned_blob_count, 1);
        let planned_manifest = prune_report
            .entries
            .iter()
            .find(|entry| entry.kind == "manifest" && entry.path == first.manifest_relative_path)
            .expect("retired chunked manifest prune entry");
        assert_eq!(
            planned_manifest.blob_blake3.as_deref(),
            Some(first.blob_blake3.as_str()),
            "a chunked manifest entry must pin its canonical descriptor identity instead of depending on reference ordering"
        );
        assert_eq!(
            planned_manifest.manifest_blake3.as_deref(),
            old_first_manifest.manifest_blake3.as_deref(),
            "a manifest prune plan must pin the exact descriptor checksum"
        );
        assert!(
            prune_report
                .entries
                .iter()
                .any(|entry| { entry.kind == "blob" && entry.path == first.blob_relative_path }),
            "the retired snapshot descriptor should be reclaimable"
        );
        for shared_chunk in &first_storage.chunks {
            assert!(
                prune_report.entries.iter().all(|entry| {
                    entry.kind != "blob" || entry.path != shared_chunk.blob_relative_path
                }),
                "a chunk retained by a newer snapshot must not be reclaimed: {shared_chunk:?}"
            );
        }

        let size_report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(
                    summary
                        .total_blob_bytes
                        .saturating_sub(first.blob_size_bytes),
                ),
                safety_hold_down_ms: 0,
                apply: false,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("plan chunk-aware max-size prune");
        assert_eq!(
            size_report.planned_manifest_count, 1,
            "a shared base chunk must not cause max-size pruning to retire every snapshot"
        );
        assert_eq!(size_report.planned_blob_count, 1);
        assert!(size_report.entries.iter().any(|entry| {
            entry.kind == "manifest" && entry.path == first.manifest_relative_path
        }));

        let shared_chunk_path = root.join(&first_storage.chunks[0].blob_relative_path);
        fs::write(&shared_chunk_path, b"tampered-16-byte").expect("plant same-size corruption");
        assert_eq!(
            fs::metadata(&shared_chunk_path)
                .expect("chunk metadata")
                .len(),
            16
        );
        let error = verify_source_capture(&data_dir, &third.manifest_id)
            .expect_err("same-size chunk corruption must invalidate reconstruction authority");
        assert!(
            error.to_string().contains("failed content verification"),
            "unexpected chunk verification error: {error}"
        );
        let recapture_error = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "cursor",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect_err("a cache hit must not conceal same-size chunk corruption");
        // bet45: same-size corruption is now surfaced as an explicit blake3
        // "checksum mismatch" instead of the old "existing raw mirror blob"
        // phrasing — strictly better diagnostics; pin the semantic.
        assert!(
            recapture_error.to_string().contains("checksum mismatch"),
            "unexpected recapture error: {recapture_error}"
        );
        assert_eq!(
            fs::read(&source_path).expect("source remains untouched"),
            third_bytes
        );
    }

    #[test]
    fn growing_source_with_partial_tail_reuses_only_complete_prefix_chunks() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("partial-tail.jsonl");
        let first_bytes = b"0123456789abcdefABCDEFGHIJKLMNOPqrstuvwxyz!@#$%^xyz";
        assert_eq!(first_bytes.len(), 51);
        fs::write(&source_path, first_bytes).expect("write first partial-tail version");

        let first = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture first partial-tail version");

        let mut second_bytes = first_bytes.to_vec();
        second_bytes.extend_from_slice(b"tail!");
        fs::write(&source_path, &second_bytes).expect("append partial tail");
        let second = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture extended partial-tail version");

        let root = raw_mirror_root(&data_dir);
        let first_storage = read_raw_mirror_manifest(&root.join(&first.manifest_relative_path))
            .expect("first manifest")
            .content_storage
            .expect("first chunk storage");
        let second_storage = read_raw_mirror_manifest(&root.join(&second.manifest_relative_path))
            .expect("second manifest")
            .content_storage
            .expect("second chunk storage");
        assert_eq!(first_storage.chunks.len(), 4);
        assert_eq!(first_storage.chunks[3].blob_size_bytes, 3);
        assert_eq!(second_storage.chunks.len(), 4);
        assert_eq!(second_storage.chunks[3].blob_size_bytes, 8);
        assert_eq!(first_storage.chunks[..3], second_storage.chunks[..3]);
        assert_ne!(first_storage.chunks[3], second_storage.chunks[3]);
        assert_eq!(
            read_source_bytes(&data_dir, &first.manifest_id).expect("reconstruct first snapshot"),
            first_bytes
        );
        assert_eq!(
            read_source_bytes(&data_dir, &second.manifest_id).expect("reconstruct second snapshot"),
            second_bytes
        );
        assert_eq!(
            storage_summary(&data_dir).unique_blob_count,
            7,
            "an append into a partial tail should add only one replacement tail and one descriptor"
        );
    }

    #[test]
    fn prune_apply_accepts_exact_chunked_manifest_identity() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("chunked-prune.jsonl");
        fs::write(&source_path, b"0123456789abcdefABCDEFGHIJKLMNOP").expect("write chunked source");
        let captured = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture chunked source");
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.captured_at_ms = 0;
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize aged manifest"),
        )
        .expect("age manifest");

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(now_ms() / 2),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("apply chunk-aware prune");

        assert_eq!(report.applied_manifest_count, 1);
        assert!(report.applied_blob_count >= 3);
        assert!(!manifest_path.exists());
    }

    #[test]
    fn sparse_page_store_mutation_reuses_unchanged_middle_chunks() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("page-store.sqlite");
        let first_bytes = b"0123456789abcdefABCDEFGHIJKLMNOPqrstuvwxyz!@#$%^&*()-_=+[]{}<>?!";
        assert_eq!(first_bytes.len(), 64);
        fs::write(&source_path, first_bytes).expect("write first page-store snapshot");

        let first = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "cursor",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture first page-store snapshot");

        let mut second_bytes = first_bytes.to_vec();
        second_bytes[2] ^= 0x20;
        second_bytes[50] ^= 0x20;
        fs::write(&source_path, &second_bytes).expect("write sparse page-store mutation");
        let second = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "cursor",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture sparse page-store mutation");

        let root = raw_mirror_root(&data_dir);
        let first_storage = read_raw_mirror_manifest(&root.join(&first.manifest_relative_path))
            .expect("first page-store manifest")
            .content_storage
            .expect("first page-store chunks");
        let second_storage = read_raw_mirror_manifest(&root.join(&second.manifest_relative_path))
            .expect("second page-store manifest")
            .content_storage
            .expect("second page-store chunks");
        assert_eq!(first_storage.chunks.len(), 4);
        assert_eq!(second_storage.chunks.len(), 4);
        assert_ne!(first_storage.chunks[0], second_storage.chunks[0]);
        assert_eq!(first_storage.chunks[1], second_storage.chunks[1]);
        assert_eq!(first_storage.chunks[2], second_storage.chunks[2]);
        assert_ne!(first_storage.chunks[3], second_storage.chunks[3]);
        assert_eq!(
            read_source_bytes(&data_dir, &second.manifest_id)
                .expect("reconstruct sparse page-store mutation"),
            second_bytes
        );
    }

    #[test]
    fn blob_cache_does_not_cross_chunk_policy_boundaries() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("policy-sensitive.jsonl");
        let source_bytes = b"0123456789abcdef0123456789abcdef";
        fs::write(&source_path, source_bytes).expect("write source");

        let chunked = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture with chunking");
        let whole = capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            u64::MAX,
            16,
        )
        .expect("capture without chunking");

        assert_eq!(chunked.storage_kind, RAW_MIRROR_FIXED_CHUNKS_V2_KIND);
        assert_eq!(whole.storage_kind, "whole_blob_v1");
        assert_ne!(chunked.manifest_id, whole.manifest_id);
        assert_eq!(
            read_source_bytes(&data_dir, &whole.manifest_id).expect("read whole snapshot"),
            source_bytes
        );
    }

    #[test]
    fn fixed_chunk_manifest_rejects_reconstructed_size_overflow() {
        let content_blake3 = "11".repeat(32);
        let first_chunk_blake3 = "22".repeat(32);
        let second_chunk_blake3 = "33".repeat(32);
        let storage = RawMirrorContentStorage {
            kind: RAW_MIRROR_FIXED_CHUNKS_KIND.to_string(),
            content_hash_algorithm: RAW_MIRROR_HASH_ALGORITHM.to_string(),
            content_blake3: content_blake3.clone(),
            content_size_bytes: u64::MAX,
            chunk_size_bytes: u64::MAX,
            chunks: vec![
                RawMirrorChunkRef {
                    blob_relative_path: raw_mirror_blob_relative_path(&first_chunk_blake3)
                        .expect("first chunk path"),
                    blob_blake3: first_chunk_blake3,
                    blob_size_bytes: u64::MAX,
                    encoding: None,
                    content_blake3: None,
                    content_size_bytes: None,
                },
                RawMirrorChunkRef {
                    blob_relative_path: raw_mirror_blob_relative_path(&second_chunk_blake3)
                        .expect("second chunk path"),
                    blob_blake3: second_chunk_blake3,
                    blob_size_bytes: 1,
                    encoding: None,
                    content_blake3: None,
                    content_size_bytes: None,
                },
            ],
        };
        let descriptor_bytes = serde_json::to_vec(&storage).expect("serialize descriptor");
        let descriptor_blake3 = blake3::hash(&descriptor_bytes).to_hex().to_string();
        let manifest = RawMirrorManifestFile {
            schema_version: RAW_MIRROR_SCHEMA_VERSION,
            manifest_kind: RAW_MIRROR_MANIFEST_KIND.to_string(),
            manifest_id: "overflow-fixture".to_string(),
            blob_hash_algorithm: RAW_MIRROR_HASH_ALGORITHM.to_string(),
            blob_relative_path: raw_mirror_blob_relative_path(&descriptor_blake3)
                .expect("descriptor path"),
            blob_blake3: descriptor_blake3,
            blob_size_bytes: descriptor_bytes.len() as u64,
            provider: "codex".to_string(),
            source_id: "local".to_string(),
            origin_kind: "local".to_string(),
            origin_host: None,
            original_path: "/fixture/overflow.jsonl".to_string(),
            redacted_original_path: "[codex]/overflow.jsonl".to_string(),
            original_path_blake3: "unused-by-storage-validator".to_string(),
            captured_at_ms: 0,
            source_mtime_ms: None,
            source_size_bytes: u64::MAX,
            content_storage: Some(storage),
            compression: RawMirrorCompressionEnvelope {
                state: "none".to_string(),
                algorithm: None,
                uncompressed_size_bytes: Some(u64::MAX),
            },
            encryption: RawMirrorEncryptionEnvelope {
                state: "none".to_string(),
                algorithm: None,
                key_id: None,
                envelope_version: None,
            },
            db_links: Vec::new(),
            verification: RawMirrorVerificationRecord {
                status: "captured".to_string(),
                verifier: "cass_indexer".to_string(),
                content_blake3: Some(content_blake3),
                verified_at_ms: Some(0),
            },
            manifest_blake3: None,
        };

        let error = raw_mirror_manifest_blob_references(&manifest)
            .expect_err("overflowing reconstructed size must be rejected");
        assert!(error.to_string().contains("sizes overflow"), "{error:#}");
    }

    #[test]
    fn appended_chunk_preparation_writes_only_the_new_tail_and_descriptor() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("growing-rollout.jsonl");
        let first_bytes = b"0123456789abcdefABCDEFGHIJKLMNOPqrstuvwxyz!@#$%^";
        fs::write(&source_path, first_bytes).expect("write first source version");
        capture_source_file_with_chunk_policy(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            1,
            16,
        )
        .expect("capture first chunked version");

        let mut appended_bytes = first_bytes.to_vec();
        appended_bytes.extend_from_slice(b"tail!");
        fs::write(&source_path, &appended_bytes).expect("append source version");
        let root = raw_mirror_root(&data_dir);
        let temp_dir = root.join("tmp/manual-prepare");
        ensure_private_dir_descendant(&root, &temp_dir).expect("create preparation temp dir");
        let source_metadata = fs::symlink_metadata(&source_path).expect("source metadata");

        let prepared =
            prepare_source_content(&root, &source_path, &temp_dir, &source_metadata, 1, 16)
                .expect("prepare appended source");

        assert_eq!(
            prepared.record.source_size_bytes,
            appended_bytes.len() as u64
        );
        assert_eq!(prepared.files.len(), 2);
        assert!(
            prepared.files.iter().any(|file| file.bytes_copied == 5),
            "the appended tail must be the only new source-content temp"
        );
        assert!(
            prepared.files.iter().all(|file| file.bytes_copied != 16),
            "unchanged complete chunks must be verified and reused without temp rewrites"
        );
    }

    #[test]
    fn chunk_preparation_materializes_repeated_content_once() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("repeated-chunks.jsonl");
        fs::write(&source_path, b"abcdefghijklmnopabcdefghijklmnop")
            .expect("write repeated chunks");
        let root = ensure_raw_mirror_root(&data_dir).expect("create raw mirror root");
        let temp_dir = root.join("tmp/manual-repeated-prepare");
        ensure_private_dir_descendant(&root, &temp_dir).expect("create preparation temp dir");
        let source_metadata = fs::symlink_metadata(&source_path).expect("source metadata");

        let prepared =
            prepare_source_content(&root, &source_path, &temp_dir, &source_metadata, 1, 16)
                .expect("prepare repeated chunks");

        assert_eq!(prepared.record.source_size_bytes, 32);
        assert_eq!(
            prepared
                .record
                .content_storage
                .as_ref()
                .expect("chunk storage")
                .chunks
                .len(),
            2
        );
        assert_eq!(
            prepared
                .files
                .iter()
                .filter(|file| file.bytes_copied == 16)
                .count(),
            1,
            "one repeated content hash must create one pending chunk temp"
        );
        assert_eq!(prepared.files.len(), 2, "one chunk plus one descriptor");
    }

    #[test]
    fn capture_source_file_merges_db_links_into_existing_manifest() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("preparse-then-parsed.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"hello\"}\n";
        fs::write(&source_path, source_bytes).expect("write source");

        let preparse = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("preparse capture");

        let parsed_link = RawMirrorDbLink {
            conversation_id: None,
            message_count: Some(1),
            source_path: Some(source_path.display().to_string()),
            started_at_ms: Some(1_733_000_000_000),
        };
        let parsed = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: std::slice::from_ref(&parsed_link),
        })
        .expect("parsed capture");

        assert_eq!(preparse.manifest_id, parsed.manifest_id);
        assert_eq!(preparse.blob_blake3, parsed.blob_blake3);
        assert!(parsed.already_present);

        let manifest_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&parsed.manifest_relative_path);
        let manifest = read_raw_mirror_manifest(&manifest_path).expect("merged manifest");
        assert_eq!(
            manifest.db_links,
            vec![parsed_link],
            "second capture must enrich the pre-parse manifest with DB-link evidence"
        );
        let expected_manifest_blake3 = raw_mirror_manifest_blake3(&manifest);
        assert_eq!(
            manifest.manifest_blake3.as_deref(),
            Some(expected_manifest_blake3.as_str()),
            "manifest checksum must be recomputed after DB-link merge"
        );
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);
    }

    #[test]
    fn merge_manifest_db_links_rejects_hostile_relative_paths() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let db_link = RawMirrorDbLink {
            conversation_id: Some(42),
            message_count: Some(1),
            source_path: Some("source.jsonl".to_string()),
            started_at_ms: Some(1_733_000_000_000),
        };

        for relative in [
            "../escape.json",
            "/tmp/escape.json",
            "manifests/../escape.json",
            "blobs/blake3/ab/not-a-manifest.raw",
            "manifests/not-json.txt",
        ] {
            let err = merge_manifest_db_links(&data_dir, relative, std::slice::from_ref(&db_link))
                .expect_err("hostile manifest path should be rejected");
            assert!(
                err.to_string().contains("raw mirror manifest path"),
                "unexpected error for {relative}: {err}"
            );
        }
    }

    #[test]
    fn merge_manifest_db_links_refuses_to_publish_an_unreadable_oversized_manifest() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"bounded\"}\n",
        )
        .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let manifest_path = raw_mirror_root(&data_dir).join(&captured.manifest_relative_path);
        let original_manifest_bytes = fs::read(&manifest_path).expect("read original manifest");
        let oversized_link = RawMirrorDbLink {
            conversation_id: Some(42),
            message_count: Some(1),
            source_path: Some("x".repeat(RAW_MIRROR_MANIFEST_MAX_BYTES as usize)),
            started_at_ms: Some(1_733_000_000_000),
        };

        let err = merge_manifest_db_links(
            &data_dir,
            &captured.manifest_relative_path,
            std::slice::from_ref(&oversized_link),
        )
        .expect_err("oversized merged manifest must be refused");

        assert!(
            format!("{err:#}").contains("validation limit is 16777216 bytes"),
            "unexpected oversized-merge error: {err:#}"
        );
        assert_eq!(
            fs::read(&manifest_path).expect("re-read manifest"),
            original_manifest_bytes,
            "a refused merge must leave the last readable manifest intact"
        );
        read_raw_mirror_manifest(&manifest_path).expect("original manifest remains readable");
    }

    #[test]
    fn recapture_and_db_link_merge_refuse_to_launder_manifest_checksum_drift() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"integrity\"}\n",
        )
        .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let manifest_path = raw_mirror_root(&data_dir).join(&captured.manifest_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.redacted_original_path = "[tampered]/source.jsonl".to_string();
        let tampered_bytes = serde_json::to_vec_pretty(&manifest).expect("serialize drift");
        fs::write(&manifest_path, &tampered_bytes).expect("plant checksum drift");

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 1);
        assert_eq!(summary.invalid_manifest_count, 1);
        assert_eq!(summary.unique_blob_count, 0);
        assert_eq!(summary.total_blob_bytes, 0);

        let recapture_error = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("idempotent recapture must reject manifest checksum drift");
        assert!(
            recapture_error
                .to_string()
                .contains("identity or checksum is invalid"),
            "unexpected recapture error: {recapture_error:#}"
        );

        let merge_error = merge_manifest_db_links(
            &data_dir,
            &captured.manifest_relative_path,
            &[RawMirrorDbLink {
                conversation_id: Some(42),
                message_count: Some(1),
                source_path: Some(source_path.display().to_string()),
                started_at_ms: Some(1_733_000_000_000),
            }],
        )
        .expect_err("DB-link merge must reject manifest checksum drift");
        assert!(
            merge_error
                .to_string()
                .contains("identity or checksum is invalid"),
            "unexpected merge error: {merge_error:#}"
        );
        assert_eq!(
            fs::read(&manifest_path).expect("read refused manifest"),
            tampered_bytes,
            "refusal must not rewrite a drifted manifest with a fresh checksum"
        );
    }

    #[cfg(unix)]
    #[test]
    fn merge_manifest_db_links_rejects_symlink_manifest_path() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let manifest_dir = data_dir.join("raw-mirror/v1/manifests");
        fs::create_dir_all(&manifest_dir).expect("manifest dir");
        let outside = temp.path().join("outside.json");
        fs::write(&outside, "{}").expect("outside manifest");
        std::os::unix::fs::symlink(&outside, manifest_dir.join("link.json"))
            .expect("symlink manifest");
        let db_link = RawMirrorDbLink {
            conversation_id: Some(42),
            message_count: Some(1),
            source_path: Some("source.jsonl".to_string()),
            started_at_ms: Some(1_733_000_000_000),
        };

        let err = merge_manifest_db_links(
            &data_dir,
            "manifests/link.json",
            std::slice::from_ref(&db_link),
        )
        .expect_err("symlink manifest should be rejected");
        assert_eq!(
            err.to_string(),
            "raw mirror manifest path contains a symlink"
        );
        assert_eq!(
            fs::read(&outside).expect("unchanged outside manifest"),
            b"{}"
        );
        assert!(
            fs::symlink_metadata(manifest_dir.join("link.json"))
                .expect("preserved manifest symlink")
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn capture_source_file_deduplicates_blob_for_distinct_source_paths() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let first_source = temp.path().join("first.jsonl");
        let second_source = temp.path().join("second.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"shared\"}\n";
        fs::write(&first_source, source_bytes).expect("write first source");
        fs::write(&second_source, source_bytes).expect("write second source");

        let first = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &first_source,
            db_links: &[],
        })
        .expect("first capture");
        let second = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &second_source,
            db_links: &[],
        })
        .expect("second capture");

        assert_eq!(first.blob_blake3, second.blob_blake3);
        assert_eq!(first.blob_relative_path, second.blob_relative_path);
        assert_ne!(first.manifest_id, second.manifest_id);
        assert!(
            !second.already_present,
            "a duplicate blob with a new source manifest is not a full capture replay"
        );

        let manifest_root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join("manifests");
        let manifests = fs::read_dir(manifest_root)
            .expect("manifest dir")
            .collect::<std::io::Result<Vec<_>>>()
            .expect("manifest entries");
        assert_eq!(manifests.len(), 2);

        let summary = storage_summary(&data_dir);
        assert!(summary.initialized);
        assert_eq!(summary.manifest_count, 2);
        assert_eq!(summary.unique_blob_count, 1);
        assert_eq!(summary.total_blob_bytes, source_bytes.len() as u64);
        assert_eq!(summary.largest_blob_bytes, source_bytes.len() as u64);
        assert_eq!(summary.missing_blob_count, 0);
        assert_eq!(summary.invalid_manifest_count, 0);
        assert!(summary.total_storage_bytes >= source_bytes.len() as u64);
    }

    #[cfg(unix)]
    #[test]
    fn storage_summary_rejects_blob_below_symlinked_directory() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"outside\"}\n";
        fs::write(&source_path, source_bytes).expect("source bytes");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let blob_path = root.join(&captured.blob_relative_path);
        let blob_parent = blob_path.parent().expect("blob parent");
        let relocated_parent = temp.path().join("relocated-blob-prefix");
        fs::rename(blob_parent, &relocated_parent).expect("relocate blob prefix");
        std::os::unix::fs::symlink(&relocated_parent, blob_parent).expect("symlink blob prefix");

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 1);
        assert_eq!(summary.unique_blob_count, 0);
        assert_eq!(summary.total_blob_bytes, 0);
        assert_eq!(summary.missing_blob_count, 1);
        assert_eq!(
            fs::read(&blob_path).expect("outside blob bytes"),
            source_bytes
        );
    }

    #[test]
    fn storage_summary_rejects_hostile_blob_relative_path() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"hostile\"}\n",
        )
        .expect("write source");

        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let manifest_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&captured.manifest_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.blob_relative_path = "../outside.raw".to_string();
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
        )
        .expect("tamper manifest");

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 1);
        assert_eq!(summary.invalid_manifest_count, 1);
        assert_eq!(summary.unique_blob_count, 0);
        assert_eq!(summary.total_blob_bytes, 0);

        let recapture_error = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("recapture must reject checksum-valid but structurally invalid metadata");
        assert!(
            format!("{recapture_error:#}").contains("storage metadata is invalid"),
            "unexpected structurally-invalid recapture error: {recapture_error:#}"
        );
    }

    #[test]
    fn manifest_read_stays_bounded_when_file_grows_after_open() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("growing-manifest.json");
        fs::write(&path, b"{}")?;
        let observed = fs::symlink_metadata(&path)?;
        let mut opened = open_stable_source_file(&path, &observed)?;
        assert_eq!(observed.len(), 2);
        OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_len(RAW_MIRROR_MANIFEST_MAX_BYTES * 4)?;

        let error = read_raw_mirror_manifest_from_open_file(&path, &mut opened)
            .expect_err("growth after stat/open must not bypass the byte limit");
        assert!(error.to_string().contains("larger than 16777216 bytes"));
        assert_eq!(
            std::io::Seek::stream_position(&mut opened)?,
            RAW_MIRROR_MANIFEST_MAX_BYTES + 1,
            "reject after the sentinel byte without reading the full grown file"
        );
        assert_eq!(
            fs::metadata(&path)?.len(),
            RAW_MIRROR_MANIFEST_MAX_BYTES * 4
        );
        Ok(())
    }

    #[test]
    fn oversized_manifest_is_rejected_before_json_allocation_or_prune_planning() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"bounded\"}\n",
        )
        .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        OpenOptions::new()
            .write(true)
            .open(&manifest_path)
            .expect("open manifest fixture")
            .set_len(RAW_MIRROR_MANIFEST_MAX_BYTES + 1)
            .expect("plant oversized sparse manifest");

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 0);
        assert_eq!(summary.invalid_manifest_count, 1);
        let err = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                apply: false,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("oversized manifest must not enter prune planning");
        assert!(
            format!("{err:#}").contains("larger than 16777216 bytes"),
            "unexpected oversized-manifest error: {err:#}"
        );
        assert!(manifest_path.exists());
        assert!(root.join(&captured.blob_relative_path).exists());
    }

    #[test]
    fn prune_fails_closed_on_hostile_manifest_inventory() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"hostile\"}\n",
        )
        .expect("write source");

        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.blob_relative_path = "../outside.raw".to_string();
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
        )
        .expect("tamper manifest");

        let err = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: None,
                keep_tags: Vec::new(),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("hostile inventory should fail closed");

        let detail = format!("{err:#}");
        assert!(
            detail.contains("blob path does not match its digest"),
            "error should explain the unsafe manifest inventory: {detail}"
        );
        assert!(manifest_path.exists());
        assert!(blob_path.exists());
        assert!(!root.join("pruned.jsonl").exists());
    }

    #[test]
    fn prune_fails_closed_on_manifest_checksum_drift_before_removing_evidence() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"old\"}\n")
            .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.captured_at_ms = 0;
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize drifted manifest"),
        )
        .expect("plant manifest checksum drift");

        let err = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("manifest checksum drift must not authorize pruning");
        let detail = format!("{err:#}");
        assert!(
            detail.contains("valid identity and checksum"),
            "unexpected checksum-drift error: {detail}"
        );
        assert!(manifest_path.exists());
        assert!(blob_path.exists());
        assert!(!root.join("pruned.jsonl").exists());
    }

    #[test]
    fn prune_partial_apply_preserves_completed_results_and_retry_does_not_repeat_them() -> Result<()>
    {
        let temp = tempfile::TempDir::new()?;
        let data_dir = temp.path().join("cass-data");
        let root = ensure_raw_mirror_root(&data_dir)?;
        for bytes in [b"first blob", b"other blob"] {
            let digest = blake3::hash(bytes).to_hex().to_string();
            let relative = raw_mirror_blob_relative_path(&digest).context("valid digest")?;
            let path = root.join(relative);
            ensure_private_dir_descendant(&root, path.parent().context("blob parent")?)?;
            fs::write(path, bytes)?;
        }
        let mut report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                ..RawMirrorPruneOptions::default()
            },
        )?;
        assert_eq!(report.entries.len(), 2);
        let first = root.join(&report.entries[0].path);
        let second = root.join(&report.entries[1].path);
        let original = fs::read(&second)?;
        let mut changed = original.clone();
        changed[0] ^= 1;
        // Exercise the production apply loop with actual post-plan byte drift,
        // without replacing the filesystem or deletion/audit implementation.
        fs::write(&second, &changed)?;
        let (audit_path, mut audit_file) = open_prune_audit_log(&root)?;
        let error = apply_prune_entries(&root, &mut report, &audit_path, &mut audit_file)
            .expect_err("the second blob changed after planning");
        assert!(format!("{error:#}").contains("revalidating raw mirror blob"));
        assert!(!first.exists());
        assert_eq!(fs::read(&second)?, changed);
        assert_eq!(report.applied_blob_count, 1);
        let partial_audit = fs::read_to_string(&audit_path)?;
        let records = partial_audit
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            records.len(),
            3,
            "two intents and the completed first result"
        );
        assert!(
            records[..2]
                .iter()
                .all(|row| { row["phase"] == "intent" && row["applied"] == false })
        );
        assert_eq!(records[2]["phase"], "result");
        assert_eq!(records[2]["path"], report.entries[0].path);
        assert_eq!(records[2]["applied"], true);
        drop(audit_file);

        fs::write(&second, original)?;
        let retry = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )?;
        assert_eq!(retry.applied_blob_count, 1);
        assert!(!second.exists());
        let completed_audit = fs::read_to_string(&audit_path)?;
        let results = completed_audit
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 5);
        for entry in &report.entries {
            assert_eq!(
                results
                    .iter()
                    .filter(|row| row["phase"] == "result" && row["path"] == entry.path)
                    .count(),
                1,
                "retry must not repeat a completed removal"
            );
        }
        let empty_retry = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )?;
        assert_eq!(empty_retry.applied_blob_count, 0);
        assert_eq!(fs::read_to_string(audit_path)?, completed_audit);
        Ok(())
    }

    #[test]
    fn prune_inventories_and_reclaims_crash_orphaned_content_blobs() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = ensure_raw_mirror_root(&data_dir).expect("raw mirror root");
        let orphan_bytes = b"published chunk whose manifest never committed";
        let orphan_blake3 = blake3::hash(orphan_bytes).to_hex().to_string();
        let orphan_relative =
            raw_mirror_blob_relative_path(&orphan_blake3).expect("orphan blob path");
        let orphan_path = root.join(&orphan_relative);
        ensure_private_dir_descendant(&root, orphan_path.parent().expect("orphan parent"))
            .expect("orphan parent directory");
        fs::write(&orphan_path, orphan_bytes).expect("plant crash-orphaned blob");

        let summary = storage_summary(&data_dir);
        assert_eq!(summary.unique_blob_count, 0);
        assert_eq!(summary.total_blob_bytes, 0);
        assert_eq!(summary.orphan_blob_count, 1);
        assert_eq!(summary.orphan_blob_bytes, orphan_bytes.len() as u64);

        let dry_run = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: false,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("plan orphan reclaim");
        assert_eq!(dry_run.manifest_count, 0);
        assert_eq!(dry_run.unique_blob_count, 1);
        assert_eq!(dry_run.current_blob_bytes, orphan_bytes.len() as u64);
        assert_eq!(dry_run.orphan_blob_count, 1);
        assert_eq!(dry_run.orphan_blob_bytes, orphan_bytes.len() as u64);
        assert_eq!(dry_run.planned_manifest_count, 0);
        assert_eq!(dry_run.planned_blob_count, 1);
        assert!(dry_run.entries.iter().any(|entry| {
            entry.kind == "blob"
                && entry.path == orphan_relative
                && entry.reason.contains("unreferenced blob")
        }));
        assert!(orphan_path.exists(), "dry-run must retain orphan evidence");

        let applied = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("apply orphan reclaim");
        assert_eq!(applied.applied_manifest_count, 0);
        assert_eq!(applied.applied_blob_count, 1);
        assert_eq!(applied.applied_reclaim_bytes, orphan_bytes.len() as u64);
        assert!(!orphan_path.exists());
    }

    #[test]
    fn prune_hold_down_keeps_recent_crash_orphaned_blob() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = ensure_raw_mirror_root(&data_dir).expect("raw mirror root");
        let orphan_bytes = b"recent crash orphan";
        let orphan_blake3 = blake3::hash(orphan_bytes).to_hex().to_string();
        let orphan_relative =
            raw_mirror_blob_relative_path(&orphan_blake3).expect("orphan blob path");
        let orphan_path = root.join(&orphan_relative);
        ensure_private_dir_descendant(&root, orphan_path.parent().expect("orphan parent"))
            .expect("orphan parent directory");
        fs::write(&orphan_path, orphan_bytes).expect("plant recent orphan");

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                safety_hold_down_ms: 7 * 24 * 60 * 60 * 1_000,
                apply: false,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("plan held-down orphan");
        assert_eq!(report.orphan_blob_count, 1);
        assert_eq!(report.pinned_blob_count, 1);
        assert_eq!(report.planned_blob_count, 0);
        assert!(orphan_path.exists());
    }

    #[test]
    fn prune_apply_hashes_orphan_before_deleting_any_evidence() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = ensure_raw_mirror_root(&data_dir).expect("raw mirror root");
        let expected_bytes = b"expected orphan bytes";
        let orphan_blake3 = blake3::hash(expected_bytes).to_hex().to_string();
        let orphan_relative =
            raw_mirror_blob_relative_path(&orphan_blake3).expect("orphan blob path");
        let orphan_path = root.join(&orphan_relative);
        ensure_private_dir_descendant(&root, orphan_path.parent().expect("orphan parent"))
            .expect("orphan parent directory");
        fs::write(&orphan_path, b"corrupted orphan byte").expect("plant corrupt orphan");
        assert_eq!(
            fs::metadata(&orphan_path).expect("orphan metadata").len(),
            expected_bytes.len() as u64,
            "fixture must preserve size so only the checksum catches corruption"
        );

        let error = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("checksum-drifted orphan must not be deleted");
        assert!(
            format!("{error:#}").contains("checksum mismatch"),
            "unexpected corrupt-orphan error: {error:#}"
        );
        assert!(orphan_path.exists());
        assert!(!root.join("pruned.jsonl").exists());
    }

    #[test]
    fn prune_delete_revalidates_exact_blob_after_plan_preflight() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = ensure_raw_mirror_root(&data_dir).expect("raw mirror root");
        let expected_bytes = b"preflighted raw mirror evidence";
        let expected_blake3 = blake3::hash(expected_bytes).to_hex().to_string();
        let relative_path = raw_mirror_blob_relative_path(&expected_blake3).expect("blob path");
        let blob_path = root.join(&relative_path);
        ensure_private_dir_descendant(&root, blob_path.parent().expect("blob parent directory"))
            .expect("create blob parent directory");
        fs::write(&blob_path, expected_bytes).expect("plant preflighted blob");
        let entry = RawMirrorPruneEntry {
            kind: "blob".to_string(),
            path: relative_path,
            blob_blake3: Some(expected_blake3),
            manifest_blake3: None,
            size_bytes: expected_bytes.len() as u64,
            reason: "test target".to_string(),
            applied: false,
        };

        let mut replacement = expected_bytes.to_vec();
        replacement[0] ^= 1;
        fs::write(&blob_path, replacement).expect("replace blob after plan preflight");

        let error = remove_prune_entry_file(&root, &entry)
            .expect_err("same-size replacement must not be deleted");
        assert!(
            format!("{error:#}").contains("checksum mismatch"),
            "unexpected changed-target error: {error:#}"
        );
        assert!(
            blob_path.exists(),
            "a target whose content changed after preflight must remain on disk"
        );
    }

    #[test]
    fn prune_delete_revalidates_exact_manifest_after_plan_preflight() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("session.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"safe\"}\n")
            .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        let expected_manifest_blake3 = manifest
            .manifest_blake3
            .clone()
            .expect("captured manifest checksum");
        let original_size = fs::metadata(&manifest_path)
            .expect("manifest metadata")
            .len();
        let entry = RawMirrorPruneEntry {
            kind: "manifest".to_string(),
            path: captured.manifest_relative_path,
            blob_blake3: Some(captured.blob_blake3),
            manifest_blake3: Some(expected_manifest_blake3),
            size_bytes: original_size,
            reason: "test target".to_string(),
            applied: false,
        };

        manifest.captured_at_ms = manifest.captured_at_ms.saturating_add(1);
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        let replacement = serde_json::to_vec_pretty(&manifest).expect("serialize replacement");
        assert_eq!(
            replacement.len() as u64,
            original_size,
            "fixture must preserve manifest size so the exact checksum is causal"
        );
        fs::write(&manifest_path, replacement).expect("replace manifest after preflight");

        let error = remove_prune_entry_file(&root, &entry)
            .expect_err("same-size valid replacement manifest must not be deleted");
        assert!(
            format!("{error:#}").contains("manifest checksum changed after preflight"),
            "unexpected changed-manifest error: {error:#}"
        );
        assert!(
            manifest_path.exists(),
            "a manifest whose descriptor changed after preflight must remain on disk"
        );
    }

    #[test]
    fn prune_apply_hashes_selected_manifest_blobs_before_deleting_manifest() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("selected.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"safe\"}\n";
        fs::write(&source_path, source_bytes).expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);
        let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("read manifest");
        manifest.captured_at_ms = 0;
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize aged manifest"),
        )
        .expect("age manifest fixture");
        let mut corrupted = source_bytes.to_vec();
        corrupted[0] ^= 1;
        fs::write(&blob_path, &corrupted).expect("plant same-size blob corruption");

        let error = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("corrupt selected evidence must stop prune before deletion");
        assert!(
            format!("{error:#}").contains("checksum mismatch"),
            "unexpected selected-blob checksum error: {error:#}"
        );
        assert!(manifest_path.exists());
        assert!(blob_path.exists());
        assert!(!root.join("pruned.jsonl").exists());
    }

    #[test]
    fn prune_apply_refuses_a_held_index_run_lock_without_removing_evidence() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"old\"}\n")
            .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = raw_mirror_root(&data_dir);
        let index_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(data_dir.join("index-run.lock"))
            .expect("open index-run lock");
        fs2::FileExt::try_lock_exclusive(&index_lock).expect("hold index-run lock");

        let error = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("held index-run lock must block applied prune");

        assert!(
            error.to_string().contains("index run acquired"),
            "{error:#}"
        );
        assert!(root.join(captured.manifest_relative_path).exists());
        assert!(root.join(captured.blob_relative_path).exists());
        assert!(!root.join("pruned.jsonl").exists());
    }

    #[test]
    fn prune_dry_run_preserves_mirror_and_existing_audit_bytes() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"old\"}\n")
            .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");

        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let audit_path = root.join("pruned.jsonl");
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);
        let manifest_before = fs::read(&manifest_path).expect("manifest bytes");
        let blob_before = fs::read(&blob_path).expect("blob bytes");
        let historical_audit = b"{\"mode\":\"apply\",\"applied\":true}\n";

        for preview in 0..4 {
            if preview == 1 {
                fs::write(&audit_path, historical_audit).expect("seed existing audit");
            }
            let report = prune(
                &data_dir,
                RawMirrorPruneOptions {
                    older_than_ms: Some(0),
                    safety_hold_down_ms: 0,
                    apply: false,
                    ..RawMirrorPruneOptions::default()
                },
            )
            .expect("dry-run prune");

            assert!(report.initialized);
            assert_eq!(report.mode, "dry-run");
            assert_eq!(report.planned_manifest_count, 1);
            assert_eq!(report.planned_blob_count, 1);
            assert!(report.planned_reclaim_bytes > 0);
            assert_eq!(report.applied_reclaim_bytes, 0);
            assert!(report.audit_log_path.is_none());
            assert_eq!(fs::read(&manifest_path).expect("manifest"), manifest_before);
            assert_eq!(fs::read(&blob_path).expect("blob"), blob_before);
            if preview == 0 {
                assert!(!audit_path.exists(), "preview created a persistent audit");
            } else {
                assert_eq!(fs::read(&audit_path).expect("audit"), historical_audit);
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn prune_refuses_symlinked_audit_log_without_writing_target() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new()?;
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        let protected_audit_target = temp.path().join("protected-prune-audit.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"old\"}\n")?;
        fs::write(&protected_audit_target, b"protected\n")?;

        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })?;
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let audit_path = root.join("pruned.jsonl");
        symlink(&protected_audit_target, &audit_path)?;

        let err = match prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: None,
                keep_tags: Vec::new(),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        ) {
            Ok(_) => anyhow::bail!("symlinked prune audit log was accepted before deletion"),
            Err(err) => err,
        };

        if !err.to_string().contains("prune audit through symlink") {
            anyhow::bail!("unexpected audit symlink error: {err:#}");
        }
        if !fs::read(&protected_audit_target)?
            .as_slice()
            .eq(b"protected\n")
        {
            anyhow::bail!("protected audit target was modified");
        }
        if !fs::read_link(&audit_path)?
            .as_os_str()
            .eq(protected_audit_target.as_os_str())
        {
            anyhow::bail!("audit path did not remain a symlink to the protected target");
        }
        if !root.join(&captured.manifest_relative_path).exists() {
            anyhow::bail!("failed audit append removed the captured manifest");
        }
        if !root.join(&captured.blob_relative_path).exists() {
            anyhow::bail!("failed audit append removed the captured blob");
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn prune_preflight_rejects_symlinked_blob_ancestor_before_removing_manifest() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new()?;
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"old\"}\n")?;
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })?;
        let root = raw_mirror_root(&data_dir);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);
        let blob_bucket = blob_path.parent().context("blob bucket")?;
        let outside_bucket = temp.path().join("outside-blob-bucket");
        fs::rename(blob_bucket, &outside_bucket)?;
        symlink(&outside_bucket, blob_bucket)?;

        let err = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("a symlinked blob ancestor must abort prune before any removal");
        let detail = format!("{err:#}");
        // bet45: the refusal wording moved from "symlinked ancestor" to the
        // blob-path phrasing; pin the semantic (a symlink refusal) rather
        // than the exact sentence.
        assert!(
            detail.contains("symlink"),
            "unexpected prune preflight error: {detail}"
        );
        assert!(
            manifest_path.exists(),
            "preflight failure removed the manifest"
        );
        assert!(blob_path.exists(), "preflight failure removed the blob");
        assert!(
            outside_bucket
                .join(blob_path.file_name().context("blob file name")?)
                .exists(),
            "preflight failure removed the external blob target"
        );
        assert!(!root.join("pruned.jsonl").exists());
        Ok(())
    }

    #[test]
    fn prune_apply_removes_selected_manifest_and_unreferenced_blob() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        fs::write(&source_path, b"{\"type\":\"message\",\"text\":\"apply\"}\n")
            .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let manifest_path = root.join(&captured.manifest_relative_path);
        let blob_path = root.join(&captured.blob_relative_path);

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: None,
                keep_tags: Vec::new(),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("apply prune");

        assert_eq!(report.applied_manifest_count, 1);
        assert_eq!(report.applied_blob_count, 1);
        assert!(!manifest_path.exists());
        assert!(!blob_path.exists());
        let audit = fs::read_to_string(root.join("pruned.jsonl")).expect("read audit");
        assert!(audit.contains("\"mode\":\"apply\""));
        assert!(audit.contains("\"phase\":\"intent\""));
        assert!(audit.contains("\"phase\":\"result\""));
        assert!(audit.contains("\"applied\":true"));
    }

    #[test]
    fn prune_apply_keeps_blob_referenced_by_retained_manifest() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let first_source = temp.path().join("first.jsonl");
        let second_source = temp.path().join("second.jsonl");
        let bytes = b"{\"type\":\"message\",\"text\":\"shared-retained\"}\n";
        fs::write(&first_source, bytes).expect("write first");
        fs::write(&second_source, bytes).expect("write second");
        let first = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &first_source,
            db_links: &[],
        })
        .expect("capture first");
        let second = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &second_source,
            db_links: &[],
        })
        .expect("capture second");
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let first_manifest_path = root.join(&first.manifest_relative_path);
        let second_manifest_path = root.join(&second.manifest_relative_path);
        let mut first_manifest =
            read_raw_mirror_manifest(&first_manifest_path).expect("first manifest");
        first_manifest.captured_at_ms = now_ms().saturating_sub(2 * 86_400_000);
        first_manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&first_manifest));
        fs::write(
            &first_manifest_path,
            serde_json::to_vec_pretty(&first_manifest).expect("serialize first manifest"),
        )
        .expect("rewrite first manifest");

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(86_400_000),
                max_size_bytes: None,
                keep_tags: Vec::new(),
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("apply one-manifest prune");

        assert_eq!(report.applied_manifest_count, 1);
        assert_eq!(report.applied_blob_count, 0);
        assert!(!first_manifest_path.exists());
        assert!(second_manifest_path.exists());
        assert!(
            root.join(&first.blob_relative_path).exists(),
            "shared blob must stay while a retained manifest still references it"
        );
    }

    #[test]
    fn prune_apply_keep_tag_pins_linked_manifest_and_blob() {
        use crate::franken_sync::compat::ConnectionExt as _;

        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        let source_path = temp.path().join("tagged.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"tagged\"}\n",
        )
        .expect("write source");
        let db_link = RawMirrorDbLink {
            conversation_id: Some(7),
            message_count: Some(1),
            source_path: Some(source_path.display().to_string()),
            started_at_ms: Some(1_733_000_000_000),
        };
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: std::slice::from_ref(&db_link),
        })
        .expect("capture source");
        let db_path = data_dir.join("agent_search.db");
        let conn = crate::franken_sync::Connection::open(db_path.to_string_lossy().into_owned())
            .expect("open keep-tag db");
        conn.execute_compat(
            "CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
            crate::franken_sync::params![],
        )
        .expect("create tags");
        conn.execute_compat(
            "CREATE TABLE conversation_tags (conversation_id INTEGER NOT NULL, tag_id INTEGER NOT NULL, PRIMARY KEY (conversation_id, tag_id))",
            crate::franken_sync::params![],
        )
        .expect("create conversation_tags");
        conn.execute_compat(
            "INSERT INTO tags (id, name) VALUES (1, 'keep')",
            crate::franken_sync::params![],
        )
        .expect("insert tag");
        conn.execute_compat(
            "INSERT INTO conversation_tags (conversation_id, tag_id) VALUES (7, 1)",
            crate::franken_sync::params![],
        )
        .expect("insert conversation tag");
        drop(conn);

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: Some(0),
                keep_tags: vec!["keep".to_string()],
                safety_hold_down_ms: 0,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("keep-tag prune");

        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        assert_eq!(report.pinned_manifest_count, 1);
        assert_eq!(report.pinned_blob_count, 1);
        assert_eq!(report.planned_manifest_count, 0);
        assert_eq!(report.planned_blob_count, 0);
        assert!(root.join(&captured.manifest_relative_path).exists());
        assert!(root.join(&captured.blob_relative_path).exists());
    }

    #[test]
    fn prune_apply_safety_hold_down_pins_recent_manifest_during_size_prune() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("recent.jsonl");
        fs::write(
            &source_path,
            b"{\"type\":\"message\",\"text\":\"recent\"}\n",
        )
        .expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("capture source");

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: None,
                max_size_bytes: Some(0),
                keep_tags: Vec::new(),
                safety_hold_down_ms: 7 * 86_400_000,
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("hold-down prune");

        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        assert_eq!(report.pinned_manifest_count, 1);
        assert_eq!(report.pinned_blob_count, 1);
        assert_eq!(report.planned_manifest_count, 0);
        assert_eq!(report.planned_blob_count, 0);
        assert!(root.join(&captured.manifest_relative_path).exists());
        assert!(root.join(&captured.blob_relative_path).exists());
    }

    #[test]
    fn prune_keep_latest_retires_superseded_captures_but_never_a_sources_only_copy() {
        const DAY_MS: i64 = 86_400_000;
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = raw_mirror_root(&data_dir);
        // 64-byte chunks make successive captures of an appended transcript
        // share their leading chunks, as 256 KiB chunks do on real logs.
        let capture = |source_id: &str, source_path: &Path, age_ms: i64| {
            let record = capture_source_file_with_chunk_policy(
                RawMirrorCaptureInput {
                    data_dir: &data_dir,
                    provider: "codex",
                    source_id,
                    origin_kind: "local",
                    origin_host: None,
                    source_path,
                    db_links: &[],
                },
                1,
                64,
            )
            .expect("capture source");
            let manifest_path = root.join(&record.manifest_relative_path);
            let mut manifest = read_raw_mirror_manifest(&manifest_path).expect("manifest");
            manifest.captured_at_ms = now_ms().saturating_sub(age_ms);
            manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
            fs::write(
                &manifest_path,
                serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
            )
            .expect("backdate manifest");
            record
        };

        // A transcript appended to between three index runs.
        let active = temp.path().join("active.jsonl");
        let mut content = Vec::new();
        let mut runs = Vec::new();
        for run in 0..3_u8 {
            let text = blake3::hash(&[run]).to_hex();
            content.extend(format!("{{\"run\":{run},\"text\":\"{text}\"}}\n").into_bytes());
            fs::write(&active, &content).expect("append to transcript");
            runs.push(capture("local", &active, (3 - i64::from(run)) * DAY_MS));
        }
        // A session captured once, before anything else: the only copy of its
        // source, and the first capture a size rule reaches.
        let lone = temp.path().join("lone.jsonl");
        fs::write(&lone, b"{\"text\":\"only copy\"}\n").expect("write lone session");
        let only_copy = capture("local", &lone, 5 * DAY_MS);
        // The same path captured from another machine is a different source,
        // even though it is older than every local capture of that path.
        let laptop = capture("laptop", &active, 4 * DAY_MS);

        let size_only = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("size-only preview");
        assert_eq!(
            size_only.planned_manifest_count, 5,
            "without keep-latest a size rule retires every capture, the only copy included"
        );

        let preview = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(1),
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("keep-latest preview");
        let mut planned = preview
            .entries
            .iter()
            .filter(|entry| entry.kind == "manifest")
            .map(|entry| (entry.path.as_str(), entry.reason.as_str()))
            .collect::<Vec<_>>();
        planned.sort_unstable();
        let mut superseded = vec![
            (
                runs[0].manifest_relative_path.as_str(),
                "superseded by the newest 1 captures of its source file",
            ),
            (
                runs[1].manifest_relative_path.as_str(),
                "superseded by the newest 1 captures of its source file",
            ),
        ];
        superseded.sort_unstable();
        assert_eq!(planned, superseded);
        assert_eq!(preview.keep_latest, Some(1));

        // Combined with a size rule that wants everything gone, the newest
        // capture of each source still survives.
        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(0),
                keep_latest: Some(1),
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("keep-latest apply");
        assert_eq!(report.applied_manifest_count, 2);
        assert!(!root.join(&runs[0].manifest_relative_path).exists());
        assert!(!root.join(&runs[1].manifest_relative_path).exists());
        assert_eq!(
            read_source_bytes(&data_dir, &runs[2].manifest_id).expect("newest capture"),
            content
        );
        assert_eq!(
            read_source_bytes(&data_dir, &laptop.manifest_id).expect("laptop capture"),
            content
        );
        assert_eq!(
            read_source_bytes(&data_dir, &only_copy.manifest_id).expect("only copy"),
            b"{\"text\":\"only copy\"}\n"
        );
        let summary = storage_summary(&data_dir);
        assert_eq!(summary.manifest_count, 3);
        assert_eq!(summary.orphan_blob_count, 0);
        assert_eq!(summary.missing_blob_count, 0);
        assert!(
            report.applied_blob_count > 0,
            "the superseded captures' unshared tail chunks and descriptors are reclaimed"
        );

        let again = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(1),
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("second keep-latest apply");
        assert_eq!(again.planned_manifest_count, 0);

        let zero = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(0),
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect_err("keep-latest 0 would retire every capture");
        assert!(zero.to_string().contains("at least one capture per source"));
    }

    #[cfg(unix)]
    #[test]
    fn prune_reclaims_abandoned_capture_staging_only_unscoped_and_after_an_hour() {
        use std::os::unix::fs::symlink;
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = raw_mirror_root(&data_dir);
        let source = temp.path().join("session.jsonl");
        fs::write(&source, b"{\"text\":\"kept\"}\n").expect("write source");
        let captured = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source,
            db_links: &[],
        })
        .expect("capture source");
        let tmp = root.join("tmp");
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        let staging = |dir: PathBuf, bytes: &[u8], modified: Option<SystemTime>| {
            fs::create_dir_all(&dir).expect("staging dir");
            let file = dir.join(".blob.4242.1.0.tmp");
            fs::write(&file, bytes).expect("staging file");
            if let Some(modified) = modified {
                for path in [&file, &dir] {
                    std::fs::File::open(path)
                        .expect("open staging entry")
                        .set_times(fs::FileTimes::new().set_modified(modified))
                        .expect("backdate staging entry");
                }
            }
            dir
        };
        // What a capture killed mid-copy leaves behind.
        let abandoned = staging(
            tmp.join("capture.4242.1791900000000000000.7"),
            b"0123456789",
            Some(two_hours_ago),
        );
        let recent = staging(
            tmp.join("capture.4243.1791900000000000000.8"),
            b"young",
            None,
        );
        let unrelated = staging(tmp.join("not-a-capture"), b"other", Some(two_hours_ago));
        let outside = staging(temp.path().join("outside"), b"outside", Some(two_hours_ago));
        let link = tmp.join("capture.4244.1791900000000000000.9");
        symlink(&outside, &link).expect("staging-named symlink");

        let preview = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(1),
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("preview");
        let planned = preview
            .entries
            .iter()
            .filter(|entry| entry.kind == "staging")
            .map(|entry| (entry.path.as_str(), entry.size_bytes))
            .collect::<Vec<_>>();
        assert_eq!(
            planned,
            vec![("tmp/capture.4242.1791900000000000000.7", 10)]
        );
        assert_eq!(preview.planned_staging_count, 1);
        assert_eq!(preview.planned_reclaim_bytes, 10);
        assert!(abandoned.exists(), "a preview removes nothing");

        // Staging cannot be attributed to a provider, so a scoped prune leaves it.
        let scoped = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(1),
                providers: vec!["codex".to_string()],
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("scoped apply");
        assert_eq!(scoped.planned_staging_count, 0);
        assert!(abandoned.exists());

        let applied = prune(
            &data_dir,
            RawMirrorPruneOptions {
                keep_latest: Some(1),
                apply: true,
                ..RawMirrorPruneOptions::default()
            },
        )
        .expect("apply");
        assert_eq!(applied.applied_staging_count, 1);
        assert_eq!(applied.applied_reclaim_bytes, 10);
        assert!(!abandoned.exists());
        assert!(recent.exists(), "staging written within the hour stays");
        assert!(
            unrelated.exists(),
            "only capture.<pid>.<nanos>.<nonce> names are staging"
        );
        assert!(
            fs::symlink_metadata(&link).is_ok() && outside.join(".blob.4242.1.0.tmp").exists(),
            "a staging-named symlink is neither followed nor removed"
        );
        assert_eq!(
            read_source_bytes(&data_dir, &captured.manifest_id).expect("published capture"),
            b"{\"text\":\"kept\"}\n"
        );
        let audit = fs::read_to_string(root.join("pruned.jsonl")).expect("prune audit");
        assert!(audit.contains("\"kind\":\"staging\""));
    }

    #[test]
    fn capture_source_file_revalidates_cached_blob_contents() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("cached-source.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"cache me\"}\n";
        fs::write(&source_path, source_bytes).expect("write source");

        let first = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("first capture");

        let blob_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&first.blob_relative_path);
        fs::write(&blob_path, b"corrupted cached blob").expect("corrupt cached blob");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("corrupted content-addressed blob must be rejected");
        // bet45: the refusal wording moved (size/safety classification now
        // says "raw mirror blob ... is missing, unsafe, or has the wrong
        // size"); pin the shared "raw mirror blob" refusal identity.
        assert!(
            err.to_string().contains("raw mirror blob"),
            "unexpected cached-blob error: {err:#}"
        );
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);
    }

    #[test]
    fn gh461_prune_selectors_preserve_outside_shared_and_orphan_blobs() {
        let temp = tempfile::tempdir().expect("fixture");
        let data_dir = temp.path().join("data");
        let capture = |provider, name, bytes: &[u8]| {
            let source_path = temp.path().join(name);
            fs::write(&source_path, bytes).expect("source");
            capture_source_file(RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider,
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            })
            .expect("capture")
        };
        let selected = capture("opencode", "target.db", b"shared bytes");
        let sole_copy = capture("claude_code", "sole.jsonl", b"shared bytes");
        let other_path = capture("opencode", "other.db", b"different source");
        let root = raw_mirror_root(&data_dir);
        let orphan_bytes = b"orphan without provider provenance";
        let orphan_digest = blake3::hash(orphan_bytes).to_hex().to_string();
        let orphan_path = root.join(raw_mirror_blob_relative_path(&orphan_digest).expect("digest"));
        ensure_private_dir_descendant(&root, orphan_path.parent().expect("parent"))
            .expect("orphan directory");
        fs::write(&orphan_path, orphan_bytes).expect("orphan");

        let options = RawMirrorPruneOptions {
            providers: vec!["opencode".to_string()],
            source_path: Some("*target.db".to_string()),
            safety_hold_down_ms: 0,
            ..RawMirrorPruneOptions::default()
        };
        for invalid in ["", "[invalid"] {
            assert!(
                prune(
                    &data_dir,
                    RawMirrorPruneOptions {
                        source_path: Some(invalid.to_string()),
                        ..options.clone()
                    }
                )
                .is_err()
            );
        }
        assert!(!root.join("pruned.jsonl").exists());

        let within_budget = prune(
            &data_dir,
            RawMirrorPruneOptions {
                max_size_bytes: Some(selected.source_size_bytes),
                ..options.clone()
            },
        )
        .expect("scope budget");
        assert_eq!(
            within_budget.scope_blob_bytes,
            Some(selected.source_size_bytes)
        );
        assert!(within_budget.current_blob_bytes > selected.source_size_bytes);
        assert_eq!(within_budget.planned_manifest_count, 0);

        let report = prune(
            &data_dir,
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: Some(0),
                apply: true,
                ..options
            },
        )
        .expect("scoped apply");
        assert_eq!(report.applied_manifest_count, 1);
        assert_eq!(report.applied_blob_count, 0);
        assert_eq!(report.providers, ["opencode"]);
        assert!(!root.join(&selected.manifest_relative_path).exists());
        assert!(root.join(&sole_copy.manifest_relative_path).exists());
        assert!(root.join(&other_path.manifest_relative_path).exists());
        assert_eq!(
            fs::read(root.join(&selected.blob_relative_path)).expect("shared"),
            b"shared bytes"
        );
        assert_eq!(
            fs::read(&orphan_path).expect("orphan remains"),
            orphan_bytes
        );
    }

    #[test]
    fn blob_cache_keeps_one_bounded_entry_per_source_path() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source_path = temp.path().join("source.jsonl");
        let first_key = RawMirrorBlobCacheKey {
            data_dir: temp.path().join("cass-data"),
            source_path: source_path.clone(),
            source_identity: Some("first".to_string()),
            source_size_bytes: 1,
            source_mtime_ns: Some(1),
            source_change_time_ns: Some(1),
            source_sidecars_fingerprint: Some("no sidecars".to_string()),
            chunk_threshold_bytes: 1,
            chunk_size_bytes: 16,
        };
        let second_key = RawMirrorBlobCacheKey {
            source_identity: Some("second".to_string()),
            source_size_bytes: 2,
            source_mtime_ns: Some(2),
            source_change_time_ns: Some(2),
            ..first_key.clone()
        };
        let first_record = RawMirrorBlobRecord {
            blob_blake3: "00".repeat(32),
            blob_size_bytes: 1,
            source_content_blake3: "00".repeat(32),
            source_size_bytes: 1,
            content_storage: None,
        };
        let second_record = RawMirrorBlobRecord {
            blob_blake3: "11".repeat(32),
            blob_size_bytes: 2,
            source_content_blake3: "11".repeat(32),
            source_size_bytes: 2,
            content_storage: None,
        };
        let root = ensure_raw_mirror_root(&first_key.data_dir).expect("create mirror root");
        for (record, bytes) in [(&first_record, &b"a"[..]), (&second_record, &b"bb"[..])] {
            let relative = raw_mirror_blob_relative_path(&record.blob_blake3)
                .expect("fixture blob relative path");
            let path = root.join(relative);
            ensure_private_dir_descendant(&root, path.parent().expect("blob parent"))
                .expect("create fixture blob parent");
            fs::write(path, bytes).expect("write fixture blob");
        }

        cache_raw_mirror_blob_record(first_key, first_record);
        cache_raw_mirror_blob_record(second_key.clone(), second_record.clone());

        let source_key = raw_mirror_blob_source_key(&second_key);
        if cfg!(not(unix)) {
            // Stored blobs have no stable file identity or change time on this
            // platform, so the capture cache must stay off rather than trust
            // mtime alone; this test used to assume unix (2l1b0.62).
            let cached = BLOB_CAPTURE_CACHE
                .get()
                .and_then(|cache| cache.lock().ok()?.get(&source_key).cloned());
            assert_eq!(cached, None);
            return;
        }
        let cache = BLOB_CAPTURE_CACHE.get().expect("cache initialized");
        let guard = cache.lock().expect("cache lock");
        let cached = guard.get(&source_key).expect("latest source cache entry");
        assert_eq!(cached.cache_key, second_key);
        assert_eq!(cached.record, second_record);
        assert!(guard.len() <= RAW_MIRROR_BLOB_CACHE_MAX_ENTRIES);
    }

    #[cfg(unix)]
    #[test]
    fn gh461_capture_cache_survives_fresh_process() {
        let child_root = dotenvy::var("CASS_TEST_GH461_CACHE_ROOT").ok();
        let temporary = child_root
            .is_none()
            .then(|| tempfile::tempdir().expect("fixture"));
        let fixture = child_root.as_ref().map(PathBuf::from).unwrap_or_else(|| {
            temporary
                .as_ref()
                .expect("parent fixture")
                .path()
                .to_path_buf()
        });
        let data_dir = fixture.join("data");
        let source_path = fixture.join("source.jsonl");
        if child_root.is_none() {
            fs::write(&source_path, b"unchanged source bytes\n").expect("source");
        } else {
            assert!(
                BLOB_CAPTURE_CACHE.get().is_none(),
                "child has no inherited memo"
            );
        }
        let input = RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        };
        let key = raw_mirror_blob_cache_key(
            &input,
            &fs::metadata(&source_path).expect("source metadata"),
            RAW_MIRROR_CHUNK_THRESHOLD_BYTES,
            RAW_MIRROR_CHUNK_SIZE_BYTES,
        );
        let cache_path =
            raw_mirror_blob_cache_path(&raw_mirror_root(&data_dir), &key).expect("cache path");
        let prior = fs::metadata(&cache_path).ok();
        let capture = capture_source_file(input).expect("capture");
        assert_eq!(
            read_source_bytes(&data_dir, &capture.manifest_id).expect("mirror bytes"),
            b"unchanged source bytes\n"
        );
        if child_root.is_some() {
            let prior = prior.expect("parent persisted the cache");
            let after = fs::metadata(&cache_path).expect("cache remains");
            assert!(
                same_source_identity(&prior, &after),
                "recapture would replace the cache file"
            );
            assert!(!source_file_changed_during_capture(&prior, &after));
            assert!(capture.already_present);
            return;
        }

        let mut child =
            std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "raw_mirror::tests::gh461_capture_cache_survives_fresh_process",
                    "--nocapture",
                ])
                .env("CASS_TEST_GH461_CACHE_ROOT", &fixture)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("fresh process");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if child.try_wait().expect("child status").is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fresh-process capture exceeded 30 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().expect("child output");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[cfg(unix)]
    #[test]
    fn gh461_persisted_cache_rejects_changed_source_sidecars_and_bad_entries() {
        let fixture = tempfile::tempdir().expect("fixture");
        let data_dir = fixture.path().join("data");
        let source_path = fixture.path().join("source.jsonl");
        fs::write(&source_path, b"original source\n").expect("source");
        let input = || RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        };
        let current_key = || {
            raw_mirror_blob_cache_key(
                &input(),
                &fs::metadata(&source_path).expect("metadata"),
                RAW_MIRROR_CHUNK_THRESHOLD_BYTES,
                RAW_MIRROR_CHUNK_SIZE_BYTES,
            )
        };
        let first = capture_source_file(input()).expect("capture");
        let root = raw_mirror_root(&data_dir);
        let initial = current_key();
        let cache_path = raw_mirror_blob_cache_path(&root, &initial).expect("cache path");
        let clear_memo = || {
            BLOB_CAPTURE_CACHE
                .get()
                .expect("memo")
                .lock()
                .expect("memo lock")
                .remove(&raw_mirror_blob_source_key(&initial));
        };
        clear_memo();
        assert!(cached_raw_mirror_blob_record(&initial, &root).is_some());
        clear_memo();
        fs::write(fixture.path().join("source.jsonl-wal"), b"new WAL state").expect("WAL");
        let with_wal = current_key();
        assert_ne!(with_wal, initial);
        assert!(cached_raw_mirror_blob_record(&initial, &root).is_none());
        assert!(cached_raw_mirror_blob_record(&with_wal, &root).is_none());
        capture_source_file(input()).expect("recapture after sidecar change");
        clear_memo();
        assert!(cached_raw_mirror_blob_record(&with_wal, &root).is_some());

        clear_memo();
        let original_mtime = fs::metadata(&source_path)
            .expect("mtime")
            .modified()
            .expect("mtime");
        fs::write(&source_path, b"modified source\n").expect("same-length change");
        File::options()
            .write(true)
            .open(&source_path)
            .expect("source file")
            .set_times(fs::FileTimes::new().set_modified(original_mtime))
            .expect("preserve mtime");
        let modified = current_key();
        assert_eq!(modified.source_size_bytes, initial.source_size_bytes);
        assert_eq!(modified.source_mtime_ns, initial.source_mtime_ns);
        assert!(cached_raw_mirror_blob_record(&with_wal, &root).is_none());
        assert!(cached_raw_mirror_blob_record(&modified, &root).is_none());
        let changed = capture_source_file(input()).expect("capture changed source");
        assert_ne!(changed.blob_blake3, first.blob_blake3);

        clear_memo();
        fs::write(&cache_path, b"{truncated").expect("corrupt advisory cache");
        assert!(cached_raw_mirror_blob_record(&modified, &root).is_none());
        capture_source_file(input()).expect("bad cache falls back to capture");
        clear_memo();
        let mut envelope: PersistedRawMirrorBlobCache =
            serde_json::from_slice(&fs::read(&cache_path).expect("cache")).expect("cache JSON");
        envelope.entry.record.source_content_blake3 = "0".repeat(64);
        fs::write(
            &cache_path,
            serde_json::to_vec(&envelope).expect("altered cache"),
        )
        .expect("cache write");
        assert!(
            cached_raw_mirror_blob_record(&modified, &root).is_none(),
            "checksum mismatch cannot authorize reuse"
        );
    }

    #[test]
    fn blob_cache_refuses_keys_without_file_identity_and_change_time() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let weak_key = RawMirrorBlobCacheKey {
            data_dir: temp.path().join("cass-data"),
            source_path: temp.path().join("weak-key-source.jsonl"),
            source_identity: None,
            source_size_bytes: 1,
            source_mtime_ns: Some(1),
            source_change_time_ns: None,
            source_sidecars_fingerprint: None,
            chunk_threshold_bytes: 1,
            chunk_size_bytes: 16,
        };
        let record = RawMirrorBlobRecord {
            blob_blake3: "22".repeat(32),
            blob_size_bytes: 1,
            source_content_blake3: "22".repeat(32),
            source_size_bytes: 1,
            content_storage: None,
        };

        assert!(!raw_mirror_blob_cache_key_is_strong(&weak_key));
        cache_raw_mirror_blob_record(weak_key.clone(), record);

        let source_key = raw_mirror_blob_source_key(&weak_key);
        // bet45: the global cache is a OnceLock that a refused weak-key
        // insert never initializes — under filtered test runs no other test
        // may have initialized it either, in which case the property holds
        // vacuously (nothing was cached at all).
        if let Some(cache) = BLOB_CAPTURE_CACHE.get() {
            assert!(
                !cache.lock().expect("cache lock").contains_key(&source_key),
                "a weak non-Unix-style metadata key must never authorize cache reuse"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn final_source_path_check_detects_same_size_atomic_replacement() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source_path = temp.path().join("rotating-source.jsonl");
        let replacement_path = temp.path().join("replacement.jsonl");
        fs::write(&source_path, b"original\n").expect("write original source");
        fs::write(&replacement_path, b"replaced\n").expect("write same-size replacement");
        let initial = fs::symlink_metadata(&source_path).expect("initial source metadata");

        assert!(!source_path_changed_identity_during_capture(
            &source_path,
            &initial
        ));
        fs::rename(&replacement_path, &source_path).expect("atomically replace source path");
        assert!(
            source_path_changed_identity_during_capture(&source_path, &initial),
            "capture must reject bytes from an inode no longer reachable through the recorded path"
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_does_not_reuse_cache_after_same_size_mtime_preserving_rewrite() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("same-size-rewrite.jsonl");
        let first_bytes = b"same length payload A\n";
        let second_bytes = b"same length payload B\n";
        fs::write(&source_path, first_bytes).expect("write first source");

        let first_modified = fs::metadata(&source_path)
            .expect("first metadata")
            .modified()
            .expect("first modified time");
        let first = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("first capture");

        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(&source_path, second_bytes).expect("rewrite source");
        let source = OpenOptions::new()
            .write(true)
            .open(&source_path)
            .expect("open rewritten source");
        source
            .set_times(std::fs::FileTimes::new().set_modified(first_modified))
            .expect("restore original mtime");

        let second = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect("second capture");

        assert_ne!(first.blob_blake3, second.blob_blake3);
        assert_eq!(
            second.blob_blake3,
            blake3::hash(second_bytes).to_hex().to_string()
        );
        assert_eq!(
            fs::read(&source_path).expect("source bytes after rewrite"),
            second_bytes
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_symlinked_existing_blob_path() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("cached-source.jsonl");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"cache me\"}\n";
        fs::write(&source_path, source_bytes).expect("write source");

        let blob_blake3 = blake3::hash(source_bytes).to_hex().to_string();
        let blob_relative_path =
            raw_mirror_blob_relative_path(&blob_blake3).expect("blob relative path");
        let blob_path = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join(&blob_relative_path);
        fs::create_dir_all(blob_path.parent().expect("blob parent")).expect("blob parent dir");
        let outside = temp.path().join("outside.raw");
        fs::write(&outside, source_bytes).expect("outside blob bytes");
        std::os::unix::fs::symlink(&outside, &blob_path).expect("symlink blob");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("symlinked content-addressed blob path must be rejected");
        assert!(
            err.to_string().contains("contains a symlink"),
            "unexpected symlink-blob error: {err:#}"
        );

        let manifest_root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR)
            .join("manifests");
        assert!(
            !manifest_root.exists(),
            "failed blob publish must not write a manifest pointing at a symlinked blob"
        );
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);
        assert_eq!(fs::read(&outside).expect("outside bytes"), source_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_symlinked_mutation_lock() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let source_path = temp.path().join("source.jsonl");
        let protected_target = temp.path().join("protected-lock-target");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"hello\"}\n";
        fs::create_dir_all(&root).expect("raw mirror root");
        fs::write(&source_path, source_bytes).expect("source bytes");
        fs::write(&protected_target, b"protected\n").expect("protected target");
        std::os::unix::fs::symlink(&protected_target, root.join(RAW_MIRROR_MUTATION_LOCK_FILE))
            .expect("symlink mutation lock");

        let error = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("symlinked mutation lock must be rejected");

        assert!(
            error.to_string().contains("mutation lock path"),
            "{error:#}"
        );
        assert_eq!(
            fs::read(&protected_target).expect("protected bytes"),
            b"protected\n"
        );
        assert!(!root.join("manifests").exists());
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_symlinked_raw_mirror_root_dir() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("source.jsonl");
        let outside_mirror = temp.path().join("outside-mirror");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"do not redirect archive\"}\n";

        fs::create_dir_all(&data_dir).expect("data dir");
        fs::create_dir_all(&outside_mirror).expect("outside mirror dir");
        fs::write(&source_path, source_bytes).expect("write source");
        std::os::unix::fs::symlink(&outside_mirror, data_dir.join(RAW_MIRROR_ROOT_DIR))
            .expect("symlink raw mirror root");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("symlinked raw-mirror root must be rejected");

        assert!(
            err.to_string().contains("symlink raw mirror dir"),
            "unexpected symlink-root error: {err:#}"
        );
        assert!(
            !outside_mirror.join(RAW_MIRROR_VERSION_DIR).exists(),
            "raw mirror capture must not create redirected archive state outside data_dir"
        );
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_symlinked_blob_directory_component() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let root = data_dir
            .join(RAW_MIRROR_ROOT_DIR)
            .join(RAW_MIRROR_VERSION_DIR);
        let source_path = temp.path().join("source.jsonl");
        let outside_blobs = temp.path().join("outside-blobs");
        let source_bytes = b"{\"type\":\"message\",\"text\":\"do not redirect blobs\"}\n";

        fs::create_dir_all(&root).expect("raw mirror root");
        fs::create_dir_all(&outside_blobs).expect("outside blobs dir");
        fs::write(&source_path, source_bytes).expect("write source");
        std::os::unix::fs::symlink(&outside_blobs, root.join("blobs")).expect("symlink blobs dir");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("symlinked blob directory must be rejected");

        assert!(
            err.to_string().contains("symlink raw mirror dir"),
            "unexpected symlink-blob-dir error: {err:#}"
        );
        assert!(
            !outside_blobs.join(RAW_MIRROR_HASH_ALGORITHM).exists(),
            "raw mirror capture must not create redirected blob state outside data_dir"
        );
        assert!(
            !root.join("manifests").exists(),
            "failed blob publish must not write a manifest"
        );
        assert_eq!(fs::read(&source_path).expect("source bytes"), source_bytes);
    }

    #[test]
    fn capture_source_file_rejects_non_file_sources() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_dir = temp.path().join("source-dir");
        fs::create_dir(&source_dir).expect("source dir");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_dir,
            db_links: &[],
        })
        .expect_err("directory source should be rejected");
        assert!(
            err.to_string().contains("non-file source"),
            "unexpected non-file-source error: {err}"
        );
        assert!(
            !data_dir.join(RAW_MIRROR_ROOT_DIR).exists(),
            "rejected non-file sources must not initialize raw mirror storage"
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_unreadable_sources_without_manifest() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("unreadable.jsonl");
        fs::write(&source_path, b"private session bytes\n").expect("source");
        fs::set_permissions(&source_path, fs::Permissions::from_mode(0o000))
            .expect("make source unreadable");

        // root (or CAP_DAC_OVERRIDE) bypasses POSIX permission checks, so the
        // rejection under test cannot trigger. Probe instead of asserting a
        // uid so the skip covers capability-granted environments too.
        if fs::File::open(&source_path).is_ok() {
            eprintln!(
                "skipping capture_source_file_rejects_unreadable_sources_without_manifest: \
                 process bypasses POSIX permission checks (root/CAP_DAC_OVERRIDE)"
            );
            let _ = fs::set_permissions(&source_path, fs::Permissions::from_mode(0o600));
            return;
        }

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        })
        .expect_err("unreadable source should be rejected");
        fs::set_permissions(&source_path, fs::Permissions::from_mode(0o600))
            .expect("restore source perms");
        assert!(
            err.to_string().contains("open raw mirror source"),
            "unexpected unreadable-source error: {err}"
        );
        assert!(
            !data_dir.join("raw-mirror/v1/manifests").exists(),
            "failed unreadable-source captures must not publish manifests"
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_source_file_rejects_symlink_sources() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let real_source = temp.path().join("real.jsonl");
        let symlink_source = temp.path().join("link.jsonl");
        fs::write(&real_source, b"secret session").expect("write source");
        symlink(&real_source, &symlink_source).expect("symlink");

        let err = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &symlink_source,
            db_links: &[],
        })
        .expect_err("symlink source should be rejected");
        assert!(
            err.to_string().contains("symlink source"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn capture_source_file_routes_through_policy_and_pauses_when_budget_exceeded() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let source_path = temp.path().join("oversized.jsonl");
        let payload = vec![b'x'; 2048];
        fs::write(&source_path, &payload).expect("write source");

        let err = policy::capture(
            RawMirrorCaptureInput {
                data_dir: &data_dir,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source_path,
                db_links: &[],
            },
            RAW_MIRROR_CHUNK_THRESHOLD_BYTES,
            RAW_MIRROR_CHUNK_SIZE_BYTES,
            policy::RawMirrorRetentionPolicy {
                max_bytes: 32,
                min_free_bytes: 0,
            },
        )
        .expect_err("capture exceeding retention budget should pause");

        let paused = err
            .downcast_ref::<policy::RawMirrorCapturePaused>()
            .expect("error should downcast to RawMirrorCapturePaused");
        assert_eq!(paused.max_bytes, 32);
        assert!(paused.requested_bytes >= 2048);
        assert!(
            !data_dir.join("raw-mirror/v1/manifests").exists(),
            "paused capture must not publish manifests"
        );
    }
}
