//! Setup wizard for configuring remote sources.
//!
//! This module provides an interactive wizard that orchestrates the complete
//! remote sources setup workflow:
//!
//! 1. Discovery - Find SSH hosts from ~/.ssh/config
//! 2. Probing - Check host connectivity and cass status
//! 3. Selection - Interactive host selection UI
//! 4. Installation - Install cass on remotes that need it
//! 5. Indexing - Run cass index on remotes
//! 6. Configuration - Generate sources.toml entries
//! 7. Sync - Initial sync of session data
//!
//! The wizard supports resume capability via state persistence, allowing
//! interrupted setups to continue where they left off.
//! Automatic fleets larger than 64 hosts require confirmation before any SSH
//! probe, including during dry-run or unfinished resume. Unattended callers
//! must provide a reviewed --hosts list instead; discovery is never truncated.
//! Dry-run may discover and probe hosts, but never writes or clears the setup
//! checkpoint. A preview must not replace an interrupted real setup's progress.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};

use super::config::discover_fleet_hosts;
use super::config::{SourceConfigGenerator, SourcesConfig};
use super::index::{IndexProgress, RemoteIndexer};
use super::install::{InstallProgress, RemoteInstaller};
use super::interactive::{confirm_action, run_host_selection};
use super::probe::{CassStatus, HostProbeResult, deduplicate_probe_results, probe_hosts_parallel};

/// Options for the setup wizard.
#[derive(Debug, Clone)]
pub struct SetupOptions {
    /// Preview what would happen without making changes.
    pub dry_run: bool,
    /// Skip interactive prompts (use defaults). Large automatic fleets require
    /// an explicit hosts list rather than assuming consent to probe them all.
    pub non_interactive: bool,
    /// Specific hosts to configure (skips discovery/selection).
    /// After completed probing, resume only accepts the saved discovery or
    /// selection set; a different host list requires a new setup.
    pub hosts: Option<Vec<String>>,
    /// Include online peers from local Tailscale status during discovery.
    pub tailscale: bool,
    /// Skip cass installation on remotes.
    pub skip_install: bool,
    /// Skip indexing on remotes.
    pub skip_index: bool,
    /// Skip syncing after setup.
    pub skip_sync: bool,
    /// SSH connection timeout in seconds.
    pub timeout: u64,
    /// Continue from previous interrupted setup.
    pub resume: bool,
    /// Show detailed progress output.
    pub verbose: bool,
    /// Output as JSON.
    pub json: bool,
}

impl SetupOptions {
    // Keep preview state in memory, including on early exits. Restoring the
    // old file afterward would still expose simulated progress to other runs
    // and could overwrite a concurrent real setup's checkpoint.
    fn save_checkpoint(&self, state: &SetupState) -> Result<(), SetupError> {
        if !self.dry_run {
            state.save()?;
        }
        Ok(())
    }

    fn clear_checkpoint(&self) -> Result<(), SetupError> {
        if !self.dry_run {
            SetupState::clear()?;
        }
        Ok(())
    }

    fn validate_resume_hosts(&self, state: &SetupState) -> Result<(), SetupError> {
        if !self.resume || !state.probing_complete {
            return Ok(());
        }
        let Some(hosts) = &self.hosts else {
            return Ok(());
        };

        // Completed phases are resumed from saved probes/selection, not from
        // this invocation's discovery arguments. Never silently ignore a new
        // host list and install/index on the previous list instead. Preserve
        // the original plan rather than discarding completed per-host work.
        // Exact SSH tokens matter: do not collapse usernames or alias spelling
        // using source-name normalization. Order and repetition do not matter.
        let requested: HashSet<&str> = hosts.iter().map(String::as_str).collect();
        let matches = |saved: &[String]| {
            requested == saved.iter().map(String::as_str).collect::<HashSet<_>>()
        };
        // Repeating the original discovery list is also valid after selection
        // or physical-machine deduplication narrowed the saved target set.
        if matches(&state.discovered_host_names)
            || (state.selection_complete && matches(&state.selected_host_names))
        {
            return Ok(());
        }

        Err(SetupError::Config(super::config::ConfigError::Validation(
            "Cannot change --hosts after setup probing has completed. \
             Resume without --hosts to continue the saved plan, or start a new \
             setup without --resume to use a different host list. \
             No remote operations were started; the checkpoint is unchanged."
                .into(),
        )))
    }
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            non_interactive: false,
            hosts: None,
            tailscale: false,
            skip_install: false,
            skip_index: false,
            skip_sync: false,
            timeout: 10,
            resume: false,
            verbose: false,
            json: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedHostNameConflict {
    kept_host_name: String,
    skipped_host_name: String,
    kept_source_name: String,
}

fn dedupe_selected_hosts_by_generated_name(
    selected_hosts: Vec<&HostProbeResult>,
) -> (Vec<&HostProbeResult>, Vec<SelectedHostNameConflict>) {
    let mut selected = Vec::new();
    let mut conflicts = Vec::new();
    let mut seen_name_keys: HashMap<String, (String, String)> = HashMap::new();

    for host in selected_hosts {
        let generated_name = super::config::normalize_generated_remote_source_name(&host.host_name);
        let generated_name_key = super::config::source_name_key(&generated_name);
        if let Some((kept_host_name, kept_source_name)) = seen_name_keys.get(&generated_name_key) {
            conflicts.push(SelectedHostNameConflict {
                kept_host_name: kept_host_name.clone(),
                skipped_host_name: host.host_name.clone(),
                kept_source_name: kept_source_name.clone(),
            });
            continue;
        }

        seen_name_keys.insert(generated_name_key, (host.host_name.clone(), generated_name));
        selected.push(host);
    }

    (selected, conflicts)
}

fn setup_should_index_host(
    host: &HostProbeResult,
    completed_installs: &HashSet<&str>,
    planned_installs: &HashSet<&str>,
) -> bool {
    if matches!(
        host.cass_status,
        CassStatus::Indexed { session_count, .. } if session_count > 0
    ) {
        return false;
    }

    let host_name = host.host_name.as_str();
    // Probe status is captured before installation. Same-run installs and
    // dry-run installation plans can make a NotFound probe indexable, but a
    // skip-install or failed-install NotFound host must not be indexed.
    completed_installs.contains(host_name)
        || planned_installs.contains(host_name)
        || RemoteIndexer::needs_indexing(host)
}

/// How an unfinished setup obtained its candidate hosts.
///
/// Automatic discovery must be refreshed before probing; only an explicit
/// user-supplied host list can be replayed without provider metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupDiscoveryMode {
    /// Discover aliases from the current SSH configuration only.
    Ssh,
    /// Discover SSH aliases and eligible peers from current Tailscale status.
    Tailscale,
    /// Use the explicit host list supplied with --hosts.
    Explicit,
}

