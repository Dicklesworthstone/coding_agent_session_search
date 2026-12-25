//! Stale-on-read index catch-up: spawn a detached, low-priority incremental
//! `cass index` when a read path (search, pack, TUI launch, daemon tick)
//! notices the index is behind, or its last successful source scan is overdue.
//!
//! Design constraints:
//!
//! * **Never block the read.** The caller serves its current (possibly stale)
//!   results immediately; the catch-up runs in a separate process that
//!   outlives the caller. Later reads see new sessions after it publishes.
//! * **Source freshness is separate from index health.** A healthy generation
//!   does not prove that new provider files have been scanned (GH #514). After
//!   five minutes since `last_indexed_at`, the next eligible read requests an
//!   incremental scan even when `stale` is false and no pending count is known.
//!   This is not a timer or a promise to finish indexing within five minutes.
//!   No provider directory is walked by the read path. Override the interval
//!   with `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS`; zero disables only this cadence,
//!   leaving stale/partial/pending catch-up and the global opt-out unchanged.
//! * **At most one catch-up at a time, machine-wide per data dir.** The
//!   spawned child takes the normal `index-run.lock`, so it cannot race a
//!   foreground `cass index`; this module additionally checks that lock
//!   before spawning and serializes spawners with a tiny flock so N parallel
//!   agent searches spawn one child, not N.
//! * **Bounded churn.** A cooldown (default 5 min) prevents a burst of
//!   searches against a busy session directory from re-spawning the indexer
//!   every time a file changes. The active-writer window inside the indexer
//!   already defers files that are still being written.
//! * **Opt-out.** `CASS_AUTO_REFRESH=0` disables the behaviour entirely.
//! * **A child that dies is not respawned blindly.** The child inherits the
//!   spawner's cgroup (an agent session capped at 16 GB, say) and can be
//!   OOM-killed, stall-aborted, or crash without ever advancing
//!   `last_indexed_at`. On 2026-09-03 that turned every stale read of a
//!   10 GB archive into another hour-long doomed run. So the next evaluation
//!   compares the index watermark with the last spawn: a spawn the index did
//!   not outlive counts as a failure, failures space the next attempt out
//!   (1 h, then 6 h), and three in a row trip the breaker — no more
//!   auto-spawns until *any* run completes and advances the watermark. A run
//!   that only finished the search index of an interrupted run advances no
//!   watermark either; one of those per streak is not counted. The state is
//!   surfaced by `search --robot-meta`, `status --json`, `schedule status`,
//!   and `doctor`.
//!
//! The child is `cass index --background --json --no-progress-events`, which
//! applies `nice`/`ionice` to itself before doing any work.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Default minimum spacing between two auto-spawned catch-up runs.
pub const DEFAULT_COOLDOWN_SECS: u64 = 300;

/// Successful-scan age after which reads request another incremental pass.
/// Unlike the spawn cooldown, a successful foreground or scheduled run resets
/// this clock too. It does not change the health surface's stale threshold.
pub const DEFAULT_SOURCE_SCAN_SECS: u64 = 300;

/// Spacing after an auto-spawned catch-up ended without advancing the index,
/// indexed by `consecutive_failures - 1`, measured from the moment the failure
/// was detected. The last entry also covers any longer streak below the trip
/// threshold.
pub const FAILURE_BACKOFF_SECS: [u64; 2] = [3_600, 6 * 3_600];

/// Consecutive failed catch-ups that trip the breaker: no auto-spawn until a
/// run (foreground `cass index`, scheduled, or a later manual full run)
/// completes and advances `last_indexed_at`.
pub const FAILURE_TRIP_THRESHOLD: u32 = 3;

/// Default nice value applied by `cass index --background`.
pub const DEFAULT_BACKGROUND_NICE: i32 = 15;

/// Default ionice class applied by `cass index --background` (3 = idle).
pub const DEFAULT_BACKGROUND_IONICE_CLASS: u32 = 3;

/// Resolved auto-refresh policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoRefreshPolicy {
    pub enabled: bool,
    pub cooldown: Duration,
}

impl Default for AutoRefreshPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            cooldown: Duration::from_secs(DEFAULT_COOLDOWN_SECS),
        }
    }
}

impl AutoRefreshPolicy {
    /// `CASS_AUTO_REFRESH` (default on; `0`/`false`/`no`/`off` disables) and
    /// `CASS_AUTO_REFRESH_COOLDOWN_SECS` (default 300).
    pub fn from_env() -> Self {
        let enabled = dotenvy::var("CASS_AUTO_REFRESH")
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(true);
        let cooldown = dotenvy::var("CASS_AUTO_REFRESH_COOLDOWN_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(DEFAULT_COOLDOWN_SECS));
        Self { enabled, cooldown }
    }
}

/// What happened when a read path asked for a catch-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AutoRefreshOutcome {
    /// A detached `cass index --background` child was started.
    Spawned { pid: u32, reason: String },
    /// `CASS_AUTO_REFRESH=0`.
    Disabled,
    /// Another cass index run already holds the data-dir index lock.
    IndexRunActive,
    /// A catch-up ran too recently.
    Cooldown { remaining_secs: u64 },
    /// Another process is spawning right now.
    GuardBusy,
    /// Could not start the child process.
    SpawnFailed { error: String },
    /// The previous auto-spawned catch-up ended without advancing the index;
    /// the next attempt waits out an escalated spacing.
    BackedOff {
        consecutive_failures: u32,
        remaining_secs: u64,
        detail: String,
    },
    /// [`FAILURE_TRIP_THRESHOLD`] catch-ups in a row failed; auto-spawn stays
    /// off until a run completes and advances `last_indexed_at`.
    Tripped {
        consecutive_failures: u32,
        detail: String,
    },
}

impl AutoRefreshOutcome {
    pub fn spawned(&self) -> bool {
        matches!(self, Self::Spawned { .. })
    }
}

/// Durable record of the last auto-spawn, used for the cooldown and surfaced
/// by `cass status`/`schedule status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRefreshState {
    pub last_spawn_ms: i64,
    pub last_pid: u32,
    pub last_reason: String,
    /// Auto-spawned catch-ups in a row that ended without advancing
    /// `last_indexed_at`. Reset to zero as soon as any run advances it.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// The spawn (`last_spawn_ms`) whose outcome has already been acknowledged:
    /// either its failure was counted or a successful watermark was observed.
    /// This also prevents a later stale snapshot from failing a completed run.
    #[serde(default)]
    pub failure_counted_for_spawn_ms: i64,
    /// When the most recent failure was detected; the backoff clock starts
    /// here, not at the spawn (the doomed child may itself have run for an
    /// hour).
    #[serde(default)]
    pub last_failure_detected_ms: i64,
    /// What the most recent failure looked like, for `status`/`doctor`.
    #[serde(default)]
    pub last_failure: Option<String>,
    /// The one spawn of this streak that was excused for finishing the search
    /// index without reading sessions (see [`excuse_rebuild_only_spawn`]).
    /// Zero until that happens; reset to zero together with the streak.
    #[serde(default)]
    pub rebuild_only_spawn_ms: i64,
}

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auto-refresh-state.json")
}

pub fn guard_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auto-refresh.spawn.lock")
}

/// stdout+stderr of the most recent detached child (truncated per spawn).
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auto-refresh.log")
}