/// Persistent state for resumable setup.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SetupState {
    /// Whether discovery phase is complete.
    pub discovery_complete: bool,
    /// Number of discovered hosts.
    pub discovered_hosts: usize,
    /// Names of discovered hosts.
    pub discovered_host_names: Vec<String>,
    /// Discovery provenance. Older state files omit this and must not have
    /// their unverified candidate addresses replayed into automatic probes.
    #[serde(default)]
    pub discovery_mode: Option<SetupDiscoveryMode>,
    /// Whether probing phase is complete.
    pub probing_complete: bool,
    /// Probe results for each host.
    #[serde(default)]
    pub probed_hosts: Vec<HostProbeResult>,
    /// Whether selection phase is complete.
    pub selection_complete: bool,
    /// Names of selected hosts.
    pub selected_host_names: Vec<String>,
    /// Whether installation phase is complete.
    pub installation_complete: bool,
    /// Hosts where installation completed.
    pub completed_installs: Vec<String>,
    /// Whether indexing phase is complete.
    pub indexing_complete: bool,
    /// Hosts where indexing completed.
    pub completed_indexes: Vec<String>,
    /// Whether configuration phase is complete.
    pub configuration_complete: bool,
    /// Whether sync phase is complete.
    pub sync_complete: bool,
    /// Current operation description (for display).
    pub current_operation: Option<String>,
    /// When setup started (ISO 8601 timestamp).
    pub started_at: Option<String>,
}

impl SetupState {
    /// Get the state file path.
    fn path() -> PathBuf {
        dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("cass")
            .join("setup_state.json")
    }

    /// Load state from disk if it exists.
    pub fn load() -> Result<Option<Self>, SetupError> {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let state = serde_json::from_str(&content).map_err(SetupError::Json)?;
                Ok(Some(state))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SetupError::Io(e)),
        }
    }

    /// Save state to disk.
    pub fn save(&self) -> Result<(), SetupError> {
        let path = Self::path();
        self.save_to_path(&path)
    }

    fn save_to_path(&self, path: &Path) -> Result<(), SetupError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(SetupError::Io)?;
        }
        let content = serde_json::to_vec_pretty(self).map_err(SetupError::Json)?;
        let temp_path = write_setup_state_temp_file(path, &content).map_err(SetupError::Io)?;
        replace_setup_state_from_temp(&temp_path, path).map_err(SetupError::Io)?;
        Ok(())
    }

    /// Clear state from disk.
    pub fn clear() -> Result<(), SetupError> {
        let path = Self::path();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SetupError::Io(e)),
        }
    }

    /// Check if there's any progress to resume.
    pub fn has_progress(&self) -> bool {
        self.discovery_complete
            || self.probing_complete
            || self.selection_complete
            || self.installation_complete
            || self.indexing_complete
            || self.configuration_complete
    }
}

fn write_setup_state_temp_file(path: &Path, contents: &[u8]) -> Result<PathBuf, std::io::Error> {
    for _ in 0..100 {
        let temp_path = unique_setup_state_temp_path(path)?;
        match write_setup_state_temp_file_at(&temp_path, contents) {
            Ok(()) => return Ok(temp_path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "failed to allocate unique setup state temp path for {}",
            path.display()
        ),
    ))
}

fn write_setup_state_temp_file_at(path: &Path, contents: &[u8]) -> Result<(), std::io::Error> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

fn unique_setup_state_temp_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = setup_state_temp_path_nonce()?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("setup_state.json");

    Ok(path.with_file_name(format!(".{file_name}.tmp.{timestamp}.{nonce:016x}")))
}

fn setup_state_temp_path_nonce() -> Result<u64, std::io::Error> {
    let rng = ring::rand::SystemRandom::new();
    let mut bytes = [0u8; 8];
    ring::rand::SecureRandom::fill(&rng, &mut bytes)
        .map_err(|_| std::io::Error::other("secure random generation failed"))?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(not(windows))]
fn replace_setup_state_from_temp(
    temp_path: &Path,
    final_path: &Path,
) -> Result<(), std::io::Error> {
    std::fs::rename(temp_path, final_path)?;
    sync_setup_state_parent_directory(final_path)
}

#[cfg(windows)]
fn replace_setup_state_from_temp(
    temp_path: &Path,
    final_path: &Path,
) -> Result<(), std::io::Error> {
    match std::fs::rename(temp_path, final_path) {
        Ok(()) => sync_setup_state_parent_directory(final_path),
        Err(first_err)
            if setup_state_path_entry_exists(final_path)
                && matches!(
                    first_err.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) =>
        {
            let backup_path = unique_setup_state_replace_backup_path(final_path)?;
            std::fs::rename(final_path, &backup_path).map_err(|backup_err| {
                std::io::Error::other(format!(
                    "failed preparing backup {} before replacing {}: first error: {}; backup error: {}",
                    backup_path.display(),
                    final_path.display(),
                    first_err,
                    backup_err
                ))
            })?;
            match std::fs::rename(temp_path, final_path) {
                Ok(()) => sync_setup_state_parent_directory(final_path),
                Err(second_err) => {
                    let restore_result = std::fs::rename(&backup_path, final_path);
                    match restore_result {
                        Ok(()) => {
                            sync_setup_state_parent_directory(final_path).map_err(|sync_err| {
                                std::io::Error::other(format!(
                                    "failed replacing {} with {}: first error: {}; second error: {}; restored original file but failed syncing parent directory: {}",
                                    final_path.display(),
                                    temp_path.display(),
                                    first_err,
                                    second_err,
                                    sync_err
                                ))
                            })?;
                            Err(std::io::Error::new(
                                second_err.kind(),
                                format!(
                                    "failed replacing {} with {}: first error: {}; second error: {}; restored original file",
                                    final_path.display(),
                                    temp_path.display(),
                                    first_err,
                                    second_err
                                ),
                            ))
                        }
                        Err(restore_err) => Err(std::io::Error::other(format!(
                            "failed replacing {} with {}: first error: {}; second error: {}; restore error: {}; temp file retained at {}",
                            final_path.display(),
                            temp_path.display(),
                            first_err,
                            second_err,
                            restore_err,
                            temp_path.display()
                        ))),
                    }
                }
            }
        }
        Err(rename_err) => Err(rename_err),
    }
}

#[cfg(any(windows, test))]
fn setup_state_path_entry_exists(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

#[cfg(windows)]
fn unique_setup_state_replace_backup_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = setup_state_temp_path_nonce()?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("setup_state.json");

    Ok(path.with_file_name(format!(".{file_name}.bak.{timestamp}.{nonce:016x}")))
}

#[cfg(not(windows))]
fn sync_setup_state_parent_directory(path: &Path) -> Result<(), std::io::Error> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(windows)]
fn sync_setup_state_parent_directory(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

/// Errors that can occur during setup.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// IO error.
    #[error("IO error: {0}")]
    Io(std::io::Error),
    /// JSON serialization error.
    #[error("JSON error: {0}")]
    Json(serde_json::Error),
    /// Configuration error.
    #[error("Config error: {0}")]
    Config(super::config::ConfigError),
    /// Installation error.
    #[error("Install error: {0}")]
    Install(super::install::InstallError),
    /// Index error.
    #[error("Index error: {0}")]
    Index(super::index::IndexError),
    /// Interactive UI error.
    #[error("Interactive error: {0}")]
    Interactive(super::interactive::InteractiveError),
    /// User cancelled.
    #[error("Setup cancelled by user")]
    Cancelled,
    /// No hosts found.
    #[error("No SSH hosts found or selected")]
    NoHosts,
    /// Setup interrupted.
    #[error("Setup interrupted")]
    Interrupted,
}

/// Result of the setup wizard.
#[derive(Debug)]
pub struct SetupResult {
    /// Number of sources added.
    pub sources_added: usize,
    /// Number of hosts where cass was installed.
    pub hosts_installed: usize,
    /// Number of hosts that were indexed.
    pub hosts_indexed: usize,
    /// Total sessions now searchable.
    pub total_sessions: u64,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// The final sync is owed: setup configured or installed remotes and
    /// neither `--skip-sync` nor `--dry-run` was given. The CLI runs
    /// `cass sources sync` right after setup and only then records the sync
    /// as complete; setup itself never claims a sync it did not run
    /// (reality check 2026-09-01, WS-G.1).
    pub sync_pending: bool,
}

/// Print a phase header.
fn print_phase_header(phase: &str) {
    println!();
    println!(
        "{}",
        format!("┌─ {} ", phase).bold().on_bright_black().white()
    );
}

/// Print phase completion.
fn print_phase_done(message: &str) {
    println!("│ {} {}", "✓".green(), message);
    println!("└{}", "─".repeat(70).dimmed());
}

// A consent threshold, not a discovery limit. Never truncate a valid fleet.
const AUTOMATIC_PROBE_CONFIRMATION_THRESHOLD: usize = 64;

fn confirm_automatic_probe_fleet(
    opts: &SetupOptions,
    mode: SetupDiscoveryMode,
    host_count: usize,
) -> Result<(), SetupError> {
    use std::io::IsTerminal as _;

    if mode == SetupDiscoveryMode::Explicit || host_count <= AUTOMATIC_PROBE_CONFIRMATION_THRESHOLD
    {
        return Ok(());
    }

    let discovery_flag = if mode == SetupDiscoveryMode::Tailscale {
        " --tailscale"
    } else {
        ""
    };
    let review_command = format!("cass sources discover{discovery_flag} --json");
    if opts.non_interactive
        || opts.json
        || !std::io::stdin().is_terminal()
        || !std::io::stderr().is_terminal()
    {
        // An unattended automatic selection does not authorize an unexpected
        // bulk probe. Use the existing setup configuration-validation path.
        return Err(SetupError::Config(super::config::ConfigError::Validation(
            format!(
                "Automatic discovery found {host_count} hosts, above the \
                 {AUTOMATIC_PROBE_CONFIRMATION_THRESHOLD}-host confirmation threshold. \
                 Review '{review_command}' and rerun setup interactively, or supply \
                 a reviewed --hosts list. No SSH probes were started."
            ),
        )));
    }

    eprintln!(
        "Automatic discovery found {host_count} SSH hosts. \
         To review them without probing, run '{review_command}'."
    );
    let approved = confirm_action(
        &format!(
            "Start SSH probes to all {host_count} automatically discovered hosts \
             (also during --dry-run)?"
        ),
        false,
    )
    .map_err(SetupError::Interactive)?;
    if approved {
        Ok(())
    } else {
        Err(SetupError::Cancelled)
    }
}