pub fn load_state(data_dir: &Path) -> Option<AutoRefreshState> {
    let raw = std::fs::read_to_string(state_path(data_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_state(data_dir: &Path, state: &AutoRefreshState) -> std::io::Result<()> {
    let path = state_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    let mut file = File::create(&tmp)?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ms.to_string())
}

fn freshness_timestamp_ms(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Latest successful refresh watermark carried by a freshness block.
///
/// `last_indexed_at` proves a lexical publication. `source_scan_completed_at_ms`
/// proves that source discovery completed even when the scan was a no-op and no
/// lexical generation needed publication. Treating those as one clock was the
/// GH #514 blind spot: a clean scan could not reset stale-on-read cadence or the
/// detached-child breaker.
pub fn last_indexed_at_ms_from_freshness(index_freshness: &serde_json::Value) -> Option<i64> {
    [
        freshness_timestamp_ms(index_freshness.get("last_indexed_at")),
        freshness_timestamp_ms(index_freshness.get("source_scan_completed_at_ms")),
    ]
    .into_iter()
    .flatten()
    .filter(|value| *value > 0)
    .max()
}

/// Read the canonical source-scan watermark without mutating the archive.
/// Missing/unreadable metadata is unknown, never synthesized as epoch zero.
pub fn source_scan_completed_at_ms_from_db(db_path: &Path) -> Option<i64> {
    let storage = crate::storage::sqlite::FrankenStorage::open_readonly(db_path).ok()?;
    storage
        .get_last_scan_ts()
        .ok()
        .flatten()
        .filter(|value| *value > 0)
}

/// Inject `source_scan_completed_at_ms` from the canonical database into a
/// freshness object when absent so `catch_up_reason` and
/// `last_indexed_at_ms_from_freshness` honor completed no-op source scans
/// without altering robot schema outputs.
pub fn enrich_freshness_with_source_scan_watermark(
    freshness: &serde_json::Value,
    db_path: &Path,
) -> Option<serde_json::Value> {
    if freshness
        .get("source_scan_completed_at_ms")
        .is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let scan_ms = source_scan_completed_at_ms_from_db(db_path)?;
    let mut enriched = freshness.clone();
    if let serde_json::Value::Object(map) = &mut enriched {
        map.insert(
            "source_scan_completed_at_ms".to_string(),
            serde_json::Value::Number(scan_ms.into()),
        );
        return Some(enriched);
    }
    None
}

/// Pure source-scan cadence policy. A missing watermark means a scan is due;
/// zero disables age-triggered scans. Future timestamps are treated as fresh
/// rather than causing a spawn storm after a wall-clock correction.
pub fn source_scan_is_due(completed_at_ms: Option<i64>, now_ms: i64, threshold: Duration) -> bool {
    if threshold.is_zero() {
        return false;
    }
    let Some(completed_at_ms) = completed_at_ms.filter(|value| *value > 0) else {
        return true;
    };
    let Some(elapsed_ms) = now_ms.checked_sub(completed_at_ms) else {
        return false;
    };
    if elapsed_ms < 0 {
        return false;
    }
    Duration::from_millis(u64::try_from(elapsed_ms).unwrap_or(u64::MAX)) >= threshold
}

/// Report source currency independently of lexical publication freshness.
/// Missing or sentinel watermarks remain unknown; an explicitly disabled age
/// trigger is never overdue. This uses metadata already read by status.
pub(crate) fn source_scan_currency_at(
    completed_at_ms: Option<i64>,
    now_ms: i64,
    interval: Duration,
) -> serde_json::Value {
    let completed_at_ms = completed_at_ms.filter(|value| *value > 0);
    let age_seconds = completed_at_ms.map(|value| now_ms.saturating_sub(value).max(0) / 1_000);
    let overdue = if interval.is_zero() {
        Some(false)
    } else {
        completed_at_ms.map(|value| source_scan_is_due(Some(value), now_ms, interval))
    };
    serde_json::json!({
        "last_completed_at_ms": completed_at_ms,
        "age_seconds": age_seconds,
        "interval_seconds": interval.as_secs(),
        "overdue": overdue,
    })
}

/// How recent another source scan must be for the resident daemon to skip a
/// periodic index tick. The read-path cadence caps it, but the daemon's own
/// `CASS_DAEMON_INDEX_INTERVAL_SECS` bounds it too: a 60 s interval must not
/// silently become the 300 s read-path cadence, and
/// `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS=0`, which disables only the read-path
/// cadence, must not stop the daemon. Half the interval leaves room for the
/// daemon's own previous child to finish without its scan making the next
/// tick look redundant.
pub fn daemon_source_scan_freshness_window(
    daemon_interval: Duration,
    source_scan_interval: Duration,
) -> Duration {
    let own = daemon_interval / 2;
    if source_scan_interval.is_zero() {
        own
    } else {
        source_scan_interval.min(own)
    }
}

/// Daemon helper: is a periodic index pass due, given the canonical
/// source-scan watermark? This is a metadata read only; it performs no scan.
pub fn source_scan_due_for_daemon(db_path: &Path, daemon_interval: Duration) -> bool {
    source_scan_is_due(
        source_scan_completed_at_ms_from_db(db_path),
        now_ms(),
        daemon_source_scan_freshness_window(daemon_interval, source_scan_interval_from_env()),
    )
}

/// What the breaker says about spawning right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BreakerVerdict {
    Closed,
    BackedOff { remaining_secs: u64 },
    Tripped,
}

/// Judge the previous auto-spawn against the index watermark the caller just
/// observed, updating the streak in `state` (persist it when it changed).
///
/// A spawn the watermark did not outlive is a failed catch-up: the child was
/// OOM-killed, stall-aborted, or crashed before `last_indexed_at` was written.
/// Each spawn is counted once. Any watermark at or past the spawn — that child
/// finishing, a foreground `cass index`, the scheduler — resets the streak.
/// Missing or sentinel watermarks cannot judge a new outcome or erase a known
/// failure: preserve the recorded breaker without mutating its evidence.
/// Once success is observed, older snapshots cannot fail that same spawn.
pub fn judge_previous_spawn(
    state: &mut AutoRefreshState,
    last_indexed_at_ms: Option<i64>,
    now_ms: i64,
    child_log: &Path,
) -> BreakerVerdict {
    if state.last_spawn_ms <= 0 {
        return BreakerVerdict::Closed;
    }
    let Some(watermark) = last_indexed_at_ms.filter(|value| *value > 0) else {
        return recorded_breaker_verdict(state, now_ms);
    };
    if watermark >= state.last_spawn_ms {
        state.consecutive_failures = 0;
        state.failure_counted_for_spawn_ms = state.last_spawn_ms;
        state.last_failure = None;
        state.last_failure_detected_ms = 0;
        state.rebuild_only_spawn_ms = 0;
        return BreakerVerdict::Closed;
    }
    if state.failure_counted_for_spawn_ms != state.last_spawn_ms {
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.failure_counted_for_spawn_ms = state.last_spawn_ms;
        state.last_failure_detected_ms = now_ms;
        state.last_failure = Some(format!(
            "background catch-up pid {} spawned {} ({}) ended without advancing the index \
             (last_indexed_at {}); its output is in {}",
            state.last_pid,
            rfc3339(state.last_spawn_ms),
            state.last_reason,
            rfc3339(watermark),
            child_log.display()
        ));
    }
    recorded_breaker_verdict(state, now_ms)
}

/// When the live search index was last completed for this archive, according to
/// its rebuild checkpoint. `None` when it is missing, unreadable, unfinished or
/// belongs to another database.
fn lexical_rebuild_completed_at_ms(data_dir: &Path, db_path: &Path) -> Option<i64> {
    let index_path = crate::search::tantivy::expected_index_dir(data_dir);
    let checkpoint = super::load_lexical_rebuild_state(&index_path)
        .ok()
        .flatten()?;
    (checkpoint.completed && crate::stored_path_identity_matches(&checkpoint.db.db_path, db_path))
        .then_some(checkpoint.updated_at_ms)
}

/// Do not count a catch-up as failed when it finished the search index.
///
/// After an interrupted run, the next `cass index` only completes that run's
/// search index and leaves the sessions to the run after it (its report says
/// `"sources_scanned": false`). No watermark advances, so the breaker took this
/// success for a dead child, and one such run after two failures turned
/// auto-refresh off for good on an archive whose index had just been rebuilt.
///
/// One spawn per streak is excused, and the streak itself is kept. An archive
/// that rebuilds again and again without ever reaching its sessions therefore
/// still trips. A spawn that an earlier build already counted is taken back,
/// which reopens a breaker that tripped this way.
fn excuse_rebuild_only_spawn(
    state: &mut AutoRefreshState,
    last_indexed_at_ms: Option<i64>,
    rebuild_completed_at_ms: Option<i64>,
) {
    let spawn = state.last_spawn_ms;
    let read_no_sessions =
        last_indexed_at_ms.is_some_and(|watermark| watermark > 0 && watermark < spawn);
    let finished_index = rebuild_completed_at_ms.is_some_and(|completed| completed >= spawn);
    if spawn <= 0 || !read_no_sessions || !finished_index || state.rebuild_only_spawn_ms > 0 {
        return;
    }
    if state.failure_counted_for_spawn_ms == spawn {
        if state.consecutive_failures == 0 {
            // Already acknowledged as a success; this snapshot is older.
            return;
        }
        state.consecutive_failures -= 1;
        if state.consecutive_failures == 0 {
            state.last_failure = None;
            state.last_failure_detected_ms = 0;
        } else {
            state.last_failure = Some(format!(
                "background catch-up pid {} spawned {} ({}) finished the search index but read \
                 no session files; the catch-ups before it failed",
                state.last_pid,
                rfc3339(spawn),
                state.last_reason
            ));
        }
    }
    state.failure_counted_for_spawn_ms = spawn;
    state.rebuild_only_spawn_ms = spawn;
}

/// Evaluate durable failure evidence independently of metadata availability.
fn recorded_breaker_verdict(state: &AutoRefreshState, now_ms: i64) -> BreakerVerdict {
    if state.consecutive_failures >= FAILURE_TRIP_THRESHOLD {
        return BreakerVerdict::Tripped;
    }
    if state.consecutive_failures == 0 {
        return BreakerVerdict::Closed;
    }
    let step = usize::try_from(state.consecutive_failures - 1).unwrap_or(usize::MAX);
    let backoff_ms =
        i128::from(FAILURE_BACKOFF_SECS[step.min(FAILURE_BACKOFF_SECS.len() - 1)]) * 1000;
    // A backwards clock step can make elapsed time negative. Widen before
    // subtracting so neither it nor the round-up overflows at i64 boundaries.
    let elapsed_ms = i128::from(now_ms) - i128::from(state.last_failure_detected_ms);
    if elapsed_ms >= backoff_ms {
        return BreakerVerdict::Closed;
    }
    let remaining_ms = backoff_ms - elapsed_ms;
    BreakerVerdict::BackedOff {
        remaining_secs: u64::try_from((remaining_ms + 999) / 1000).unwrap_or(u64::MAX),
    }
}

/// Keep the scheduler's existing no-watermark full-pass exemption explicit.
/// Unknown metadata on an ordinary catch-up is not that exemption.
fn spawn_breaker_verdict(
    state: &mut AutoRefreshState,
    full: bool,
    last_indexed_at_ms: Option<i64>,
    now_ms: i64,
    child_log: &Path,
) -> BreakerVerdict {
    if full && last_indexed_at_ms.is_none() {
        BreakerVerdict::Closed
    } else {
        judge_previous_spawn(state, last_indexed_at_ms, now_ms, child_log)
    }
}

/// Decide whether a freshness snapshot (the `index_freshness` block that
/// `cass search --robot-meta` and `cass status` emit) warrants a catch-up.
/// Returns the reason string that will be recorded, or `None`.
pub fn catch_up_reason(index_freshness: &serde_json::Value) -> Option<&'static str> {
    catch_up_reason_at(index_freshness, now_ms(), source_scan_interval_from_env())
}

fn parse_source_scan_interval(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

pub(crate) fn source_scan_interval_from_env() -> Duration {
    let default = Duration::from_secs(DEFAULT_SOURCE_SCAN_SECS);
    let Ok(value) = dotenvy::var("CASS_AUTO_REFRESH_SOURCE_SCAN_SECS") else {
        return default;
    };
    parse_source_scan_interval(&value).unwrap_or_else(|| {
        warn!(
            default_secs = DEFAULT_SOURCE_SCAN_SECS,
            "invalid CASS_AUTO_REFRESH_SOURCE_SCAN_SECS; expected nonnegative integer seconds, using default"
        );
        default
    })
}

/// Pure policy: no source traversal, metadata writes, sleeps, or child startup.
/// The ordinary spawn path still enforces opt-out, locks, cooldown and breaker.
fn catch_up_reason_at(
    index_freshness: &serde_json::Value,
    now: i64,
    source_scan_interval: Duration,
) -> Option<&'static str> {
    let flag = |key: &str| {
        index_freshness
            .get(key)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    if !flag("exists") {
        // A missing index is a first-run problem for `cass index --full`,
        // not something to paper over from a read path.
        return None;
    }
    if flag("rebuilding") {
        return None;
    }
    if flag("partial") {
        return Some("index-partial");
    }
    if flag("stale") {
        return Some("index-stale");
    }
    let pending = index_freshness
        .get("pending_sessions")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if pending > 0 {
        return Some("pending-sessions");
    }
    if source_scan_interval.is_zero() {
        return None;
    }
    // Missing, malformed, sentinel and future watermarks cannot prove age.
    // Do not replace them with epoch zero and launch on every otherwise
    // healthy read. Explicit unhealthy flags above keep their existing policy.
    let last_scan = last_indexed_at_ms_from_freshness(index_freshness)?;
    if last_scan <= 0 {
        return None;
    }
    let elapsed_ms = u64::try_from(now.checked_sub(last_scan)?).ok()?;
    (Duration::from_millis(elapsed_ms) >= source_scan_interval).then_some("source-scan-overdue")
}

/// Cooldown check factored out for tests.
pub fn cooldown_remaining(
    state: Option<&AutoRefreshState>,
    cooldown: Duration,
    now_ms: i64,
) -> Option<u64> {
    let last = state?.last_spawn_ms;
    if last <= 0 {
        return None;
    }
    if cooldown.is_zero() {
        return None;
    }
    // A clock correction or an unusually large configured interval must not
    // overflow while deciding whether launching another process is safe.
    // Every Duration in milliseconds and every difference of i64 timestamps
    // fits i128, including the addition used to round remaining seconds up.
    let elapsed_ms = i128::from(now_ms) - i128::from(last);
    let cooldown_ms = i128::from(cooldown.as_secs()) * 1000 + i128::from(cooldown.subsec_millis());
    if elapsed_ms >= cooldown_ms {
        None
    } else {
        let remaining_ms = cooldown_ms - elapsed_ms;
        Some(u64::try_from((remaining_ms + 999) / 1000).unwrap_or(u64::MAX))
    }
}

/// The absence of index-run.lock immediately after spawn is not proof that
/// the child exited: another read can arrive before it acquires that lock.
/// Leave an unjudged spawn alone during its ordinary cooldown. Recognized
/// failures still report their backoff immediately, and successful watermarks
/// still reset the breaker during cooldown. Zero keeps its explicit no-wait
/// meaning; this does not invent a separate liveness or PID-reuse heuristic.
fn unjudged_spawn_cooldown(
    state: Option<&AutoRefreshState>,
    cooldown: Duration,
    last_indexed_at_ms: Option<i64>,
    now: i64,
) -> Option<u64> {
    let state = state?;
    if state.failure_counted_for_spawn_ms == state.last_spawn_ms
        || last_indexed_at_ms.is_some_and(|watermark| watermark >= state.last_spawn_ms)
    {
        return None;
    }
    cooldown_remaining(Some(state), cooldown, now)
}

/// The exact argv (after the binary) used for a detached catch-up child.
/// Public so the scheduler and tests can pin the contract.
pub fn background_index_args(data_dir: &Path, db_path: &Path, full: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        OsString::from("--db"),
        db_path.as_os_str().to_os_string(),
        OsString::from("--color=never"),
        OsString::from("index"),
        OsString::from("--background"),
        OsString::from("--json"),
        OsString::from("--no-progress-events"),
        OsString::from("--data-dir"),
        data_dir.as_os_str().to_os_string(),
    ];
    if full {
        args.push(OsString::from("--full"));
    }
    args
}

/// Build the detached child command. stdio goes to `auto-refresh.log`
/// (truncated) so a misbehaving catch-up leaves evidence; the child is placed
/// in its own process group so closing the terminal that ran the original
/// `cass search` does not HUP it.
fn build_command(binary: &Path, data_dir: &Path, db_path: &Path, full: bool) -> Command {
    let mut cmd = build_detached_command(
        binary,
        &background_index_args(data_dir, db_path, full),
        &log_path(data_dir),
    );
    cmd.env("CASS_INDEX_NO_PROGRESS_EVENTS", "1");
    cmd
}

/// Log file for the detached analytics rollup rebuild the TUI spawns (GH #395).
pub fn analytics_rebuild_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("analytics-rebuild.log")
}