/// Run the setup wizard.
pub fn run_setup(opts: &SetupOptions) -> Result<SetupResult, SetupError> {
    // A configuration load failure is not an empty installation. Refuse before
    // discovery, remote work or checkpoint mutation, including on --resume.
    // Reload again at selection and merge so later errors are not swallowed.
    SourcesConfig::load().map_err(SetupError::Config)?;

    // Set up interruption flag (Ctrl+C handled at CLI level)
    let interrupted = Arc::new(AtomicBool::new(false));

    // Load or create state
    let mut state = if opts.resume {
        SetupState::load()?.unwrap_or_default()
    } else {
        SetupState::default()
    };
    opts.validate_resume_hosts(&state)?;

    if state.started_at.is_none() {
        state.started_at = Some(Utc::now().to_rfc3339());
    }

    // Check for interruption helper
    let check_interrupted = || {
        if interrupted.load(Ordering::SeqCst) {
            Err(SetupError::Interrupted)
        } else {
            Ok(())
        }
    };

    // Print header
    if !opts.json {
        println!();
        println!(
            "{}",
            "╭─────────────────────────────────────────────────────────────────────────────╮"
                .bright_blue()
        );
        println!(
            "{}",
            "│  cass sources setup                                                         │"
                .bright_blue()
        );
        println!(
            "{}",
            "╰─────────────────────────────────────────────────────────────────────────────╯"
                .bright_blue()
        );

        if opts.dry_run {
            println!();
            println!("{}", "  [DRY RUN - no changes will be made]".yellow());
        }

        if opts.resume && state.has_progress() {
            println!();
            println!("{}", "  Resuming from previous session...".cyan());
        }
    }

    // =========================================================================
    // Phase 1: Discovery
    // =========================================================================
    // GH505: --resume must not replay automatic candidates just because the
    // user omitted --tailscale this time. Remember the provider choice, not
    // the eligibility of its old addresses. Current explicit hosts take
    // precedence while probing is unfinished; completed phases stay intact.
    let discovery_mode = if opts.hosts.is_some() {
        SetupDiscoveryMode::Explicit
    } else if opts.tailscale {
        SetupDiscoveryMode::Tailscale
    } else {
        state.discovery_mode.unwrap_or(SetupDiscoveryMode::Ssh)
    };
    let discovered_hosts = if !state.discovery_complete
        || (!state.probing_complete
            && (discovery_mode != SetupDiscoveryMode::Explicit || opts.hosts.is_some()))
    {
        check_interrupted()?;

        if !opts.json {
            print_phase_header("Phase 1: Discovery");
        }

        let hosts = if let Some(ref specific_hosts) = opts.hosts {
            // User specified specific hosts
            specific_hosts
                .iter()
                .map(|h| super::config::DiscoveredHost {
                    name: h.clone(),
                    hostname: None,
                    user: None,
                    port: None,
                    identity_file: None,
                })
                .collect()
        } else {
            if state.discovery_complete && state.discovery_mode.is_none() && !opts.tailscale {
                // Legacy state cannot distinguish automatic peers from an
                // explicit host list. Do not guess or enable a new provider.
                eprintln!(
                    "Saved setup discovery has no provider metadata; rediscovering SSH aliases. \
                     Repeat --tailscale or --hosts to include other intended hosts."
                );
            }
            let (hosts, warning) =
                discover_fleet_hosts(discovery_mode == SetupDiscoveryMode::Tailscale);
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            hosts
        };

        state.discovered_hosts = hosts.len();
        state.discovered_host_names = hosts.iter().map(|h| h.name.clone()).collect();
        state.discovery_complete = true;
        state.discovery_mode = Some(discovery_mode);
        opts.save_checkpoint(&state)?;

        if !opts.json {
            if opts.hosts.is_some() {
                print_phase_done(&format!("Using {} specified host(s)", hosts.len()));
            } else {
                print_phase_done(&format!(
                    "Found {} SSH hosts from enabled discovery providers",
                    hosts.len()
                ));
            }
        }

        hosts
    } else {
        // Only explicit candidates or already-completed probing may use
        // saved names. Automatic unfinished discovery always refreshes above.
        state
            .discovered_host_names
            .iter()
            .map(|name| super::config::DiscoveredHost {
                name: name.clone(),
                hostname: None,
                user: None,
                port: None,
                identity_file: None,
            })
            .collect()
    };

    if discovered_hosts.is_empty() {
        if !opts.json {
            println!();
            println!(
                "{}",
                "  No SSH hosts found. Add hosts to ~/.ssh/config or use --hosts.".yellow()
            );
        }
        opts.clear_checkpoint()?;
        return Err(SetupError::NoHosts);
    }

    // =========================================================================
    // Phase 2: Probing
    // =========================================================================
    let probed_hosts = if !state.probing_complete {
        check_interrupted()?;
        // Count the current filtered candidates, not raw provider inventory or
        // a cached count. Real runs save discovery but leave probing incomplete
        // on refusal; previews never replace a real checkpoint with this plan.
        confirm_automatic_probe_fleet(opts, discovery_mode, discovered_hosts.len())?;

        if !opts.json {
            print_phase_header("Phase 2: Probing hosts");
        }

        let progress = if !opts.json {
            let pb = ProgressBar::new(discovered_hosts.len() as u64);
            pb.set_style(
                ProgressStyle::default_bar()
                    .template("│ {bar:50.cyan/blue} {pos}/{len} {msg}")
                    .expect("valid progress bar template")
                    .progress_chars("██░"),
            );
            Some(pb)
        } else {
            None
        };

        let progress_clone = progress.clone();
        let results = probe_hosts_parallel(
            &discovered_hosts,
            opts.timeout,
            move |completed, total, name| {
                if let Some(ref pb) = progress_clone {
                    pb.set_position(completed as u64);
                    pb.set_message(format!("{}/{} - {}", completed, total, name));
                }
            },
        );

        if let Some(pb) = &progress {
            pb.finish_and_clear();
        }

        // Deduplicate hosts that resolve to the same machine (multiple SSH aliases)
        let (results, merged_aliases) = deduplicate_probe_results(results);

        let reachable = results.iter().filter(|p| p.reachable).count();
        let with_cass = results
            .iter()
            .filter(|p| p.cass_status.is_installed())
            .count();

        state.probed_hosts = results.clone();
        state.probing_complete = true;
        opts.save_checkpoint(&state)?;

        if !opts.json {
            print_phase_done(&format!(
                "{} reachable, {} with cass installed",
                reachable, with_cass
            ));

            // Show merged aliases if any
            if !merged_aliases.is_empty() {
                let total_merged: usize = merged_aliases.values().map(|v| v.len()).sum();
                println!(
                    "│ {} {} duplicate alias(es) merged (same machine):",
                    "ℹ".blue(),
                    total_merged
                );
                // Sort for deterministic output
                let mut sorted_merges: Vec<_> = merged_aliases.iter().collect();
                sorted_merges.sort_by_key(|(k, _)| *k);
                for (kept, aliases) in sorted_merges {
                    let mut sorted_aliases = aliases.clone();
                    sorted_aliases.sort();
                    println!(
                        "│   {} ← {}",
                        kept.bold(),
                        sorted_aliases.join(", ").dimmed()
                    );
                }
            }
        }

        results
    } else {
        state.probed_hosts.clone()
    };

    let reachable_hosts: Vec<_> = probed_hosts.iter().filter(|p| p.reachable).collect();

    if reachable_hosts.is_empty() {
        if !opts.json {
            println!();
            println!(
                "{}",
                "  No reachable hosts found. Check SSH connectivity.".yellow()
            );
        }
        opts.clear_checkpoint()?;
        return Err(SetupError::NoHosts);
    }

    // =========================================================================
    // Phase 3: Selection
    // =========================================================================
    let selection_performed = !state.selection_complete;
    let mut selected_hosts: Vec<&HostProbeResult> = if !state.selection_complete {
        check_interrupted()?;

        if !opts.json {
            print_phase_header("Phase 3: Host Selection");
        }

        let existing_config = SourcesConfig::load().map_err(SetupError::Config)?;
        let existing_name_keys: HashSet<_> = existing_config.configured_name_keys();

        if opts.non_interactive {
            // Auto-select all reachable hosts not already configured
            let mut selected_name_keys = existing_name_keys.clone();
            let auto_selected: Vec<_> = reachable_hosts
                .iter()
                .filter(|h| {
                    let generated_name =
                        super::config::normalize_generated_remote_source_name(&h.host_name);
                    selected_name_keys.insert(super::config::source_name_key(&generated_name))
                })
                .copied()
                .collect();

            auto_selected
        } else {
            // Interactive selection
            // Convert Vec<&HostProbeResult> to Vec<HostProbeResult> for the API
            let probes_for_selection: Vec<HostProbeResult> =
                reachable_hosts.iter().map(|p| (*p).clone()).collect();

            match run_host_selection(&probes_for_selection, &existing_name_keys) {
                Ok((result, display_infos)) => {
                    // Convert selected indices to host names
                    let selected: Vec<_> = result
                        .selected_indices
                        .iter()
                        .filter_map(|&idx| {
                            display_infos.get(idx).and_then(|info| {
                                reachable_hosts
                                    .iter()
                                    .find(|h| h.host_name == info.hostname)
                                    .copied()
                            })
                        })
                        .collect();
                    selected
                }
                Err(e) => {
                    opts.save_checkpoint(&state)?;
                    return Err(SetupError::Interactive(e));
                }
            }
        }
    } else {
        // Reconstruct from saved state
        state
            .selected_host_names
            .iter()
            .filter_map(|name| probed_hosts.iter().find(|h| h.host_name == *name))
            .collect()
    };

    let (deduped_selected_hosts, selection_conflicts) =
        dedupe_selected_hosts_by_generated_name(selected_hosts);
    selected_hosts = deduped_selected_hosts;

    if selection_performed && !opts.json {
        let selection_message = if opts.non_interactive {
            format!(
                "Auto-selected {} hosts (non-interactive)",
                selected_hosts.len()
            )
        } else {
            format!("Selected {} hosts", selected_hosts.len())
        };
        print_phase_done(&selection_message);
    }

    if !selection_conflicts.is_empty() && !opts.json {
        println!(
            "│ {} skipped {} host(s) because their generated source names conflict:",
            "Warning:".yellow().bold(),
            selection_conflicts.len()
        );
        for conflict in &selection_conflicts {
            println!(
                "│   - {} skipped; conflicts with {} as source '{}'",
                conflict.skipped_host_name, conflict.kept_host_name, conflict.kept_source_name
            );
        }
        println!(
            "│   Edit host aliases or use 'cass sources add --name ...' later if you need distinct source IDs."
        );
    }

    let selected_host_names: Vec<String> =
        selected_hosts.iter().map(|h| h.host_name.clone()).collect();
    if !state.selection_complete || state.selected_host_names != selected_host_names {
        state.selected_host_names = selected_host_names;
        state.selection_complete = true;
        opts.save_checkpoint(&state)?;
    }

    if selected_hosts.is_empty() {
        if !opts.json {
            println!();
            println!("{}", "  No hosts selected. Setup cancelled.".yellow());
        }
        opts.clear_checkpoint()?;
        return Ok(SetupResult {
            sources_added: 0,
            hosts_installed: 0,
            hosts_indexed: 0,
            total_sessions: 0,
            dry_run: opts.dry_run,
            sync_pending: false,
        });
    }

    // =========================================================================
    // Phase 4: Installation
    // =========================================================================
    let mut hosts_installed = 0;
    let mut dry_run_planned_install_host_names: HashSet<String> = HashSet::new();

    if !opts.skip_install && !state.installation_complete {
        check_interrupted()?;

        let needs_install: Vec<_> = selected_hosts
            .iter()
            .filter(|h| !h.cass_status.is_installed())
            .filter(|h| !state.completed_installs.contains(&h.host_name))
            .collect();

        if !needs_install.is_empty() {
            if !opts.json {
                print_phase_header("Phase 4: Installing cass");
            }

            if opts.dry_run {
                if !opts.json {
                    println!("│ Would install cass on {} hosts:", needs_install.len());
                    for host in &needs_install {
                        println!("│   - {}", host.host_name);
                    }
                    println!("└{}", "─".repeat(70).dimmed());
                }
                dry_run_planned_install_host_names
                    .extend(needs_install.iter().map(|host| host.host_name.clone()));
                hosts_installed = needs_install.len();
            } else {
                // Confirm installation
                let proceed = if opts.non_interactive {
                    true
                } else {
                    confirm_action(
                        &format!("Install cass on {} hosts?", needs_install.len()),
                        true,
                    )
                    .unwrap_or(false)
                };

                if proceed {
                    for host in needs_install {
                        check_interrupted()?;

                        state.current_operation = Some(format!("Installing on {}", host.host_name));
                        opts.save_checkpoint(&state)?;

                        // Incomplete probe metadata cannot satisfy a requested
                        // installation. Keep the checkpoint instead of silently
                        // skipping this host and reporting setup complete.
                        let Some(system_info) = host.system_info.clone() else {
                            return Err(SetupError::Install(
                                super::install::InstallError::VerificationFailed(format!(
                                    "Saved probe for {} has no system information; \
                                     rerun setup without --resume to refresh probing, \
                                     or resume with --skip-install.",
                                    host.host_name
                                )),
                            ));
                        };
                        let Some(resources) = host.resources.clone() else {
                            return Err(SetupError::Install(
                                super::install::InstallError::VerificationFailed(format!(
                                    "Saved probe for {} has no resource information; \
                                     rerun setup without --resume to refresh probing, \
                                     or resume with --skip-install.",
                                    host.host_name
                                )),
                            ));
                        };
                        let installer =
                            RemoteInstaller::new(host.host_name.clone(), system_info, resources);

                        if !opts.json {
                            println!("│ Installing on {}...", host.host_name);
                        }

                        let host_name_for_progress = host.host_name.clone();
                        let verbose = opts.verbose;
                        let json = opts.json;
                        let progress_callback = move |progress: InstallProgress| {
                            if verbose && !json {
                                println!(
                                    "│   {}: {} ({}%)",
                                    host_name_for_progress,
                                    progress.stage, // Uses Display impl
                                    progress.percent.unwrap_or(0)
                                );
                            }
                        };

                        match installer.install(progress_callback) {
                            Ok(_) => {
                                if !opts.json {
                                    println!("│ {} {} installed", "✓".green(), host.host_name);
                                }
                                state.completed_installs.push(host.host_name.clone());
                                opts.save_checkpoint(&state)?;
                                hosts_installed += 1;
                            }
                            Err(e) => {
                                if !opts.json {
                                    println!("│ {} {} failed: {}", "✗".red(), host.host_name, e);
                                }
                                // The installer already exhausted its fallback
                                // chain. Do not configure/sync or clear the
                                // successful per-host checkpoints on failure.
                                eprintln!(
                                    "Setup paused while installing on {}. Progress is saved; \
                                     resolve the error before running 'cass sources setup --resume'.",
                                    host.host_name
                                );
                                return Err(SetupError::Install(e));
                            }
                        }
                    }

                    if !opts.json {
                        print_phase_done(&format!("Installed cass on {} hosts", hosts_installed));
                    }
                } else if !opts.json {
                    println!("│ Skipping installation.");
                    println!("└{}", "─".repeat(70).dimmed());
                }
            }
        }

        if !opts.dry_run {
            let completed: HashSet<&str> = state
                .completed_installs
                .iter()
                .map(std::string::String::as_str)
                .collect();
            let remaining_installs = selected_hosts
                .iter()
                .filter(|h| !h.cass_status.is_installed())
                .filter(|h| !completed.contains(h.host_name.as_str()))
                .count();
            state.installation_complete = remaining_installs == 0;
            opts.save_checkpoint(&state)?;
        }
    }

    // =========================================================================
    // Phase 5: Indexing
    // =========================================================================
    let mut hosts_indexed = 0;

    if !opts.skip_index && !state.indexing_complete {
        check_interrupted()?;

        let completed_install_host_names: HashSet<&str> = state
            .completed_installs
            .iter()
            .map(std::string::String::as_str)
            .collect();
        let dry_run_planned_install_host_names: HashSet<&str> = dry_run_planned_install_host_names
            .iter()
            .map(std::string::String::as_str)
            .collect();
        let needs_index: Vec<_> = selected_hosts
            .iter()
            .filter(|h| {
                setup_should_index_host(
                    h,
                    &completed_install_host_names,
                    &dry_run_planned_install_host_names,
                )
            })
            .filter(|h| !state.completed_indexes.contains(&h.host_name))
            .collect();

        if !needs_index.is_empty() {
            if !opts.json {
                print_phase_header("Phase 5: Indexing sessions");
            }

            if opts.dry_run {
                if !opts.json {
                    println!("│ Would index sessions on {} hosts", needs_index.len());
                    println!("└{}", "─".repeat(70).dimmed());
                }
                hosts_indexed = needs_index.len();
            } else {
                for host in needs_index {
                    check_interrupted()?;

                    state.current_operation = Some(format!("Indexing on {}", host.host_name));
                    opts.save_checkpoint(&state)?;

                    if !opts.json {
                        println!("│ Indexing on {}...", host.host_name);
                    }

                    // Create indexer for this specific host
                    let indexer = RemoteIndexer::with_defaults(host.host_name.clone());

                    let host_name_for_progress = host.host_name.clone();
                    let verbose = opts.verbose;
                    let json = opts.json;
                    let progress_callback = move |progress: IndexProgress| {
                        if verbose && !json {
                            let pct = progress.percent.unwrap_or(0);
                            println!(
                                "│   {}: {} ({}%)",
                                host_name_for_progress,
                                progress.stage, // Uses Display impl
                                pct
                            );
                        }
                    };

                    match indexer.run_index(progress_callback) {
                        Ok(result) => {
                            if !opts.json {
                                println!("│ {} {} indexed", "✓".green(), host.host_name);
                                if opts.verbose
                                    && let Some(artifact) = &result.artifact_manifest
                                {
                                    if artifact.success {
                                        println!(
                                            "│   {} artifact proof {} ({} chunks)",
                                            "✓".green(),
                                            artifact
                                                .bundle_id
                                                .as_deref()
                                                .unwrap_or("bundle id unavailable"),
                                            artifact.chunk_count.unwrap_or(0)
                                        );
                                    } else {
                                        println!(
                                            "│   {} artifact proof unavailable: {}",
                                            "⚠".yellow(),
                                            artifact
                                                .error
                                                .as_deref()
                                                .unwrap_or("unknown artifact manifest error")
                                        );
                                    }
                                }
                            }
                            state.completed_indexes.push(host.host_name.clone());
                            opts.save_checkpoint(&state)?;
                            hosts_indexed += 1;
                        }
                        Err(e) => {
                            if !opts.json {
                                println!(
                                    "│ {} Index error on {}: {}",
                                    "✗".red(),
                                    host.host_name,
                                    e
                                );
                            }
                            // In particular, a timeout can leave a remote job
                            // running: retain the indexer's recovery advice and
                            // the checkpoint, not a false completion result.
                            eprintln!(
                                "Setup paused while indexing on {}. {} Progress is saved; \
                                 resolve the error before running 'cass sources setup --resume'.",
                                host.host_name,
                                e.help_message()
                            );
                            return Err(SetupError::Index(e));
                        }
                    }
                }

                if !opts.json {
                    print_phase_done(&format!("Indexed {} hosts", hosts_indexed));
                }
            }
        }

        if !opts.dry_run {
            let completed: HashSet<&str> = state
                .completed_indexes
                .iter()
                .map(std::string::String::as_str)
                .collect();
            let completed_install_host_names: HashSet<&str> = state
                .completed_installs
                .iter()
                .map(std::string::String::as_str)
                .collect();
            let pending_install_host_names: HashSet<&str> = if opts.skip_install {
                HashSet::new()
            } else {
                selected_hosts
                    .iter()
                    .filter(|h| !h.cass_status.is_installed())
                    .filter(|h| !completed_install_host_names.contains(h.host_name.as_str()))
                    .map(|h| h.host_name.as_str())
                    .collect()
            };
            let remaining_indexes = selected_hosts
                .iter()
                .filter(|h| {
                    setup_should_index_host(
                        h,
                        &completed_install_host_names,
                        &pending_install_host_names,
                    )
                })
                .filter(|h| !completed.contains(h.host_name.as_str()))
                .count();
            state.indexing_complete = remaining_indexes == 0;
            opts.save_checkpoint(&state)?;
        }
    }

    // =========================================================================
    // Phase 6: Configuration
    // =========================================================================
    let mut sources_added = 0;

    if !state.configuration_complete {
        check_interrupted()?;

        if !opts.json {
            print_phase_header("Phase 6: Configuring sources");
        }

        // Reload rather than merging over a snapshot captured before remote
        // work. A load error must never turn the existing config into defaults.
        let mut config = SourcesConfig::load().map_err(SetupError::Config)?;
        let generator = SourceConfigGenerator::new();

        // Generate preview
        let probes: Vec<(&str, &HostProbeResult)> = selected_hosts
            .iter()
            .map(|h| (h.host_name.as_str(), *h))
            .collect();

        let preview = generator.generate_preview(&probes, &config.configured_name_keys());

        if opts.dry_run {
            if !opts.json {
                preview.display();
                println!("└{}", "─".repeat(70).dimmed());
            }
            sources_added = preview.add_count();
        } else {
            // Merge and save
            let (added, _skipped) = config.merge_preview(&preview).map_err(SetupError::Config)?;
            sources_added = added;

            if added > 0 {
                config.write_with_backup().map_err(SetupError::Config)?;
            }

            if !opts.json {
                for (host, reason) in &preview.sources_skipped {
                    println!("│ {} Skipped {host}: {reason}", "!".yellow());
                }
                print_phase_done(&format!("Added {} sources to configuration", added));
            }
        }

        state.configuration_complete = true;
        opts.save_checkpoint(&state)?;
    }

    // =========================================================================
    // Phase 7: Sync
    // =========================================================================
    // The sync itself runs in the CLI right after this function returns
    // (`run_sources_setup` → `run_sources_sync`): the sync engine lives with
    // the `sources sync` command, and that step is what records
    // `sync_complete` in the saved state. Setup used to set the flag here
    // without syncing anything, which left `--resume` believing the final
    // sync had happened (reality check 2026-09-01, WS-G.1).
    let sync_pending = !opts.skip_sync && !opts.dry_run && !state.sync_complete;
    if sync_pending {
        check_interrupted()?;

        if !opts.json {
            print_phase_header("Phase 7: Syncing data");
            println!("│ Running 'cass sources sync' for the configured remotes next.");
            println!("│ (--skip-sync leaves this step for later.)");
            println!("└{}", "─".repeat(70).dimmed());
        }
    }

    // =========================================================================
    // Phase 8: Summary
    // =========================================================================
    if !opts.json {
        print_phase_header("Setup Complete");

        let total_sessions: u64 = selected_hosts
            .iter()
            .filter_map(|h| {
                if let CassStatus::Indexed { session_count, .. } = &h.cass_status {
                    Some(*session_count)
                } else {
                    None
                }
            })
            .sum();

        if opts.dry_run {
            println!("│");
            println!("│ {} Dry run complete. No changes were made.", "ℹ".blue());
            println!("│ Run without --dry-run to execute setup.");
        } else {
            println!("│");
            println!("│ {} {} sources configured", "✓".green(), sources_added);
            if hosts_installed > 0 {
                println!(
                    "│ {} cass installed on {} hosts",
                    "✓".green(),
                    hosts_installed
                );
            }
            if hosts_indexed > 0 {
                println!("│ {} {} hosts indexed", "✓".green(), hosts_indexed);
            }
            println!(
                "│ {} ~{} sessions now searchable",
                "✓".green(),
                total_sessions
            );
            println!("│");
            println!(
                "│ Run '{}' to search across all machines",
                "cass search <query>".cyan()
            );
        }

        println!("└{}", "─".repeat(70).dimmed());
    }

    // The CLI has not attempted the final sync yet (JSON mode defers it).
    // Keep the selected hosts and completed phases so a failed sync can resume.
    if !sync_pending {
        opts.clear_checkpoint()?;
    }

    let total_sessions: u64 = selected_hosts
        .iter()
        .filter_map(|h| {
            if let CassStatus::Indexed { session_count, .. } = &h.cass_status {
                Some(*session_count)
            } else {
                None
            }
        })
        .sum();

    Ok(SetupResult {
        sources_added,
        hosts_installed,
        hosts_indexed,
        total_sessions,
        dry_run: opts.dry_run,
        sync_pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type SetupTestResult = Result<(), Box<dyn std::error::Error>>;

    fn setup_test_error(message: impl Into<String>) -> Box<dyn std::error::Error> {
        std::io::Error::other(message.into()).into()
    }

    fn ensure_setup_test(condition: bool, message: impl Into<String>) -> SetupTestResult {
        if condition {
            Ok(())
        } else {
            Err(setup_test_error(message))
        }
    }

    #[test]
    fn test_setup_options_default() {
        let opts = SetupOptions::default();
        assert!(!opts.dry_run);
        assert!(!opts.non_interactive);
        assert!(opts.hosts.is_none());
        assert!(!opts.skip_install);
        assert!(!opts.skip_index);
        assert!(!opts.skip_sync);
        assert_eq!(opts.timeout, 10);
        assert!(!opts.resume);
        assert!(!opts.verbose);
        assert!(!opts.json);
    }

    #[test]
    fn test_setup_state_default() {
        let state = SetupState::default();
        assert!(!state.discovery_complete);
        assert_eq!(state.discovered_hosts, 0);
        assert!(state.discovered_host_names.is_empty());
        assert!(state.discovery_mode.is_none());
        assert!(!state.probing_complete);
        assert!(state.probed_hosts.is_empty());
        assert!(!state.selection_complete);
        assert!(state.selected_host_names.is_empty());
        assert!(!state.installation_complete);
        assert!(state.completed_installs.is_empty());
        assert!(!state.indexing_complete);
        assert!(state.completed_indexes.is_empty());
        assert!(!state.configuration_complete);
        assert!(!state.sync_complete);
        assert!(state.current_operation.is_none());
        assert!(state.started_at.is_none());
    }

    #[test]
    fn test_setup_state_has_progress_empty() {
        let state = SetupState::default();
        assert!(!state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_discovery() {
        let state = SetupState {
            discovery_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_probing() {
        let state = SetupState {
            probing_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_selection() {
        let state = SetupState {
            selection_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_installation() {
        let state = SetupState {
            installation_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_indexing() {
        let state = SetupState {
            indexing_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_has_progress_configuration() {
        let state = SetupState {
            configuration_complete: true,
            ..Default::default()
        };
        assert!(state.has_progress());
    }

    #[test]
    fn test_setup_state_serde_roundtrip() {
        let state = SetupState {
            discovery_complete: true,
            discovered_hosts: 5,
            discovered_host_names: vec!["host1".to_string(), "host2".to_string()],
            selected_host_names: vec!["host1".to_string()],
            started_at: Some("2025-01-01T00:00:00Z".to_string()),
            ..Default::default()
        };

        let json = serde_json::to_string(&state).unwrap();
        let deserialized: SetupState = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.discovery_complete, state.discovery_complete);
        assert_eq!(deserialized.discovered_hosts, state.discovered_hosts);
        assert_eq!(
            deserialized.discovered_host_names,
            state.discovered_host_names
        );
        assert_eq!(deserialized.selected_host_names, state.selected_host_names);
        assert_eq!(deserialized.started_at, state.started_at);
    }

    #[test]
    fn test_setup_tailscale_discovery_mode_serde_roundtrip() {
        for mode in [
            SetupDiscoveryMode::Ssh,
            SetupDiscoveryMode::Tailscale,
            SetupDiscoveryMode::Explicit,
        ] {
            let state = SetupState {
                discovery_complete: true,
                discovery_mode: Some(mode),
                ..Default::default()
            };
            let json = serde_json::to_vec(&state).unwrap();
            let loaded: SetupState = serde_json::from_slice(&json).unwrap();
            assert_eq!(loaded.discovery_mode, Some(mode));
        }
    }

    #[test]
    fn test_setup_tailscale_legacy_discovery_mode_is_unknown() {
        let mut json = serde_json::to_value(SetupState::default()).unwrap();
        json.as_object_mut().unwrap().remove("discovery_mode");
        let loaded: SetupState = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(loaded.discovery_mode, None);
        json["discovery_mode"] = serde_json::Value::Null;
        let loaded: SetupState = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(loaded.discovery_mode, None);
        // An unrecognized new mode must fail closed, never become Explicit.
        json["discovery_mode"] = serde_json::json!("unrecognized_provider");
        assert!(serde_json::from_value::<SetupState>(json).is_err());
    }

    #[test]
    fn test_setup_state_save_to_path_round_trips() -> SetupTestResult {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("setup_state.json");
        let state = SetupState {
            discovery_complete: true,
            discovered_hosts: 2,
            discovered_host_names: vec!["alpha".to_string(), "beta".to_string()],
            current_operation: Some("probing".to_string()),
            started_at: Some("2026-05-28T00:00:00Z".to_string()),
            ..Default::default()
        };

        state.save_to_path(&path)?;

        let loaded: SetupState = serde_json::from_slice(&std::fs::read(&path)?)?;
        ensure_setup_test(
            loaded.discovery_complete == state.discovery_complete,
            "discovery_complete should round-trip",
        )?;
        ensure_setup_test(
            loaded.discovered_hosts == state.discovered_hosts,
            "discovered_hosts should round-trip",
        )?;
        ensure_setup_test(
            loaded.discovered_host_names == state.discovered_host_names,
            "discovered_host_names should round-trip",
        )?;
        ensure_setup_test(
            loaded.current_operation == state.current_operation,
            "current_operation should round-trip",
        )?;
        ensure_setup_test(
            loaded.started_at == state.started_at,
            "started_at should round-trip",
        )?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_setup_state_save_replaces_symlink_without_following() -> SetupTestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("setup_state.json");
        let protected = temp.path().join("protected.json");
        let state = SetupState {
            probing_complete: true,
            selected_host_names: vec!["remote-box".to_string()],
            current_operation: Some("configuring".to_string()),
            ..Default::default()
        };

        std::fs::write(&protected, b"protected")?;
        symlink(&protected, &path)?;

        state.save_to_path(&path)?;

        ensure_setup_test(
            std::fs::read(&protected)? == b"protected",
            "protected target should not be overwritten",
        )?;
        ensure_setup_test(
            !std::fs::symlink_metadata(&path)?.file_type().is_symlink(),
            "setup state save should replace the symlink path itself",
        )?;
        let loaded: SetupState = serde_json::from_slice(&std::fs::read(&path)?)?;
        ensure_setup_test(
            loaded.probing_complete == state.probing_complete,
            "probing_complete should round-trip after symlink replacement",
        )?;
        ensure_setup_test(
            loaded.selected_host_names == state.selected_host_names,
            "selected_host_names should round-trip after symlink replacement",
        )?;
        ensure_setup_test(
            loaded.current_operation == state.current_operation,
            "current_operation should round-trip after symlink replacement",
        )?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_setup_state_path_entry_exists_detects_dangling_symlink() -> SetupTestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("setup_state.json");
        let missing_target = temp.path().join("missing.json");

        symlink(&missing_target, &path)?;

        ensure_setup_test(!path.exists(), "Path::exists follows the missing target")?;
        ensure_setup_test(
            setup_state_path_entry_exists(&path),
            "replacement fallback must detect the symlink path entry itself",
        )?;
        Ok(())
    }

    #[test]
    fn test_setup_error_display_cancelled() {
        let err = SetupError::Cancelled;
        assert_eq!(format!("{err}"), "Setup cancelled by user");
    }

    #[test]
    fn test_setup_error_display_no_hosts() {
        let err = SetupError::NoHosts;
        assert_eq!(format!("{err}"), "No SSH hosts found or selected");
    }

    #[test]
    fn test_setup_error_display_interrupted() {
        let err = SetupError::Interrupted;
        assert_eq!(format!("{err}"), "Setup interrupted");
    }

    #[test]
    fn test_setup_error_display_io() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let err = SetupError::Io(io_err);
        assert!(format!("{err}").contains("IO error"));
    }

    #[test]
    fn test_setup_error_source_is_preserved_as_none() {
        let errors = [
            SetupError::Cancelled,
            SetupError::NoHosts,
            SetupError::Interrupted,
            SetupError::Io(std::io::Error::other("io")),
            SetupError::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
        ];

        for err in errors {
            assert!(std::error::Error::source(&err).is_none(), "{err}");
        }
    }

    #[test]
    fn test_setup_result_structure() {
        let result = SetupResult {
            sources_added: 3,
            hosts_installed: 1,
            hosts_indexed: 2,
            total_sessions: 150,
            dry_run: false,
            sync_pending: false,
        };
        assert_eq!(result.sources_added, 3);
        assert_eq!(result.hosts_installed, 1);
        assert_eq!(result.hosts_indexed, 2);
        assert_eq!(result.total_sessions, 150);
        assert!(!result.dry_run);
    }

    #[test]
    fn test_setup_result_dry_run() {
        let result = SetupResult {
            sources_added: 5,
            hosts_installed: 0,
            hosts_indexed: 0,
            total_sessions: 0,
            dry_run: true,
            sync_pending: false,
        };
        assert!(result.dry_run);
        assert_eq!(result.sources_added, 5);
    }

    fn make_selected_probe(host_name: &str) -> HostProbeResult {
        HostProbeResult {
            host_name: host_name.to_string(),
            reachable: true,
            connection_time_ms: 0,
            cass_status: CassStatus::NotFound,
            detected_agents: Vec::new(),
            system_info: None,
            resources: None,
            error: None,
        }
    }

    fn make_selected_probe_with_status(
        host_name: &str,
        cass_status: CassStatus,
    ) -> HostProbeResult {
        HostProbeResult {
            host_name: host_name.to_string(),
            reachable: true,
            connection_time_ms: 0,
            cass_status,
            detected_agents: Vec::new(),
            system_info: None,
            resources: None,
            error: None,
        }
    }

    #[test]
    fn test_setup_indexing_eligibility_skips_missing_cass_without_install() {
        let host = make_selected_probe("fresh-host");
        let completed_installs = HashSet::new();
        let planned_installs = HashSet::new();

        assert!(!setup_should_index_host(
            &host,
            &completed_installs,
            &planned_installs
        ));
    }

    #[test]
    fn test_setup_indexing_eligibility_indexes_host_installed_this_run() {
        let host = make_selected_probe("fresh-host");
        let completed_installs = HashSet::from(["fresh-host"]);
        let planned_installs = HashSet::new();

        assert!(setup_should_index_host(
            &host,
            &completed_installs,
            &planned_installs
        ));
    }

    #[test]
    fn test_setup_indexing_eligibility_indexes_host_planned_for_dry_run_install() {
        let host = make_selected_probe("fresh-host");
        let completed_installs = HashSet::new();
        let planned_installs = HashSet::from(["fresh-host"]);

        assert!(setup_should_index_host(
            &host,
            &completed_installs,
            &planned_installs
        ));
    }

    #[test]
    fn test_setup_indexing_eligibility_keeps_pending_install_as_remaining_work() {
        let host = make_selected_probe("fresh-host");
        let completed_installs = HashSet::new();
        let pending_installs = HashSet::from(["fresh-host"]);

        assert!(setup_should_index_host(
            &host,
            &completed_installs,
            &pending_installs
        ));
    }

    #[test]
    fn test_setup_indexing_eligibility_uses_probe_status_for_existing_cass() {
        let host = make_selected_probe_with_status(
            "existing-host",
            CassStatus::InstalledNotIndexed {
                version: "0.1.0".to_string(),
            },
        );
        let completed_installs = HashSet::new();
        let planned_installs = HashSet::new();

        assert!(setup_should_index_host(
            &host,
            &completed_installs,
            &planned_installs
        ));
    }

    #[test]
    fn test_setup_indexing_eligibility_skips_indexed_sessions_even_if_install_recorded() {
        let host = make_selected_probe_with_status(
            "indexed-host",
            CassStatus::Indexed {
                version: "0.1.0".to_string(),
                session_count: 42,
                last_indexed: Some("2026-05-06T00:00:00Z".to_string()),
            },
        );
        let completed_installs = HashSet::from(["indexed-host"]);
        let planned_installs = HashSet::from(["indexed-host"]);

        assert!(!setup_should_index_host(
            &host,
            &completed_installs,
            &planned_installs
        ));
    }

    #[test]
    fn test_dedupe_selected_hosts_by_generated_name_case_insensitive() {
        let laptop_upper = make_selected_probe("Laptop");
        let laptop_lower = make_selected_probe("laptop");

        let (selected, conflicts) =
            dedupe_selected_hosts_by_generated_name(vec![&laptop_upper, &laptop_lower]);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].host_name, "Laptop");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kept_host_name, "Laptop");
        assert_eq!(conflicts[0].skipped_host_name, "laptop");
        assert_eq!(conflicts[0].kept_source_name, "Laptop");
    }

    #[test]
    fn test_dedupe_selected_hosts_by_generated_name_reserved_local_alias() {
        let local_lower = make_selected_probe("local");
        let local_upper = make_selected_probe("LOCAL");

        let (selected, conflicts) =
            dedupe_selected_hosts_by_generated_name(vec![&local_lower, &local_upper]);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].host_name, "local");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kept_host_name, "local");
        assert_eq!(conflicts[0].skipped_host_name, "LOCAL");
        assert_eq!(conflicts[0].kept_source_name, "local-ssh");
    }

    #[test]
    fn test_setup_state_path() {
        let path = SetupState::path();
        assert!(path.ends_with("setup_state.json"));
        assert!(path.to_string_lossy().contains("cass"));
    }

    #[test]
    fn test_setup_tailscale_probe_confirmation_boundaries() {
        let opts = SetupOptions {
            non_interactive: true,
            json: true,
            ..Default::default()
        };
        for mode in [SetupDiscoveryMode::Ssh, SetupDiscoveryMode::Tailscale] {
            for count in [0, 1, 63, 64] {
                assert!(confirm_automatic_probe_fleet(&opts, mode, count).is_ok());
            }
        }
        // An explicit selection authorizes its whole list, never a prefix.
        assert!(
            confirm_automatic_probe_fleet(&opts, SetupDiscoveryMode::Explicit, usize::MAX).is_ok()
        );
    }

    #[test]
    fn test_setup_tailscale_probe_confirmation_rejects_unattended_large_fleets() {
        for opts in [
            SetupOptions {
                non_interactive: true,
                ..Default::default()
            },
            SetupOptions {
                json: true,
                ..Default::default()
            },
            SetupOptions {
                non_interactive: true,
                dry_run: true,
                resume: true,
                ..Default::default()
            },
        ] {
            for mode in [SetupDiscoveryMode::Ssh, SetupDiscoveryMode::Tailscale] {
                let error = confirm_automatic_probe_fleet(&opts, mode, 65).unwrap_err();
                assert!(matches!(&error, SetupError::Config(_)));
                let message = error.to_string();
                assert!(message.contains("65 hosts"));
                assert!(message.contains("64-host confirmation threshold"));
                assert!(message.contains("--hosts"));
                assert!(message.contains("No SSH probes were started"));
            }
        }
    }

    #[test]
    fn test_setup_resume_hosts_accepts_only_unchanged_discovery_or_selection() {
        let state = SetupState {
            discovery_complete: true,
            discovered_host_names: vec!["Alpha".into(), "operator@beta".into(), "alias".into()],
            probing_complete: true,
            selection_complete: true,
            selected_host_names: vec!["Alpha".into(), "operator@beta".into()],
            ..Default::default()
        };
        for hosts in [
            vec!["alias", "operator@beta", "Alpha", "alias"],
            vec!["operator@beta", "Alpha", "Alpha"],
        ] {
            let opts = SetupOptions {
                resume: true,
                hosts: Some(hosts.into_iter().map(str::to_owned).collect()),
                ..Default::default()
            };
            assert!(opts.validate_resume_hosts(&state).is_ok());
        }
        for hosts in [
            vec![],
            vec!["Alpha"],
            vec!["Alpha", "operator@beta", "new-machine"],
            vec!["alpha", "operator@beta"],
            vec!["Alpha", "other@beta"],
        ] {
            let opts = SetupOptions {
                resume: true,
                hosts: Some(hosts.into_iter().map(str::to_owned).collect()),
                ..Default::default()
            };
            assert!(matches!(
                opts.validate_resume_hosts(&state),
                Err(SetupError::Config(_))
            ));
        }
    }

    #[test]
    fn test_setup_resume_hosts_does_not_lock_unfinished_discovery() {
        let state = SetupState {
            discovery_complete: true,
            discovered_host_names: vec!["old-machine".into()],
            // A list is not an approved selection until the phase completes.
            selected_host_names: vec!["new-machine".into()],
            ..Default::default()
        };
        let opts = SetupOptions {
            resume: true,
            hosts: Some(vec!["new-machine".into()]),
            ..Default::default()
        };
        assert!(opts.validate_resume_hosts(&state).is_ok());
        let probed = SetupState {
            probing_complete: true,
            ..state
        };
        assert!(opts.validate_resume_hosts(&probed).is_err());
        let fresh = SetupOptions {
            resume: false,
            ..opts
        };
        assert!(fresh.validate_resume_hosts(&probed).is_ok());
        let bare_resume = SetupOptions {
            resume: true,
            ..Default::default()
        };
        assert!(bare_resume.validate_resume_hosts(&probed).is_ok());
    }
}