/// The exact argv (after the binary) for a detached analytics rollup rebuild.
///
/// Track A only: that is what the TUI dashboard reads, and Track B's token
/// ledger has its own scheduled path. `--json` keeps the child's stdout a
/// single parseable receipt in the log file.
pub fn background_analytics_rebuild_args(data_dir: &Path, db_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--db"),
        db_path.as_os_str().to_os_string(),
        OsString::from("--color=never"),
        OsString::from("analytics"),
        OsString::from("rebuild"),
        OsString::from("--json"),
        OsString::from("--data-dir"),
        data_dir.as_os_str().to_os_string(),
    ]
}

/// Spawn a detached `cass analytics rebuild` for `db_path` (GH #395).
///
/// The TUI used to run the full rollup rebuild in-process on its effects
/// thread when the dashboard found no rollups; on a multi-million-message
/// archive that is a multi-GB, multi-minute allocation storm that froze the
/// UI. The child inherits the same detachment as the index catch-up (own
/// process group, stdio to a log, no nested auto-refresh) and is fire-and-
/// forget: the caller reports "rebuilding in the background" and reloads the
/// dashboard later. Returns the child pid.
///
/// # Errors
///
/// Returns a message when the current executable cannot be resolved or the
/// child cannot be spawned.
pub fn spawn_detached_analytics_rebuild(data_dir: &Path, db_path: &Path) -> Result<u32, String> {
    let binary = std::env::current_exe()
        .map_err(|error| format!("cannot resolve the running cass binary: {error}"))?;
    let mut cmd = build_detached_command(
        &binary,
        &background_analytics_rebuild_args(data_dir, db_path),
        &analytics_rebuild_log_path(data_dir),
    );
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("cannot spawn detached analytics rebuild: {error}"))?;
    let pid = child.id();
    info!(pid, db_path = %db_path.display(), "spawned detached analytics rollup rebuild");
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// glibc arena cap for background index children (2l1b0.72).
///
/// With glibc's default of eight arenas per core, a full lexical rebuild of
/// the owner's archive peaked at 19.7 and 19.8 GB anonymous RSS (two runs);
/// with `MALLOC_ARENA_MAX=2` the same rebuild on the same copy peaked at 13.1
/// and 17.4 GB, and with 8 arenas at 18.5 GB, with no consistent difference
/// in wall time. After the rebuild ~11 GB sat freed but retained in arenas.
/// Background runs are the ones that live inside memory-capped scopes and
/// were OOM-killed. An operator's own setting wins. Non-glibc allocators
/// ignore the variable.
pub(crate) fn cap_malloc_arenas_for_background_child(cmd: &mut Command) {
    if dotenvy::var("MALLOC_ARENA_MAX").is_err() {
        cmd.env("MALLOC_ARENA_MAX", BACKGROUND_MALLOC_ARENA_MAX);
    }
}

pub(crate) const BACKGROUND_MALLOC_ARENA_MAX: &str = "2";

/// Shared shape of every detached cass child: stdio to `log`, own process
/// group, and `CASS_AUTO_REFRESH=0` so a child never spawns children.
fn build_detached_command(binary: &Path, args: &[OsString], log: &Path) -> Command {
    // ubs:ignore — `binary` is always `std::env::current_exe()` (the running
    // cass), never user-supplied input; same pattern as daemon auto-spawn.
    let mut cmd = Command::new(binary);
    cmd.args(args);
    // The child never searches, but be explicit: a catch-up must not spawn
    // catch-ups.
    cmd.env("CASS_AUTO_REFRESH", "0");
    cap_malloc_arenas_for_background_child(&mut cmd);
    cmd.stdin(Stdio::null());
    match File::create(log) {
        Ok(log) => {
            match log.try_clone() {
                Ok(err_log) => {
                    cmd.stderr(Stdio::from(err_log));
                }
                Err(_) => {
                    cmd.stderr(Stdio::null());
                }
            }
            cmd.stdout(Stdio::from(log));
        }
        Err(_) => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd
}

/// Spawn a detached incremental catch-up if policy, locks, and cooldown allow.
///
/// `reason` is recorded in the state file and returned in the outcome so
/// robot callers can see *why* a child was started.
pub fn maybe_spawn_background_index_refresh(
    data_dir: &Path,
    db_path: &Path,
    reason: &str,
    last_indexed_at_ms: Option<i64>,
) -> AutoRefreshOutcome {
    refresh_with_watermark_reader(
        data_dir,
        db_path,
        reason,
        last_indexed_at_ms,
        AutoRefreshPolicy::from_env(),
        source_scan_completed_at_ms_from_db,
    )
}

/// Check cheap admission before opening the archive. In particular, opting
/// out must not wait for database recovery, and an active writer must not be
/// disturbed just to discover that a second index run cannot start.
fn refresh_with_watermark_reader(
    data_dir: &Path,
    db_path: &Path,
    reason: &str,
    last_indexed_at_ms: Option<i64>,
    policy: AutoRefreshPolicy,
    read_watermark: impl FnOnce(&Path) -> Option<i64>,
) -> AutoRefreshOutcome {
    if let Some(outcome) = refresh_admission(data_dir, reason, policy) {
        return outcome;
    }
    // A successful no-op scan is still successful catch-up work. Use the
    // canonical scan watermark to reset breaker/cooldown judgement even when
    // no lexical publication advanced `last_indexed_at`.
    let source_scan_completed_at_ms = read_watermark(db_path);
    let effective_watermark = [last_indexed_at_ms, source_scan_completed_at_ms]
        .into_iter()
        .flatten()
        .filter(|value| *value > 0)
        .max();
    maybe_spawn_with_policy(
        data_dir,
        db_path,
        reason,
        false,
        effective_watermark,
        policy,
    )
}

fn refresh_admission(
    data_dir: &Path,
    reason: &str,
    policy: AutoRefreshPolicy,
) -> Option<AutoRefreshOutcome> {
    if !policy.enabled {
        debug!(reason, "auto-refresh disabled via CASS_AUTO_REFRESH");
        return Some(AutoRefreshOutcome::Disabled);
    }
    if crate::search::asset_state::read_search_maintenance_snapshot(data_dir).active {
        debug!(reason, "auto-refresh skipped: index run already active");
        return Some(AutoRefreshOutcome::IndexRunActive);
    }
    None
}

/// Same as [`maybe_spawn_background_index_refresh`] but for a *full* pass
/// (scheduler nightly job / daemon tick with an explicit request).
pub fn maybe_spawn_background_full_index(
    data_dir: &Path,
    db_path: &Path,
    reason: &str,
) -> AutoRefreshOutcome {
    // The scheduler drives full passes on its own cadence; it does not hand
    // over a watermark, so the breaker cannot (and does not) judge them.
    maybe_spawn_with_policy(
        data_dir,
        db_path,
        reason,
        true,
        None,
        AutoRefreshPolicy::from_env(),
    )
}

pub fn maybe_spawn_with_policy(
    data_dir: &Path,
    db_path: &Path,
    reason: &str,
    full: bool,
    last_indexed_at_ms: Option<i64>,
    policy: AutoRefreshPolicy,
) -> AutoRefreshOutcome {
    if let Some(outcome) = refresh_admission(data_dir, reason, policy) {
        return outcome;
    }
    if let Err(error) = std::fs::create_dir_all(data_dir) {
        return AutoRefreshOutcome::SpawnFailed {
            error: format!("cannot create data dir {}: {error}", data_dir.display()),
        };
    }

    let guard = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(guard_path(data_dir))
    {
        Ok(file) => file,
        Err(error) => {
            return AutoRefreshOutcome::SpawnFailed {
                error: format!("cannot open spawn guard: {error}"),
            };
        }
    };
    if guard.try_lock_exclusive().is_err() {
        debug!(reason, "auto-refresh skipped: another process is spawning");
        return AutoRefreshOutcome::GuardBusy;
    }
    // A foreground indexer can acquire ownership after the first snapshot.
    // Recheck while serialized with other spawners; the child's own writer
    // lease remains the final authority if ownership changes again later.
    if let Some(outcome) = refresh_admission(data_dir, reason, policy) {
        let _ = FileExt::unlock(&guard);
        return outcome;
    }

    let now = now_ms();
    let mut state = load_state(data_dir);
    if let Some(remaining_secs) =
        unjudged_spawn_cooldown(state.as_ref(), policy.cooldown, last_indexed_at_ms, now)
    {
        debug!(
            reason,
            remaining_secs, "auto-refresh skipped: previous spawn is still in cooldown"
        );
        let _ = FileExt::unlock(&guard);
        return AutoRefreshOutcome::Cooldown { remaining_secs };
    }
    if let Some(current) = state.as_mut() {
        let before = current.clone();
        excuse_rebuild_only_spawn(
            current,
            last_indexed_at_ms,
            lexical_rebuild_completed_at_ms(data_dir, db_path),
        );
        let verdict =
            spawn_breaker_verdict(current, full, last_indexed_at_ms, now, &log_path(data_dir));
        if *current != before
            && let Err(error) = save_state(data_dir, current)
        {
            warn!(error = %error, "failed to persist auto-refresh breaker state");
        }
        let detail = current.last_failure.clone().unwrap_or_default();
        match verdict {
            BreakerVerdict::Closed => {}
            BreakerVerdict::BackedOff { remaining_secs } => {
                warn!(
                    reason,
                    consecutive_failures = current.consecutive_failures,
                    remaining_secs,
                    detail,
                    "auto-refresh backed off: the previous background catch-up did not advance the index"
                );
                let _ = FileExt::unlock(&guard);
                return AutoRefreshOutcome::BackedOff {
                    consecutive_failures: current.consecutive_failures,
                    remaining_secs,
                    detail,
                };
            }
            BreakerVerdict::Tripped => {
                warn!(
                    reason,
                    consecutive_failures = current.consecutive_failures,
                    detail,
                    "auto-refresh tripped: run `cass index` in the foreground; auto-spawn resumes once a run completes"
                );
                let _ = FileExt::unlock(&guard);
                return AutoRefreshOutcome::Tripped {
                    consecutive_failures: current.consecutive_failures,
                    detail,
                };
            }
        }
    }
    if let Some(remaining_secs) = cooldown_remaining(state.as_ref(), policy.cooldown, now) {
        debug!(reason, remaining_secs, "auto-refresh skipped: cooldown");
        let _ = FileExt::unlock(&guard);
        return AutoRefreshOutcome::Cooldown { remaining_secs };
    }

    let binary = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            let _ = FileExt::unlock(&guard);
            return AutoRefreshOutcome::SpawnFailed {
                error: format!("cannot resolve cass binary: {error}"),
            };
        }
    };

    let mut cmd = build_command(&binary, data_dir, db_path, full);
    let outcome = match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            info!(
                pid,
                reason,
                full,
                data_dir = %data_dir.display(),
                "spawned detached background index catch-up"
            );
            // The streak survives the spawn: a child that dies again is the
            // next consecutive failure, not the first.
            let new_state = AutoRefreshState {
                last_spawn_ms: now,
                last_pid: pid,
                last_reason: reason.to_string(),
                ..state.clone().unwrap_or_default()
            };
            if let Err(error) = save_state(data_dir, &new_state) {
                warn!(error = %error, "failed to persist auto-refresh state");
            }
            // Reap so a long-lived parent (TUI, daemon) never accumulates
            // zombies; a short-lived CLI parent simply exits and init adopts
            // the child.
            // ubs:ignore — detached reaper thread intentionally waits on the
            // spawned child to avoid zombies in long-lived parents.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            AutoRefreshOutcome::Spawned {
                pid,
                reason: reason.to_string(),
            }
        }
        Err(error) => {
            warn!(error = %error, "failed to spawn background index catch-up");
            AutoRefreshOutcome::SpawnFailed {
                error: error.to_string(),
            }
        }
    };
    let _ = FileExt::unlock(&guard);
    outcome
}

/// Lower the *current* process's scheduling priority. Called by
/// `cass index --background` before any work starts. Returns what was
/// applied for logging.
pub fn apply_background_priority() -> BackgroundPriority {
    let nice = dotenvy::var("CASS_BACKGROUND_NICE")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .map(|n| n.clamp(0, 19))
        .unwrap_or(DEFAULT_BACKGROUND_NICE);
    let ionice_class = dotenvy::var("CASS_BACKGROUND_IONICE_CLASS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|c| c.min(3))
        .unwrap_or(DEFAULT_BACKGROUND_IONICE_CLASS);
    #[cfg(unix)]
    {
        let monitor = crate::daemon::resource::ResourceMonitor::new();
        let nice_applied = monitor.apply_nice(nice);
        let ionice_applied = monitor.apply_ionice(ionice_class);
        BackgroundPriority {
            nice,
            nice_applied,
            ionice_class,
            ionice_applied,
        }
    }
    #[cfg(not(unix))]
    {
        BackgroundPriority {
            nice,
            nice_applied: false,
            ionice_class,
            ionice_applied: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct BackgroundPriority {
    pub nice: i32,
    pub nice_applied: bool,
    pub ionice_class: u32,
    pub ionice_applied: bool,
}

#[cfg(test)]
mod gh514_tests;

#[cfg(test)]
mod breaker_policy_tests;

#[cfg(test)]
mod admission_policy_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_refresh_is_enabled_by_default() {
        assert!(AutoRefreshPolicy::default().enabled);
    }

    /// 2l1b0.72: a detached index child gets the glibc arena cap unless the
    /// operator already chose one, which it then inherits unchanged.
    /// Negative control: before the cap the child env had no entry.
    #[test]
    fn background_index_child_caps_malloc_arenas_unless_the_operator_chose() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cmd = build_command(
            Path::new("/usr/bin/cass"),
            dir.path(),
            &dir.path().join("agent_search.db"),
            false,
        );
        let arena = cmd
            .get_envs()
            .find(|(key, _)| *key == "MALLOC_ARENA_MAX")
            .and_then(|(_, value)| value);
        if dotenvy::var("MALLOC_ARENA_MAX").is_ok() {
            assert_eq!(
                arena, None,
                "an operator setting is inherited, not replaced"
            );
        } else {
            assert_eq!(
                arena,
                Some(std::ffi::OsStr::new(BACKGROUND_MALLOC_ARENA_MAX))
            );
            assert_eq!(BACKGROUND_MALLOC_ARENA_MAX, "2");
        }
    }

    #[test]
    fn a_spawn_the_watermark_did_not_outlive_counts_once_and_backs_off() {
        let log = Path::new("/scratch/auto-refresh.log");
        let mut state = AutoRefreshState {
            last_spawn_ms: 1_000_000,
            last_pid: 42,
            last_reason: "index-stale".to_string(),
            ..AutoRefreshState::default()
        };
        let first = judge_previous_spawn(&mut state, Some(500_000), 5_000_000, log);
        assert_eq!(
            first,
            BreakerVerdict::BackedOff {
                remaining_secs: FAILURE_BACKOFF_SECS[0]
            }
        );
        assert_eq!(state.consecutive_failures, 1);
        assert_eq!(state.last_failure_detected_ms, 5_000_000);
        // Read again ten seconds later at the same watermark: the same
        // failure, not a second one.
        let again = judge_previous_spawn(&mut state, Some(500_000), 5_010_000, log);
        assert_eq!(
            again,
            BreakerVerdict::BackedOff {
                remaining_secs: FAILURE_BACKOFF_SECS[0] - 10
            }
        );
        assert_eq!(state.consecutive_failures, 1);
        let detail = state.last_failure.clone().expect("failure detail");
        assert!(
            detail.contains("pid 42")
                && detail.contains("index-stale")
                && detail.contains("auto-refresh.log"),
            "{detail}"
        );
        // Once the backoff elapses a new attempt is allowed; the streak stays
        // so a second dead child counts as failure two.
        let elapsed = 5_000_000 + i64::try_from(FAILURE_BACKOFF_SECS[0]).unwrap() * 1000;
        assert_eq!(
            judge_previous_spawn(&mut state, Some(500_000), elapsed, log),
            BreakerVerdict::Closed
        );
        assert_eq!(state.consecutive_failures, 1);
    }

    #[test]
    fn three_failed_spawns_trip_until_a_run_advances_the_watermark() {
        let log = Path::new("/scratch/auto-refresh.log");
        let mut state = AutoRefreshState::default();
        let mut now = 10_000_000_i64;
        for spawn in 1..=FAILURE_TRIP_THRESHOLD {
            state.last_spawn_ms = now;
            state.last_pid = spawn;
            // The child ran for an hour and died without writing the watermark.
            now += 3_600_000;
            let verdict = judge_previous_spawn(&mut state, Some(1), now, log);
            assert_eq!(state.consecutive_failures, spawn);
            if spawn < FAILURE_TRIP_THRESHOLD {
                assert!(
                    matches!(verdict, BreakerVerdict::BackedOff { .. }),
                    "{verdict:?}"
                );
                now += 7 * 3_600_000;
            } else {
                assert_eq!(verdict, BreakerVerdict::Tripped);
            }
        }
        // Still tripped a week later at the same watermark.
        assert_eq!(
            judge_previous_spawn(&mut state, Some(1), now + 7 * 86_400_000, log),
            BreakerVerdict::Tripped
        );
        // Any completed run resets the breaker.
        assert_eq!(
            judge_previous_spawn(&mut state, Some(now + 1), now + 2, log),
            BreakerVerdict::Closed
        );
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.last_failure.is_none());
        assert_eq!(state.last_failure_detected_ms, 0);
    }

    #[test]
    fn breaker_does_not_judge_without_a_watermark_or_a_prior_spawn() {
        let log = Path::new("/scratch/auto-refresh.log");
        let mut fresh = AutoRefreshState::default();
        assert_eq!(
            judge_previous_spawn(&mut fresh, Some(1), 2, log),
            BreakerVerdict::Closed
        );
        let mut spawned = AutoRefreshState {
            last_spawn_ms: 5,
            ..AutoRefreshState::default()
        };
        assert_eq!(
            judge_previous_spawn(&mut spawned, None, 6, log),
            BreakerVerdict::Closed
        );
        assert_eq!(spawned.consecutive_failures, 0);
    }

    #[test]
    fn spawn_path_backs_off_on_a_failed_previous_spawn_and_persists_the_streak() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        // A spawn an hour ago whose child never advanced the watermark (the
        // watermark is a day older than the spawn).
        let spawn_ms = now_ms() - 3_600_000;
        save_state(
            data_dir,
            &AutoRefreshState {
                last_spawn_ms: spawn_ms,
                last_pid: 4242,
                last_reason: "index-stale".to_string(),
                ..AutoRefreshState::default()
            },
        )
        .unwrap();
        let outcome = maybe_spawn_with_policy(
            data_dir,
            &data_dir.join("agent_search.db"),
            "index-stale",
            false,
            Some(spawn_ms - 86_400_000),
            AutoRefreshPolicy {
                enabled: true,
                cooldown: Duration::from_secs(1),
            },
        );
        match &outcome {
            AutoRefreshOutcome::BackedOff {
                consecutive_failures,
                remaining_secs,
                detail,
            } => {
                assert_eq!(*consecutive_failures, 1);
                assert!(
                    *remaining_secs > FAILURE_BACKOFF_SECS[0] - 60
                        && *remaining_secs <= FAILURE_BACKOFF_SECS[0],
                    "{remaining_secs}"
                );
                assert!(detail.contains("pid 4242"), "{detail}");
            }
            other => panic!("expected BackedOff, got {other:?}"),
        }
        let saved = load_state(data_dir).expect("state persisted");
        assert_eq!(saved.consecutive_failures, 1);
        assert_eq!(saved.failure_counted_for_spawn_ms, spawn_ms);
        assert_eq!(saved.last_pid, 4242, "no child was spawned");
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["outcome"], "backed_off");
        assert_eq!(json["consecutive_failures"], 1);

        // A completed run since the spawn resets the streak and lets the
        // ordinary cooldown decide (still inside it here: the state's spawn
        // time is what the cooldown reads, and it is an hour old, so the
        // 1 s cooldown has long expired — the spawn itself is attempted
        // against a missing binary path only in real runs; here we just
        // check the streak reset on disk).
        let mut reset = load_state(data_dir).unwrap();
        let verdict = judge_previous_spawn(
            &mut reset,
            Some(spawn_ms + 1),
            now_ms(),
            &log_path(data_dir),
        );
        assert_eq!(verdict, BreakerVerdict::Closed);
        assert_eq!(reset.consecutive_failures, 0);
        let tripped_json = serde_json::to_value(AutoRefreshOutcome::Tripped {
            consecutive_failures: FAILURE_TRIP_THRESHOLD,
            detail: "x".to_string(),
        })
        .unwrap();
        assert_eq!(tripped_json["outcome"], "tripped");
    }

    #[test]
    fn state_files_written_before_the_breaker_still_load() {
        let legacy =
            r#"{"last_spawn_ms": 1788455403951, "last_pid": 897803, "last_reason": "index-stale"}"#;
        let state: AutoRefreshState = serde_json::from_str(legacy).expect("legacy state parses");
        assert_eq!(state.last_pid, 897803);
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.failure_counted_for_spawn_ms, 0);
        assert!(state.last_failure.is_none());
    }

    #[test]
    fn last_indexed_at_ms_accepts_rfc3339_and_millis() {
        let stamp = "2026-08-14T12:00:00+00:00";
        let expected = chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .timestamp_millis();
        let rfc = serde_json::json!({ "last_indexed_at": stamp });
        assert_eq!(last_indexed_at_ms_from_freshness(&rfc), Some(expected));
        let millis = serde_json::json!({ "last_indexed_at": expected });
        assert_eq!(last_indexed_at_ms_from_freshness(&millis), Some(expected));
        let missing = serde_json::json!({ "last_indexed_at": null });
        assert_eq!(last_indexed_at_ms_from_freshness(&missing), None);
    }

    #[test]
    fn catch_up_reason_prefers_partial_then_stale_then_pending() {
        let base = serde_json::json!({"exists": true, "rebuilding": false});
        assert_eq!(catch_up_reason(&base), None);

        let partial = serde_json::json!({"exists": true, "partial": true, "stale": true});
        assert_eq!(catch_up_reason(&partial), Some("index-partial"));

        let stale = serde_json::json!({"exists": true, "stale": true, "pending_sessions": 3});
        assert_eq!(catch_up_reason(&stale), Some("index-stale"));

        let pending = serde_json::json!({"exists": true, "stale": false, "pending_sessions": 3});
        assert_eq!(catch_up_reason(&pending), Some("pending-sessions"));
    }

    #[test]
    fn catch_up_reason_never_fires_for_missing_or_rebuilding_index() {
        let missing = serde_json::json!({"exists": false, "stale": true});
        assert_eq!(catch_up_reason(&missing), None);
        let rebuilding = serde_json::json!({"exists": true, "rebuilding": true, "stale": true});
        assert_eq!(catch_up_reason(&rebuilding), None);
    }

    #[test]
    fn source_scan_currency_keeps_publication_age_and_unknown_watermarks_separate() {
        for (completed, now, interval, expected_completed, age, overdue) in [
            (
                Some(1_000),
                300_999,
                300,
                Some(1_000),
                Some(299),
                Some(false),
            ),
            (
                Some(1_000),
                301_000,
                300,
                Some(1_000),
                Some(300),
                Some(true),
            ),
            (
                Some(301_001),
                301_000,
                300,
                Some(301_001),
                Some(0),
                Some(false),
            ),
            (None, 301_000, 300, None, None, None),
            (Some(0), 301_000, 300, None, None, None),
            (Some(-1), 301_000, 300, None, None, None),
            (None, 301_000, 0, None, None, Some(false)),
            (Some(1_000), 301_000, 0, Some(1_000), Some(300), Some(false)),
        ] {
            assert_eq!(
                source_scan_currency_at(completed, now, Duration::from_secs(interval)),
                serde_json::json!({
                    "last_completed_at_ms": expected_completed,
                    "age_seconds": age,
                    "interval_seconds": interval,
                    "overdue": overdue,
                }),
                "completed={completed:?}, now={now}, interval={interval}"
            );
        }
        let future = source_scan_currency_at(Some(i64::MAX), i64::MIN, Duration::from_secs(300));
        assert_eq!(future["age_seconds"], 0);
        assert_eq!(future["overdue"], false);
    }

    #[test]
    fn gh514_healthy_generation_requests_an_overdue_source_scan() {
        let last_scan = 1_800_000_000_000_i64;
        let freshness = serde_json::json!({
            "exists": true, "rebuilding": false, "partial": false,
            "stale": false, "pending_sessions": 0, "last_indexed_at": last_scan,
        });
        let before = freshness.clone();
        let interval = Duration::from_secs(DEFAULT_SOURCE_SCAN_SECS);
        for (age, expected) in [
            (0, None),
            (299_999, None),
            (300_000, Some("source-scan-overdue")),
            (29 * 60_000, Some("source-scan-overdue")),
        ] {
            assert_eq!(
                catch_up_reason_at(&freshness, last_scan + age, interval),
                expected
            );
        }
        // Source-scan admission is not a claim that the indexed generation
        // became unhealthy, nor a guess that any source has actually changed.
        assert_eq!(freshness, before);
    }

    #[test]
    fn gh514_successful_scan_resets_age_even_without_known_pending_sessions() {
        let now = 1_800_000_000_000_i64;
        let interval = Duration::from_secs(DEFAULT_SOURCE_SCAN_SECS);
        let mut freshness = serde_json::json!({
            "exists": true, "stale": false, "last_indexed_at": now - 300_000,
        });
        assert_eq!(
            catch_up_reason_at(&freshness, now, interval),
            Some("source-scan-overdue")
        );
        // Foreground, scheduled and no-op successful scans all publish the
        // same watermark; there is no separate auto-refresh-only age clock.
        freshness["last_indexed_at"] = serde_json::json!(now);
        assert_eq!(
            catch_up_reason_at(&freshness, now + 299_999, interval),
            None
        );
        assert_eq!(
            catch_up_reason_at(&freshness, now + 300_000, interval),
            Some("source-scan-overdue")
        );
    }

    #[test]
    fn gh514_scan_age_accepts_real_receipt_timestamps_and_millisecond_boundaries() {
        let stamp = "2026-10-10T00:00:00.125Z";
        let last_scan = chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .timestamp_millis();
        let interval = Duration::from_secs(60);
        for value in [serde_json::json!(stamp), serde_json::json!(last_scan)] {
            let freshness = serde_json::json!({"exists": true, "last_indexed_at": value});
            assert_eq!(
                catch_up_reason_at(&freshness, last_scan + 59_999, interval),
                None
            );
            assert_eq!(
                catch_up_reason_at(&freshness, last_scan + 60_000, interval),
                Some("source-scan-overdue")
            );
        }
    }

    #[test]
    fn gh514_scan_cadence_never_overrides_rebuild_or_existing_repair_reasons() {
        let now = 1_800_000_000_000_i64;
        let interval = Duration::from_secs(1);
        for (flags, expected) in [
            (serde_json::json!({}), None),
            (serde_json::json!({"exists": false}), None),
            (
                serde_json::json!({"exists": true, "rebuilding": true}),
                None,
            ),
            (
                serde_json::json!({"exists": true, "partial": true, "stale": true}),
                Some("index-partial"),
            ),
            (
                serde_json::json!({"exists": true, "stale": true, "pending_sessions": 1}),
                Some("index-stale"),
            ),
            (
                serde_json::json!({"exists": true, "pending_sessions": 1}),
                Some("pending-sessions"),
            ),
        ] {
            let mut freshness = flags;
            freshness["last_indexed_at"] = serde_json::json!(now - 300_000);
            assert_eq!(catch_up_reason_at(&freshness, now, interval), expected);
            // Zero disables age-based scans, not stale/partial/pending repair.
            assert_eq!(
                catch_up_reason_at(&freshness, now, Duration::ZERO),
                expected
            );
        }
        let healthy = serde_json::json!({"exists": true, "last_indexed_at": 1});
        assert_eq!(catch_up_reason_at(&healthy, now, Duration::ZERO), None);
    }

    #[test]
    fn gh514_unknown_or_future_scan_times_do_not_become_epoch_zero() {
        let now = 1_800_000_000_000_i64;
        let interval = Duration::from_secs(DEFAULT_SOURCE_SCAN_SECS);
        for value in [
            serde_json::Value::Null,
            serde_json::json!("not-a-timestamp"),
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(i64::MIN),
            serde_json::json!(i64::MAX),
            serde_json::json!(u64::MAX),
            serde_json::json!(now + 1),
            serde_json::json!(false),
        ] {
            let freshness = serde_json::json!({"exists": true, "last_indexed_at": value});
            assert_eq!(
                catch_up_reason_at(&freshness, now, interval),
                None,
                "{freshness}"
            );
        }
        let freshness = serde_json::json!({"exists": true, "last_indexed_at": 1});
        assert_eq!(catch_up_reason_at(&freshness, i64::MIN, interval), None);
        assert_eq!(
            catch_up_reason_at(&freshness, i64::MAX, Duration::from_secs(u64::MAX)),
            None
        );
    }

    #[test]
    fn gh514_source_scan_interval_is_separate_from_spawn_cooldown() {
        assert_eq!(
            parse_source_scan_interval(" 60 "),
            Some(Duration::from_secs(60))
        );
        assert_eq!(parse_source_scan_interval("0"), Some(Duration::ZERO));
        assert_eq!(
            parse_source_scan_interval(&u64::MAX.to_string()),
            Some(Duration::from_secs(u64::MAX))
        );
        for invalid in ["", "-1", "1.5", "false", "18446744073709551616"] {
            assert_eq!(parse_source_scan_interval(invalid), None);
        }
        let now = 1_800_000_000_000_i64;
        let freshness = serde_json::json!({"exists": true, "last_indexed_at": now - 60_000});
        assert_eq!(
            catch_up_reason_at(&freshness, now, Duration::from_secs(60)),
            Some("source-scan-overdue")
        );
        let recent_spawn = AutoRefreshState {
            last_spawn_ms: now - 1000,
            ..AutoRefreshState::default()
        };
        assert_eq!(
            cooldown_remaining(
                Some(&recent_spawn),
                AutoRefreshPolicy::default().cooldown,
                now
            ),
            Some(299)
        );
    }

    #[test]
    fn gh514_overdue_source_scan_keeps_global_opt_out_and_failed_run_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("disabled");
        let now = now_ms();
        let freshness = serde_json::json!({"exists": true, "last_indexed_at": now - 600_000});
        let reason = catch_up_reason_at(&freshness, now, Duration::from_secs(300)).unwrap();
        let disabled = maybe_spawn_with_policy(
            &missing,
            &missing.join("agent_search.db"),
            reason,
            false,
            last_indexed_at_ms_from_freshness(&freshness),
            AutoRefreshPolicy {
                enabled: false,
                ..AutoRefreshPolicy::default()
            },
        );
        assert_eq!(disabled, AutoRefreshOutcome::Disabled);
        assert!(!missing.exists());

        let prior = AutoRefreshState {
            last_spawn_ms: now - 3_600_000,
            last_pid: 4242,
            last_reason: reason.into(),
            ..AutoRefreshState::default()
        };
        save_state(dir.path(), &prior).unwrap();
        let blocked = maybe_spawn_with_policy(
            dir.path(),
            &dir.path().join("agent_search.db"),
            reason,
            false,
            Some(prior.last_spawn_ms - 1),
            AutoRefreshPolicy::default(),
        );
        assert!(matches!(
            blocked,
            AutoRefreshOutcome::BackedOff {
                consecutive_failures: 1,
                ..
            }
        ));
        assert_eq!(load_state(dir.path()).unwrap().last_pid, 4242);
        assert!(!log_path(dir.path()).exists(), "no child was started");
    }

    #[test]
    fn cooldown_remaining_rounds_up_and_expires() {
        let cooldown = Duration::from_secs(300);
        assert_eq!(cooldown_remaining(None, cooldown, 1_000_000), None);
        let state = AutoRefreshState {
            last_spawn_ms: 1_000_000,
            last_pid: 1,
            last_reason: "x".into(),
            ..AutoRefreshState::default()
        };
        assert_eq!(
            cooldown_remaining(Some(&state), cooldown, 1_000_000 + 1_500),
            Some(299)
        );
        assert_eq!(
            cooldown_remaining(Some(&state), cooldown, 1_000_000 + 299_999),
            Some(1)
        );
        assert_eq!(
            cooldown_remaining(Some(&state), cooldown, 1_000_000 + 300_000),
            None
        );
        let zero = AutoRefreshState::default();
        assert_eq!(cooldown_remaining(Some(&zero), cooldown, 5), None);
    }

    #[test]
    fn background_index_args_pin_the_child_contract() {
        let args = background_index_args(Path::new("/d"), Path::new("/d/agent_search.db"), false);
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "--db",
                "/d/agent_search.db",
                "--color=never",
                "index",
                "--background",
                "--json",
                "--no-progress-events",
                "--data-dir",
                "/d",
            ]
        );
        let full = background_index_args(Path::new("/d"), Path::new("/d/x.db"), true);
        assert_eq!(full.last().unwrap(), "--full");
    }

    #[test]
    fn disabled_policy_short_circuits_before_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created");
        let outcome = maybe_spawn_with_policy(
            &missing,
            &missing.join("agent_search.db"),
            "test",
            false,
            None,
            AutoRefreshPolicy {
                enabled: false,
                cooldown: Duration::from_secs(1),
            },
        );
        assert_eq!(outcome, AutoRefreshOutcome::Disabled);
        assert!(!missing.exists());
    }

    #[test]
    fn cooldown_blocks_a_second_spawn_without_starting_a_process() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        save_state(
            data_dir,
            &AutoRefreshState {
                last_spawn_ms: now_ms(),
                last_pid: 42,
                last_reason: "seed".into(),
                ..AutoRefreshState::default()
            },
        )
        .unwrap();
        let outcome = maybe_spawn_with_policy(
            data_dir,
            &data_dir.join("agent_search.db"),
            "test",
            false,
            None,
            AutoRefreshPolicy {
                enabled: true,
                cooldown: Duration::from_secs(3600),
            },
        );
        assert!(
            matches!(outcome, AutoRefreshOutcome::Cooldown { .. }),
            "{outcome:?}"
        );
        assert!(
            !log_path(data_dir).exists(),
            "no child must have been spawned"
        );
    }

    #[test]
    fn launch_cooldown_expires_without_erasing_failure_or_success_evidence() {
        let mut state = AutoRefreshState {
            last_spawn_ms: 1_000_000,
            last_pid: 42,
            last_reason: "source-scan-overdue".into(),
            ..AutoRefreshState::default()
        };
        let cooldown = Duration::from_secs(300);
        for watermark in [None, Some(999_999)] {
            assert_eq!(
                unjudged_spawn_cooldown(Some(&state), cooldown, watermark, 1_000_000),
                Some(300)
            );
            assert_eq!(
                unjudged_spawn_cooldown(Some(&state), cooldown, watermark, 1_299_999),
                Some(1)
            );
            assert_eq!(
                unjudged_spawn_cooldown(Some(&state), cooldown, watermark, 1_300_000),
                None
            );
        }
        assert_eq!(
            unjudged_spawn_cooldown(Some(&state), cooldown, Some(1_000_000), 1_000_000),
            None,
            "a completed catch-up must reset an earlier failure streak immediately"
        );
        assert_eq!(
            unjudged_spawn_cooldown(Some(&state), Duration::ZERO, Some(1), 1_000_000),
            None
        );
        state.failure_counted_for_spawn_ms = state.last_spawn_ms;
        state.consecutive_failures = 1;
        assert_eq!(
            unjudged_spawn_cooldown(Some(&state), cooldown, Some(1), 1_000_000),
            None,
            "a known failure must not be hidden behind launch grace"
        );
    }

    #[test]
    fn recent_unjudged_spawn_is_not_failed_by_a_burst_of_reads_before_its_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let state = AutoRefreshState {
            last_spawn_ms: now_ms(),
            last_pid: 4242,
            last_reason: "source-scan-overdue".into(),
            ..AutoRefreshState::default()
        };
        save_state(dir.path(), &state).unwrap();
        let state_before = std::fs::read(state_path(dir.path())).unwrap();
        std::fs::write(
            log_path(dir.path()),
            b"child has not acquired index-run.lock yet",
        )
        .unwrap();
        let log_before = std::fs::read(log_path(dir.path())).unwrap();
        // The decisive regression: a real freshness watermark is still older
        // than this spawn. Older tests used None, which never judged a failure.
        // File locks serialize parallel callers; none may inflate the streak,
        // truncate the child's log, or start another process in this window.
        std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for _ in 0..8 {
                threads.push(scope.spawn(|| {
                    maybe_spawn_with_policy(
                        dir.path(),
                        &dir.path().join("agent_search.db"),
                        "source-scan-overdue",
                        false,
                        Some(state.last_spawn_ms - 300_000),
                        AutoRefreshPolicy::default(),
                    )
                }));
            }
            for thread in threads {
                let outcome = thread.join().unwrap();
                assert!(
                    matches!(
                        outcome,
                        AutoRefreshOutcome::Cooldown { .. } | AutoRefreshOutcome::GuardBusy
                    ),
                    "{outcome:?}"
                );
            }
        });
        assert_eq!(load_state(dir.path()).unwrap(), state);
        assert_eq!(std::fs::read(state_path(dir.path())).unwrap(), state_before);
        assert_eq!(std::fs::read(log_path(dir.path())).unwrap(), log_before);
    }

    #[test]
    fn successful_watermark_resets_a_prior_streak_even_inside_launch_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let spawn = now_ms();
        save_state(
            dir.path(),
            &AutoRefreshState {
                last_spawn_ms: spawn,
                last_pid: 42,
                last_reason: "source-scan-overdue".into(),
                consecutive_failures: 2,
                failure_counted_for_spawn_ms: spawn - 86_400_000,
                last_failure_detected_ms: spawn - 86_000_000,
                last_failure: Some("prior unsuccessful catch-up".into()),
                rebuild_only_spawn_ms: 0,
            },
        )
        .unwrap();
        let outcome = maybe_spawn_with_policy(
            dir.path(),
            &dir.path().join("agent_search.db"),
            "source-scan-overdue",
            false,
            Some(spawn),
            AutoRefreshPolicy::default(),
        );
        assert!(matches!(outcome, AutoRefreshOutcome::Cooldown { .. }));
        let state = load_state(dir.path()).unwrap();
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.last_failure_detected_ms, 0);
        assert!(state.last_failure.is_none());
        assert_eq!(state.last_pid, 42);
        assert!(!log_path(dir.path()).exists());
    }

    #[test]
    fn recognized_failures_keep_backoff_even_with_a_long_launch_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let state = AutoRefreshState {
            last_spawn_ms: now - 1000,
            last_pid: 42,
            last_reason: "source-scan-overdue".into(),
            consecutive_failures: 2,
            failure_counted_for_spawn_ms: now - 1000,
            last_failure_detected_ms: now,
            last_failure: Some("recognized failure".into()),
            rebuild_only_spawn_ms: 0,
        };
        save_state(dir.path(), &state).unwrap();
        let outcome = maybe_spawn_with_policy(
            dir.path(),
            &dir.path().join("agent_search.db"),
            "source-scan-overdue",
            false,
            Some(now - 2000),
            AutoRefreshPolicy {
                enabled: true,
                cooldown: Duration::from_secs(86_400),
            },
        );
        assert!(matches!(
            outcome,
            AutoRefreshOutcome::BackedOff {
                consecutive_failures: 2,
                ..
            }
        ));
        assert_eq!(load_state(dir.path()).unwrap(), state);
        assert!(!log_path(dir.path()).exists());
    }

    #[test]
    fn cooldown_handles_clock_rollback_and_extreme_intervals_without_overflow() {
        let state = AutoRefreshState {
            last_spawn_ms: 1,
            ..AutoRefreshState::default()
        };
        let cooldown = Duration::from_secs(300);
        assert_eq!(cooldown_remaining(Some(&state), cooldown, 0), Some(301));
        assert_eq!(
            cooldown_remaining(Some(&state), Duration::from_secs(u64::MAX), i64::MIN),
            Some(u64::MAX)
        );
        assert_eq!(
            cooldown_remaining(Some(&state), Duration::ZERO, i64::MIN),
            None
        );
        assert_eq!(cooldown_remaining(Some(&state), cooldown, i64::MAX), None);
    }

    #[test]
    fn guard_busy_when_another_spawner_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(guard_path(data_dir))
            .unwrap();
        holder.lock_exclusive().unwrap();
        let outcome = maybe_spawn_with_policy(
            data_dir,
            &data_dir.join("agent_search.db"),
            "test",
            false,
            None,
            AutoRefreshPolicy {
                enabled: true,
                ..AutoRefreshPolicy::default()
            },
        );
        assert_eq!(outcome, AutoRefreshOutcome::GuardBusy);
        let _ = FileExt::unlock(&holder);
    }

    #[test]
    fn state_round_trips_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let state = AutoRefreshState {
            last_spawn_ms: 123,
            last_pid: 7,
            last_reason: "index-stale".into(),
            ..AutoRefreshState::default()
        };
        save_state(dir.path(), &state).unwrap();
        let loaded = load_state(dir.path()).unwrap();
        assert_eq!(loaded.last_spawn_ms, 123);
        assert_eq!(loaded.last_pid, 7);
        assert_eq!(loaded.last_reason, "index-stale");
        assert!(!state_path(dir.path()).with_extension("json.tmp").exists());
    }
}
