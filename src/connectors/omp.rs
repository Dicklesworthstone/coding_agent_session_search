//! CASS adapter for `franken_agent_detection::connectors::omp`.
//!
//! FAD owns pi-family parsing. This adapter supplies CASS's provider-qualified
//! Pi/OMP ownership boundary, including native overrides and conventional XDG
//! discovery that must agree across detection, indexing, and watch scans. It
//! also preserves named-profile provenance for direct `sessions` roots.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};

use super::codex::stable_prefix::{
    self, PrefixDeliveryGuard, StablePrefixProvider, StablePrefixSnapshot,
    pi_family_source_read_budget,
};
use super::{
    Connector, DetectionResult, DiscoveredSourceFile, DiscoveredSourceRole, NormalizedConversation,
    ScanContext, ScanRoot,
};

#[cfg(all(test, unix))]
mod prefix_tests;

pub(crate) fn can_attempt_active_jsonl_source(provider: &str, path: &Path) -> bool {
    StablePrefixProvider::from_slug(provider).is_some_and(|provider| {
        matches!(
            provider,
            StablePrefixProvider::PiAgent | StablePrefixProvider::Omp
        ) && pi_family_source_read_budget()
            .is_ok_and(|limit| stable_prefix::can_attempt_for(provider, path, limit))
    })
}

pub(crate) fn guarded_active_jsonl_source(path: &Path) -> bool {
    stable_prefix::guarded_prefix_delivery_for(StablePrefixProvider::PiAgent, path)
        || stable_prefix::guarded_prefix_delivery_for(StablePrefixProvider::Omp, path)
}

/// A JSONL transcript as the pinned pi-family parser selects one; SQLite
/// sessions are read through their own path, not the whole-file budget.
fn is_jsonl_session(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
}

/// Consume the same pinned Pi-family parser through a verified immutable view.
/// Discovery, exclusions and provider ownership have already admitted the
/// original source; a private pathname never becomes a canonical identity.
/// Return false only when the ordinary strict parser still owns this source.
fn scan_prefix_source(
    ctx: &ScanContext,
    source: &DiscoveredSourceFile,
    provider: StablePrefixProvider,
    limit: u64,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    on_complete: &mut dyn FnMut(&SourceCompletion) -> Result<()>,
) -> Result<bool> {
    let previous = stable_prefix::take_previous_prefix_receipt_for(provider, &source.source_path)?;
    let eligible = source.provider_slug == provider.slug()
        && !source.origin.is_remote()
        && source.role == DiscoveredSourceRole::PrimarySessionLog
        && stable_prefix::eligible_for(provider, &source.source_path);
    if !eligible {
        anyhow::ensure!(
            previous.is_none(),
            "Pi-family source requires its prior prefix admission; reconciliation is required"
        );
        return Ok(false);
    }
    let Some(snapshot) = StablePrefixSnapshot::capture_for(
        provider,
        &source.source_path,
        limit,
        previous.as_ref(),
        ctx.progress_tick.as_deref(),
    )?
    else {
        return Ok(false);
    };
    let sessions = franken_agent_detection::connectors::pi_wire::sessions_dir(&source.scan_root);
    let Some(mut conversation) = franken_agent_detection::connectors::pi_wire::parse_session_file(
        snapshot.path(),
        snapshot
            .path()
            .parent()
            .context("Pi-family parser view has no parent")?,
        provider.slug(),
    ) else {
        snapshot.validate(ctx.progress_tick.as_deref())?;
        anyhow::ensure!(
            previous
                .as_ref()
                .is_none_or(|receipt| receipt.message_count == 0),
            "Pi-family source no longer projects its previously published messages"
        );
        let evidence = snapshot.receipt_for(None, None)?;
        // Only unread text at the end is unfinished work. A header alone may
        // be recent or still held open (a new session, or a subagent stopped
        // before its first message); a later message changes the file, which
        // brings the next scan back to it (GH #563).
        if evidence.committed_bytes < evidence.admitted_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Pi-family source has an unfinished tail and no complete messages",
            )
            .into());
        }
        // Match FAD's no-message contract: absence of a conversation does not
        // certify source completion or advance the durable source ledger.
        return Ok(true);
    };
    snapshot.validate(ctx.progress_tick.as_deref())?;
    conversation.source_path.clone_from(&source.source_path);
    conversation.external_id = source
        .source_path
        .strip_prefix(&sessions)
        .ok()
        .and_then(Path::to_str)
        .or_else(|| {
            source
                .source_path
                .file_stem()
                .and_then(|name| name.to_str())
        })
        .map(str::to_owned);
    // The session ID and profile adapters operate on the restored original
    // path in the common delivery callback, just as on the strict path.
    // omp shortens old messages in place, so the digest of the earlier ones no
    // longer matches (GH #593). The archive gives them their text back and then
    // compares every row, which still refuses any other edit. Until it has,
    // the saved receipt stays: it is the last history the archive took.
    let unchecked = provider == StablePrefixProvider::Omp
        && stable_prefix::indexed_bytes_were_rewritten(&source.source_path)
        && previous.as_ref().is_some_and(|previous| {
            conversation
                .messages
                .iter()
                .take(previous.message_count)
                .any(crate::storage::sqlite::may_be_shortened)
        });
    let previous = previous.filter(|_| !unchecked);
    if unchecked {
        stable_prefix::note_unchecked_history(&source.source_path);
    }
    let receipt = snapshot.receipt_for(Some(&conversation), previous.as_ref())?;
    conversation
        .metadata
        .as_object_mut()
        .context("Pi-family parser metadata is not an object")?
        .entry("cass")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("Pi-family parser CASS metadata is not an object")?
        .insert(
            provider.metadata_key().to_owned(),
            serde_json::to_value(&receipt)?,
        );
    {
        let _delivery = PrefixDeliveryGuard::enter(receipt.clone());
        on_conversation(conversation)?;
    }
    snapshot.validate(ctx.progress_tick.as_deref())?;
    let receipt = snapshot.finish_receipt(receipt)?;
    let mut completed_source = source.clone();
    if receipt.partial {
        completed_source.size_bytes = None;
        completed_source.modified_at_ms = None;
    }
    let _completion = PrefixDeliveryGuard::enter_completion(receipt);
    on_complete(&SourceCompletion {
        source: completed_source,
        required_sidecars: Vec::new(),
        conversations_emitted: 1,
    })?;
    Ok(true)
}

pub struct OmpConnector {
    inner: franken_agent_detection::OmpConnector,
}

impl Default for OmpConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl OmpConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: franken_agent_detection::OmpConnector::new(),
        }
    }
}

/// Normalize an OMP profile name using the same contract as OMP v18.
#[must_use]
pub(crate) fn normalize_profile_name(profile: &str) -> Option<String> {
    let name = profile.trim();
    if name.is_empty() || name == "default" || name == "." || name == ".." {
        return None;
    }
    if name.ends_with('.') || name.len() > 64 {
        return None;
    }
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
    {
        return None;
    }
    let base = name.split('.').next().unwrap_or(name);
    let upper = base.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit());
    (!reserved).then(|| name.to_string())
}

/// Resolve the active profile without allowing an empty `OMP_PROFILE` to fall
/// through to legacy `PI_PROFILE`.
#[must_use]
pub(crate) fn active_profile_from_env() -> Option<String> {
    match dotenvy::var("OMP_PROFILE") {
        Ok(value) => normalize_profile_name(&value),
        Err(_) => dotenvy::var("PI_PROFILE")
            .ok()
            .and_then(|value| normalize_profile_name(&value)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PiFamilyOwner {
    Omp,
    PiAgent,
    Unknown,
}

/// Snapshot of the process-level Pi-family ownership inputs.
///
/// Keeping the snapshot separate from path classification makes precedence
/// explicit and ensures a scan does not observe a mixture of environment
/// values if another test or embedding process changes its environment.
#[derive(Debug, Clone)]
pub(crate) struct PiFamilyOwnership {
    pi_sessions_dir: Option<PathBuf>,
    omp_session_dir: Option<PathBuf>,
    shared_agent_dir: Option<PathBuf>,
    omp_config_root: Option<PathBuf>,
    omp_store_roots: Vec<(PathBuf, Option<String>)>,
    active_profile: Option<String>,
}

impl PiFamilyOwnership {
    #[must_use]
    pub(crate) fn live() -> Self {
        let home = dirs::home_dir();
        let active_profile = active_profile_from_env();
        let config_name = dotenvy::var("PI_CONFIG_DIR")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ".omp".to_string());
        let omp_config_root = home
            .as_ref()
            .map(|home| home.join(config_name.trim_start_matches(['/', '\\'])));
        let tagged_roots = local_omp_store_roots_from(
            home.as_deref(),
            nonempty_env_path("XDG_DATA_HOME").as_deref(),
            nonempty_env_path("PI_CODING_AGENT_SESSION_DIR").as_deref(),
            nonempty_env_path("CASS_OMP_DATA_ROOT").as_deref(),
            &config_name,
            active_profile.clone(),
        );

        Self {
            pi_sessions_dir: nonempty_env_path("PI_SESSIONS_DIR"),
            omp_session_dir: nonempty_env_path("PI_CODING_AGENT_SESSION_DIR"),
            shared_agent_dir: nonempty_env_path("PI_CODING_AGENT_DIR"),
            omp_config_root,
            omp_store_roots: tagged_roots,
            active_profile,
        }
    }

    /// Resolve one session path to a single provider identity.
    ///
    /// Provider-specific overrides are checked before any layout heuristic.
    /// `PI_CODING_AGENT_DIR` is intentionally lower priority because both
    /// programs honor it; absent an OMP-specific signal it retains the legacy
    /// Pi Agent identity instead of being indexed once by each connector.
    #[must_use]
    pub(crate) fn owner(&self, path: &Path) -> PiFamilyOwner {
        if self
            .pi_sessions_dir
            .as_deref()
            .is_some_and(|root| path_is_within(path, root))
        {
            return PiFamilyOwner::PiAgent;
        }
        if self
            .omp_session_dir
            .as_deref()
            .is_some_and(|root| path_is_within(path, root))
        {
            return PiFamilyOwner::Omp;
        }
        if self
            .omp_store_roots
            .iter()
            .any(|(root, _)| path_is_within(path, root))
        {
            return PiFamilyOwner::Omp;
        }
        let archive_layout = classify_omp_archive_path(path);
        if self
            .omp_config_root
            .as_deref()
            .is_some_and(|root| path_is_within(path, root))
            || archive_layout == Some(OmpArchivePathClass::ConfigOrMirror)
        {
            return PiFamilyOwner::Omp;
        }
        if has_pi_agent_layout_marker(path) {
            return PiFamilyOwner::PiAgent;
        }
        if self.shared_agent_dir.as_deref().is_some_and(|root| {
            path_is_within(path, root) || path_is_within(path, &root.join("sessions"))
        }) {
            return PiFamilyOwner::PiAgent;
        }
        if archive_layout == Some(OmpArchivePathClass::Xdg) {
            return PiFamilyOwner::Omp;
        }
        PiFamilyOwner::Unknown
    }

    /// Preserve FAD's pre-parse admission and durable completion across the
    /// primary discovery pass and CASS's additional roots. Dedupe before the
    /// host predicate: a source reused from its ledger must not be reopened by
    /// the fallback pass, and the other Pi-family provider must never certify it.
    pub(crate) fn scan_with_source_boundaries(
        &self,
        connector: &dyn Connector,
        ctx: &ScanContext,
        agent_slug: &'static str,
        additional_roots: &[(ScanRoot, Option<String>)],
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        let provider = StablePrefixProvider::from_slug(agent_slug)
            .filter(|provider| {
                matches!(
                    provider,
                    StablePrefixProvider::PiAgent | StablePrefixProvider::Omp
                )
            })
            .context("unsupported Pi-family prefix provider")?;
        // GH #621: one budget for admission and prefix capture. The pinned
        // parser no longer takes a session-read budget: FAD main bounds each
        // read by the opened snapshot's length instead of a fixed cap, so
        // sessions past 100 MiB index without any setter. Invalid
        // configuration still fails the scan before any source callback, as
        // the Codex and Claude budgets do.
        let limit = pi_family_source_read_budget()?;
        let should_scan_source = &mut hooks.should_scan_source;
        let on_source_complete = &mut hooks.on_source_complete;
        let consumer_failed = Cell::new(false);
        let terminal_error = RefCell::new(None);
        let failures = RefCell::new(super::codex::SourceAdmissionFailures::default());
        let complete = RefCell::new(|completion: &SourceCompletion| {
            on_source_complete
                .as_mut()
                .map_or_else(|| Ok(()), |sink| sink(completion))
                .inspect_err(|_| consumer_failed.set(true))
        });
        let prepare = RefCell::new(|mut conversation: NormalizedConversation| {
            if agent_slug == "omp" {
                fill_missing_profiles(std::slice::from_mut(&mut conversation), self);
            }
            promote_transcript_session_ids(std::slice::from_mut(&mut conversation));
            on_conversation(conversation).inspect_err(|_| consumer_failed.set(true))
        });
        let mut should_scan = |source: &DiscoveredSourceFile| {
            stable_prefix::clear_previous_prefix_receipt();
            if terminal_error.borrow().is_some() {
                return false;
            }
            let owned = match agent_slug {
                "omp" => self.owner(&source.source_path) == PiFamilyOwner::Omp,
                "pi_agent" => self.owner(&source.source_path) != PiFamilyOwner::Omp,
                _ => false,
            };
            if !owned {
                return false;
            }
            let canonical = fs::canonicalize(&source.source_path)
                .unwrap_or_else(|_| source.source_path.clone());
            if !seen.insert(canonical)
                || !should_scan_source
                    .as_mut()
                    .is_none_or(|predicate| predicate(source))
            {
                stable_prefix::clear_previous_prefix_receipt();
                return false;
            }
            // The parser would skip an over-budget session without completing
            // it. Record a typed refusal that names the setting admitting it,
            // so the scan reports why it is incomplete, not merely that it is.
            if is_jsonl_session(&source.source_path)
                && fs::metadata(&source.source_path).is_ok_and(|metadata| metadata.len() > limit)
            {
                stable_prefix::clear_previous_prefix_receipt();
                failures.borrow_mut().record(
                    source,
                    std::io::Error::new(
                        std::io::ErrorKind::FileTooLarge,
                        "Pi-family session exceeds its admitted byte budget; raise CASS_PI_MAX_SOURCE_BYTES within the 1 GiB ceiling",
                    )
                    .into(),
                );
                return false;
            }
            match scan_prefix_source(
                ctx,
                source,
                provider,
                limit,
                &mut |conversation| (prepare.borrow_mut())(conversation),
                &mut |completion| (complete.borrow_mut())(completion),
            ) {
                Ok(consumed) => !consumed,
                Err(error) => {
                    if consumer_failed.get() {
                        *terminal_error.borrow_mut() = Some(error);
                    } else {
                        failures.borrow_mut().record(source, error);
                    }
                    false
                }
            }
        };
        let mut forward_complete =
            |completion: &SourceCompletion| (complete.borrow_mut())(completion);
        let mut forward_conversation = |conversation| (prepare.borrow_mut())(conversation);
        let mut filtered_hooks = SourceScanHooks {
            should_scan_source: Some(&mut should_scan),
            on_source_complete: Some(&mut forward_complete),
        };
        connector.scan_with_source_boundaries(
            ctx,
            &mut filtered_hooks,
            &mut forward_conversation,
        )?;
        franken_agent_detection::connectors::pi_wire::scan_roots_with_boundaries(
            additional_roots,
            ctx,
            agent_slug,
            &mut filtered_hooks,
            &mut forward_conversation,
        )?;
        if let Some(error) = terminal_error.into_inner() {
            return Err(error);
        }
        failures.into_inner().finish(Ok(()))
    }

    #[must_use]
    fn omp_scan_roots(&self) -> &[(PathBuf, Option<String>)] {
        &self.omp_store_roots
    }

    /// Return the active process profile only when the transcript is inside
    /// the exact live session-directory override that profile configures.
    ///
    /// OMP ownership alone is not sufficient evidence: CASS archive roots,
    /// copied config homes, XDG stores, and remote mirrors may all belong to a
    /// different invocation. Their profile must come from the path itself.
    #[must_use]
    fn live_session_override_profile(&self, path: &Path) -> Option<&str> {
        if self
            .pi_sessions_dir
            .as_deref()
            .is_some_and(|root| path_is_within(path, root))
        {
            return None;
        }
        self.omp_session_dir
            .as_deref()
            .filter(|root| path_is_within(path, root))?;
        self.active_profile.as_deref()
    }

    #[must_use]
    pub(crate) fn pi_detection_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(root) = &self.pi_sessions_dir
            && root.exists()
        {
            roots.push(root.clone());
        }
        if let Some(root) = &self.shared_agent_dir {
            let sessions = root.join("sessions");
            if sessions.exists() {
                roots.push(sessions);
            }
        }
        dedupe_paths(&mut roots);
        roots
    }

    /// Stable, non-reversible identity of the live inputs that can change
    /// archive ownership. Storage binds its completed legacy-migration marker
    /// to this value so adding a custom XDG/CASS root later cannot strand an
    /// old Pi-labelled OMP row behind a stale fast path.
    #[must_use]
    pub(crate) fn archive_reclassification_context(&self) -> String {
        fn add_path(hasher: &mut blake3::Hasher, label: &str, path: Option<&Path>) {
            hasher.update(label.as_bytes());
            hasher.update(b"\0");
            if let Some(path) = path {
                hasher.update(path.to_string_lossy().as_bytes());
            }
            hasher.update(b"\0");
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cass-pi-family-ownership-v1\0");
        add_path(
            &mut hasher,
            "pi_sessions_dir",
            self.pi_sessions_dir.as_deref(),
        );
        add_path(
            &mut hasher,
            "omp_session_dir",
            self.omp_session_dir.as_deref(),
        );
        add_path(
            &mut hasher,
            "shared_agent_dir",
            self.shared_agent_dir.as_deref(),
        );
        add_path(
            &mut hasher,
            "omp_config_root",
            self.omp_config_root.as_deref(),
        );
        for (root, _) in &self.omp_store_roots {
            add_path(&mut hasher, "omp_store_root", Some(root));
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Bind scan reuse to the ownership and profile inputs that affect parsing.
    /// Keep both path spellings: ownership compares canonical paths when they
    /// exist and raw paths otherwise. A retargeted alias must invalidate reuse
    /// even when its configured spelling and all transcript bytes are unchanged.
    #[must_use]
    pub(crate) fn scan_reuse_context(&self) -> Option<String> {
        fn path_evidence(path: &Path) -> (&Path, Option<PathBuf>) {
            (path, fs::canonicalize(path).ok())
        }

        let store_roots = self
            .omp_store_roots
            .iter()
            .map(|(path, profile)| (path_evidence(path), profile))
            .collect::<Vec<_>>();
        // Path serialization rejects non-Unicode inputs. Missing identity
        // evidence must disable reuse rather than merge distinct native paths.
        let encoded = serde_json::to_vec(&(
            "cass-pi-family-scan-v1",
            self.pi_sessions_dir.as_deref().map(path_evidence),
            self.omp_session_dir.as_deref().map(path_evidence),
            self.shared_agent_dir.as_deref().map(path_evidence),
            self.omp_config_root.as_deref().map(path_evidence),
            store_roots,
            &self.active_profile,
        ))
        .ok()?;
        Some(blake3::hash(&encoded).to_hex().to_string())
    }
}

fn nonempty_env_path(key: &str) -> Option<PathBuf> {
    dotenvy::var(key)
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    if let (Ok(canonical_path), Ok(canonical_root)) =
        (fs::canonicalize(path), fs::canonicalize(root))
    {
        return canonical_path.starts_with(canonical_root);
    }

    // Lexical fallback is needed for historical paths that no longer exist,
    // but it must not bless a prefix that a parent traversal subsequently
    // escapes. The structural classifier applies the same fail-closed rule.
    if path_parts(path).is_none() || path_parts(root).is_none() {
        return false;
    }
    path.starts_with(root)
}

fn path_parts(path: &Path) -> Option<Vec<String>> {
    // Archived paths may have been written on another operating system. Split
    // both separator styles explicitly instead of letting the current host's
    // `Path::components` reinterpret a Windows path as one Unix component.
    // A parent component invalidates structural evidence entirely: archived or
    // missing paths cannot be canonicalized reliably, and accepting a marker
    // before `..` would let the resolved path escape into another provider.
    let mut parts = Vec::new();
    for component in path
        .as_os_str()
        .to_string_lossy()
        .split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
    {
        if component == ".." {
            return None;
        }
        parts.push(component.to_owned());
    }
    Some(parts)
}

fn has_config_omp_layout_marker(parts: &[String]) -> bool {
    parts
        .windows(2)
        .any(|window| window[0] == ".omp" && window[1] == "agent")
        || parts.windows(4).any(|window| {
            window[0] == ".omp"
                && window[1] == "profiles"
                && normalize_profile_name(&window[2]).is_some()
                && window[3] == "agent"
        })
}

fn has_pi_agent_layout_marker(path: &Path) -> bool {
    path_parts(path).is_some_and(|parts| {
        parts
            .windows(2)
            .any(|parts| parts[0] == ".pi" && parts[1] == "agent")
    })
}

fn is_safe_mirror_hash(value: &str) -> bool {
    (8..=16).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn encoded_path_has_marker(encoded: &str, marker: &str) -> bool {
    encoded.match_indices(marker).any(|(index, _)| {
        let end = index + marker.len();
        (index == 0 || encoded.as_bytes()[index - 1] == b'_')
            && (end == encoded.len() || encoded.as_bytes()[end] == b'_')
    })
}

fn safe_mirror_name_has_omp_layout(name: &str) -> bool {
    let Some((encoded, hash)) = name.rsplit_once('_') else {
        return false;
    };
    if !is_safe_mirror_hash(hash) {
        return false;
    }

    encoded == ".omp"
        || encoded_path_has_marker(encoded, ".omp_agent")
        || encoded_path_has_marker(encoded, ".omp_profiles")
        || encoded_path_has_marker(encoded, ".local_share_omp")
}

fn safe_mirror_name_is_omp_profiles_root(name: &str) -> bool {
    let Some((encoded, hash)) = name.rsplit_once('_') else {
        return false;
    };
    is_safe_mirror_hash(hash)
        && encoded.ends_with(".omp_profiles")
        && encoded_path_has_marker(encoded, ".omp_profiles")
}

fn has_sanitized_omp_mirror_marker(parts: &[String]) -> bool {
    // `sources sync` preserves a configured remote path in the mirror
    // container name. A tilde path starts with the provider marker, while an
    // absolute path retains its leading components, for example:
    //
    //   ~/.omp/agent/sessions       -> .omp_agent_sessions_<hash>
    //   /home/u/.omp/agent/sessions -> home_u_.omp_agent_sessions_<hash>
    //
    // Only trust the embedded absolute-path marker in the actual
    // `remotes/<source>/mirror/<safe-name>` slot. Treating the same substring
    // as an OMP signal in an arbitrary local directory would steal Pi-family
    // logs merely because an unrelated ancestor happened to contain `.omp`.
    parts.windows(4).any(|window| {
        window[0] == "remotes"
            && window[2] == "mirror"
            && safe_mirror_name_has_omp_layout(&window[3])
    })
}

fn has_xdg_omp_layout_marker(parts: &[String]) -> bool {
    // `XDG_DATA_HOME` is user-configurable, so the default `.local/share`
    // prefix cannot be the anchor: a relocated data home holds the same
    // `omp/{sessions,profiles}` app layout under an arbitrary parent, and
    // pinning the default prefix made those stores undetectable (the resume
    // path was the first victim — bead roq9y). The durable anchor is the
    // store-INTERNAL chain: `omp/sessions/<sanitized cwd>` (safe-dirname
    // encoding always yields a `-`-prefixed component for the absolute cwd)
    // or `omp/profiles/<valid profile name>/sessions`. Requiring the complete
    // store-internal chain keeps the anti-theft rule intact — a stray `omp`
    // ancestor with arbitrary children still classifies as nothing.
    parts.windows(4).any(|window| {
        window[0] == ".local"
            && window[1] == "share"
            && window[2] == "omp"
            && window[3] == "sessions"
    }) || parts.windows(6).any(|window| {
        window[0] == ".local"
            && window[1] == "share"
            && window[2] == "omp"
            && window[3] == "profiles"
            && normalize_profile_name(&window[4]).is_some()
            && window[5] == "sessions"
    }) || parts
        .windows(3)
        .any(|window| window[0] == "omp" && window[1] == "sessions" && window[2].starts_with('-'))
        || parts.windows(4).any(|window| {
            window[0] == "omp"
                && window[1] == "profiles"
                && normalize_profile_name(&window[2]).is_some()
                && window[3] == "sessions"
        })
}

/// Durable OMP evidence encoded in an archived transcript path.
///
/// This classifier is deliberately independent of the live process
/// environment so the connector ownership boundary and legacy SQLite
/// reclassification use exactly the same structural evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OmpArchivePathClass {
    /// A canonical `.omp` config layout or a production remote-mirror slot.
    ConfigOrMirror,
    /// The OMP XDG app layout, including a relocated `XDG_DATA_HOME`.
    Xdg,
}

#[must_use]
pub(crate) fn classify_omp_archive_path(path: &Path) -> Option<OmpArchivePathClass> {
    let parts = path_parts(path)?;
    if has_config_omp_layout_marker(&parts) || has_sanitized_omp_mirror_marker(&parts) {
        return Some(OmpArchivePathClass::ConfigOrMirror);
    }
    has_xdg_omp_layout_marker(&parts).then_some(OmpArchivePathClass::Xdg)
}

fn push_tagged_root(
    roots: &mut Vec<(PathBuf, Option<String>)>,
    path: PathBuf,
    profile: Option<String>,
) {
    if path.exists() {
        roots.push((path, profile));
    }
}

fn profile_directories(base: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut profiles = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name();
            let profile = normalize_profile_name(name.to_string_lossy().as_ref())?;
            Some((profile, entry.path()))
        })
        .collect::<Vec<_>>();
    profiles.sort_by(|left, right| left.0.cmp(&right.0));
    profiles
}

fn append_config_layout_roots(roots: &mut Vec<(PathBuf, Option<String>)>, config_root: &Path) {
    for (profile, profile_root) in profile_directories(&config_root.join("profiles")) {
        let agent_root = profile_root.join("agent");
        if agent_root.exists() {
            push_tagged_root(roots, agent_root, Some(profile));
        } else if profile_root.join("sessions").exists() {
            push_tagged_root(roots, profile_root, Some(profile));
        }
    }
    push_tagged_root(roots, config_root.join("agent"), None);
}

fn append_xdg_layout_roots(roots: &mut Vec<(PathBuf, Option<String>)>, app_root: &Path) {
    for (profile, profile_root) in profile_directories(&app_root.join("profiles")) {
        push_tagged_root(roots, profile_root, Some(profile));
    }
    push_tagged_root(roots, app_root.to_path_buf(), None);
}

/// Expand an explicitly OMP-qualified root without sweeping sibling Pi data.
fn declared_omp_store_roots(root: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut roots = Vec::new();

    append_config_layout_roots(&mut roots, &root.join(".omp"));
    append_xdg_layout_roots(&mut roots, &root.join(".local/share/omp"));
    append_xdg_layout_roots(&mut roots, &root.join("omp"));
    append_config_layout_roots(&mut roots, root);

    if root.join("sessions").exists()
        || root.file_name().is_some_and(|name| name == "sessions")
        || root.file_name().is_some_and(|name| name == "omp")
    {
        push_tagged_root(
            &mut roots,
            root.to_path_buf(),
            profile_from_session_path(root),
        );
    }

    // A provider-specific override may directly name a flat or not-yet-filled
    // store. Only fall back to the declared root when no narrower OMP layout
    // was found, so a copied home containing both `.pi` and `.omp` is not
    // recursively swept as OMP.
    if roots.is_empty() {
        push_tagged_root(
            &mut roots,
            root.to_path_buf(),
            profile_from_session_path(root),
        );
    }

    dedupe_tagged_roots(&mut roots);
    roots
}

fn local_omp_store_roots_from(
    home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    omp_session_dir: Option<&Path>,
    cass_omp_data_root: Option<&Path>,
    config_name: &str,
    active_profile: Option<String>,
) -> Vec<(PathBuf, Option<String>)> {
    let mut roots = Vec::new();

    if let Some(session_dir) = omp_session_dir {
        push_tagged_root(&mut roots, session_dir.to_path_buf(), active_profile);
    }
    if let Some(root) = cass_omp_data_root {
        roots.extend(declared_omp_store_roots(root));
    }
    if let Some(home) = home {
        let config_root = home.join(config_name.trim_start_matches(['/', '\\']));
        append_config_layout_roots(&mut roots, &config_root);

        let xdg_root = xdg_data_home.map_or_else(
            || home.join(".local/share/omp"),
            |data_home| data_home.join("omp"),
        );
        append_xdg_layout_roots(&mut roots, &xdg_root);
    } else if let Some(data_home) = xdg_data_home {
        append_xdg_layout_roots(&mut roots, &data_home.join("omp"));
    }

    dedupe_tagged_roots(&mut roots);
    roots
}

fn cass_omp_store_roots() -> Vec<(PathBuf, Option<String>)> {
    nonempty_env_path("CASS_OMP_DATA_ROOT")
        .as_deref()
        .map(declared_omp_store_roots)
        .unwrap_or_default()
}

fn dedupe_paths(paths: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| {
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        seen.insert(key)
    });
}

fn dedupe_tagged_roots(roots: &mut Vec<(PathBuf, Option<String>)>) {
    let mut seen = HashSet::new();
    roots.retain(|(path, _)| {
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        seen.insert(key)
    });
}

/// Return an explicit OMP session/store override that owns `path`.
///
/// `PI_CODING_AGENT_DIR` is deliberately included only as a resume/scan-root
/// resolver, not as an OMP identity signal: Pi Agent and OMP both honor that
/// variable, so it cannot safely distinguish the two by itself.
#[must_use]
pub(crate) fn configured_session_root(path: &Path) -> Option<PathBuf> {
    if let Some(root) = nonempty_env_path("PI_SESSIONS_DIR")
        && path_is_within(path, &root)
    {
        return None;
    }

    if let Some(root) = nonempty_env_path("PI_CODING_AGENT_SESSION_DIR")
        && path_is_within(path, &root)
    {
        return Some(root);
    }

    for (root, _) in cass_omp_store_roots() {
        if path_is_within(path, &root) {
            return Some(if root.file_name().is_some_and(|name| name == "sessions") {
                root
            } else {
                let sessions = root.join("sessions");
                if sessions.exists() { sessions } else { root }
            });
        }
    }

    if active_profile_from_env().is_none()
        && let Some(agent_root) = nonempty_env_path("PI_CODING_AGENT_DIR")
    {
        let sessions = agent_root.join("sessions");
        if path_is_within(path, &sessions) {
            return Some(sessions);
        }
    }

    None
}

/// Recover a valid named profile from canonical, custom-config, or XDG OMP
/// session paths. Callers must first establish that the path belongs to OMP.
#[must_use]
pub(crate) fn profile_from_session_path(path: &Path) -> Option<String> {
    let parts = path_parts(path)?;

    // `sources sync` flattens the `~/.omp/profiles` preset into one
    // provider-qualified mirror container. The profile then sits directly
    // below the safe name instead of below a literal `profiles` component:
    //
    //   remotes/<source>/mirror/.omp_profiles_<hash>/<profile>/agent/sessions
    //
    // Recover it only from that exact production slot. A marker-shaped
    // directory elsewhere is not authoritative profile provenance.
    for window in parts.windows(7) {
        let [
            remotes,
            _source,
            mirror,
            safe_root,
            profile,
            agent,
            sessions,
        ] = window
        else {
            continue;
        };
        if remotes == "remotes"
            && mirror == "mirror"
            && safe_mirror_name_is_omp_profiles_root(safe_root)
            && agent == "agent"
            && sessions == "sessions"
        {
            return normalize_profile_name(profile);
        }
    }

    for window in parts.windows(4) {
        if window[0] == "profiles" && window[2] == "agent" && window[3] == "sessions" {
            return normalize_profile_name(&window[1]);
        }
    }
    for window in parts.windows(3) {
        if window[0] == "profiles" && window[2] == "sessions" {
            return normalize_profile_name(&window[1]);
        }
    }
    None
}

/// Resolve the profile needed to reopen one OMP transcript.
///
/// A path-encoded named profile is durable provenance. The process profile is
/// only valid for the exact `PI_CODING_AGENT_SESSION_DIR` live override; an
/// unrelated active profile must never be attached to a CASS archive or copy.
#[must_use]
pub(crate) fn resume_profile_from_path(path: &Path) -> Option<String> {
    profile_from_session_path(path).or_else(|| {
        PiFamilyOwnership::live()
            .live_session_override_profile(path)
            .map(str::to_owned)
    })
}

fn path_is_in_resolved_config_store_from(
    path: &Path,
    home: &Path,
    config_name: &str,
    active_profile: Option<&str>,
) -> bool {
    let path_profile = profile_from_session_path(path);
    if path_profile.is_none() && active_profile.is_some() {
        return false;
    }

    let config_root = home.join(config_name.trim_start_matches(['/', '\\']));
    let sessions = path_profile.as_deref().map_or_else(
        || config_root.join("agent/sessions"),
        |profile| {
            config_root
                .join("profiles")
                .join(profile)
                .join("agent/sessions")
        },
    );
    path_is_within(path, &sessions)
}

/// True only when `path` belongs to the home/config store that the generated
/// OMP command will resolve without an explicit `--session-dir`.
///
/// Archive discovery intentionally indexes copied homes, remote mirrors, and
/// secondary XDG stores as well. Structural `.omp` or profile markers alone
/// therefore cannot prove that the current OMP process will reopen that same
/// store.
#[must_use]
pub(crate) fn is_resolved_live_config_session_path(path: &Path) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let config_name = dotenvy::var("PI_CONFIG_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ".omp".to_string());
    let active_profile = active_profile_from_env();
    path_is_in_resolved_config_store_from(path, &home, &config_name, active_profile.as_deref())
}

/// True when an unambiguous OMP layout or OMP-only environment override owns
/// `path`.
#[must_use]
pub(crate) fn owns_session_path(path: &Path) -> bool {
    PiFamilyOwnership::live().owner(path) == PiFamilyOwner::Omp
}

#[cfg(test)]
fn has_omp_layout_marker(path: &Path) -> bool {
    classify_omp_archive_path(path).is_some()
}

/// Reconcile profile provenance for explicit roots that FAD cannot tag on its
/// own (for example `~/.omp/profiles/work/agent/sessions`). A structural path
/// profile is authoritative over a process-level fallback tag.
fn fill_missing_profiles(
    conversations: &mut [NormalizedConversation],
    ownership: &PiFamilyOwnership,
) {
    for conversation in conversations {
        // The transcript path is the durable provenance source. An explicit
        // fallback scan may have been seeded with the process's active profile,
        // but that local launch setting must not override a named profile that
        // is encoded in an XDG/config-layout path (and may belong to a mirror).
        if let Some(profile) = profile_from_session_path(&conversation.source_path) {
            if let Some(metadata) = conversation.metadata.as_object_mut() {
                metadata.insert("profile".into(), serde_json::Value::String(profile));
            }
            continue;
        }

        let profile_missing = conversation
            .metadata
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .is_none();
        if !profile_missing {
            continue;
        }
        let profile = ownership
            .live_session_override_profile(&conversation.source_path)
            .map(str::to_owned);
        if let Some(profile) = profile
            && let Some(metadata) = conversation.metadata.as_object_mut()
        {
            metadata.insert("profile".into(), serde_json::Value::String(profile));
        }
    }
}

fn direct_root_profile(root: &ScanRoot, ownership: &PiFamilyOwnership) -> Option<String> {
    profile_from_session_path(&root.path).or_else(|| {
        // A process-level profile describes only the live session override. It
        // says nothing about a copied local transcript or a remote transcript.
        if root.origin.is_remote() {
            None
        } else {
            ownership
                .live_session_override_profile(&root.path)
                .map(str::to_owned)
        }
    })
}

fn fad_recognizes_explicit_root(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == "sessions" || name == "omp")
        || path.to_string_lossy().contains(".omp")
}

/// Prefer the transcript's own session id (parsed from the `session` header
/// and recorded in metadata by franken-agent-detection) over the
/// path-derived fallback `external_id`.
///
/// `external_id` is one third of the conversation identity key
/// (`UNIQUE(source_id, agent_id, external_id)`), and the embedded id is
/// stable when a session file is moved or its store is relocated; the
/// path-derived fallback is not. Both pi-family connectors promote so the
/// scheme stays uniform across the shared wire format. Storage recognizes this
/// pi-family identity upgrade by source-qualified path plus message overlap and
/// rekeys the existing conversation in place before merging appended messages.
pub(crate) fn promote_transcript_session_ids(conversations: &mut [NormalizedConversation]) {
    for conversation in conversations {
        let session_id = conversation
            .metadata
            .get("session_id")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if let Some(session_id) = session_id {
            conversation.external_id = Some(session_id);
        }
    }
}

/// Extract the Pi-family project-folder scope (and named profile, if any)
/// owning `path`, e.g. `--tmp-proj-a--` or `profile:work/--tmp-proj-a--`.
///
/// Both top-level transcripts (`.../sessions/<project>/<ts>_<sid>.jsonl`) and
/// their nested subagent sidecars (`.../sessions/<project>/<ts>_<sid>/0-Worker.jsonl`)
/// resolve to the same `<project>` scope so moved/forked copies in different
/// project folders disambiguate cleanly without colliding on the embedded
/// session header ID (GH #592).
#[must_use]
pub(crate) fn pi_family_session_folder_scope(path: &Path) -> Option<String> {
    let parts = path_parts(path)?;
    if parts.len() < 2 {
        return None;
    }

    let mut folder: Option<&str> = None;
    for index in (0..parts.len().saturating_sub(2)).rev() {
        if parts[index] == "sessions" {
            let candidate = parts[index + 1].as_str();
            if !candidate.is_empty() && candidate != "." && candidate != ".." {
                folder = Some(candidate);
                break;
            }
        }
    }
    if folder.is_none() {
        // Direct session root override (e.g. `PI_CODING_AGENT_SESSION_DIR`)
        // without a literal `sessions` ancestor still uses OMP's `--project--`
        // encoded folder convention.
        for candidate in parts[..parts.len() - 1].iter().rev() {
            if candidate.len() > 4 && candidate.starts_with("--") && candidate.ends_with("--") {
                folder = Some(candidate.as_str());
                break;
            }
        }
    }

    let folder = folder?;
    if let Some(profile) = profile_from_session_path(path) {
        Some(format!("profile:{profile}/{folder}"))
    } else {
        Some(folder.to_owned())
    }
}

/// Build the deterministic project-folder-scoped `external_id` used only when
/// two Pi-family transcripts share an embedded session ID across distinct
/// project folders or profiles (GH #592).
#[must_use]
pub(crate) fn pi_family_scoped_external_id(
    raw_external_id: &str,
    source_path: &Path,
) -> Option<String> {
    let trimmed = raw_external_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scope = pi_family_session_folder_scope(source_path)?;
    let suffix = format!("@{scope}");
    if trimmed.ends_with(&suffix) {
        Some(trimmed.to_owned())
    } else {
        Some(format!("{trimmed}{suffix}"))
    }
}

/// True when both paths lead to one session file, for example through a link.
pub(crate) fn same_session_file(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (dunce::canonicalize(left), dunce::canonicalize(right)),
            (Ok(left), Ok(right)) if left == right
        )
}

/// True when a session file was moved rather than copied: the file its
/// conversation was indexed from is gone and `current` is there (GH #592).
/// A path that cannot be inspected is never taken for a moved one.
pub(crate) fn session_file_moved(previous: &Path, current: &Path) -> bool {
    matches!(previous.try_exists(), Ok(false)) && matches!(current.try_exists(), Ok(true))
}

/// True when `canonical_external_id` matches `incoming_external_id` either
/// directly or via the deterministic Pi-family project-folder scope for
/// `source_path`.
#[must_use]
pub(crate) fn pi_family_external_id_matches_scoped(
    source_path: &Path,
    incoming_external_id: Option<&str>,
    canonical_external_id: Option<&str>,
) -> bool {
    if incoming_external_id == canonical_external_id {
        return true;
    }
    let (Some(incoming), Some(canonical)) = (incoming_external_id, canonical_external_id) else {
        return false;
    };
    pi_family_scoped_external_id(incoming, source_path).as_deref() == Some(canonical)
}

fn unrecognized_direct_session_roots(
    ctx: &ScanContext,
    ownership: &PiFamilyOwnership,
) -> Vec<ScanRoot> {
    ctx.scan_roots
        .iter()
        .filter(|root| {
            !fad_recognizes_explicit_root(&root.path)
                && ownership.owner(&root.path) == PiFamilyOwner::Omp
        })
        .cloned()
        .collect()
}

pub(crate) fn append_missing_sources(
    sources: &mut Vec<DiscoveredSourceFile>,
    additional: impl IntoIterator<Item = DiscoveredSourceFile>,
) {
    let mut seen = sources
        .iter()
        .map(|source| {
            std::fs::canonicalize(&source.source_path)
                .unwrap_or_else(|_| source.source_path.clone())
        })
        .collect::<std::collections::HashSet<_>>();
    sources.extend(additional.into_iter().filter(|source| {
        let key = std::fs::canonicalize(&source.source_path)
            .unwrap_or_else(|_| source.source_path.clone());
        seen.insert(key)
    }));
}

impl Connector for OmpConnector {
    fn detect(&self) -> DetectionResult {
        let ownership = PiFamilyOwnership::live();
        let mut detection = self.inner.detect();
        detection
            .root_paths
            .retain(|root| ownership.owner(root) == PiFamilyOwner::Omp);
        for (root, _) in ownership.omp_scan_roots() {
            if ownership.owner(root) != PiFamilyOwner::Omp {
                continue;
            }
            let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            let already_reported = detection.root_paths.iter().any(|existing| {
                fs::canonicalize(existing).unwrap_or_else(|_| existing.clone()) == canonical
            });
            if !already_reported {
                detection.evidence.push(format!(
                    "CASS Pi-family ownership policy found OMP root: {}",
                    root.display()
                ));
                detection.root_paths.push(root.to_path_buf());
            }
        }
        detection.detected = !detection.root_paths.is_empty();
        detection
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        self.inner.supports_streaming_scan()
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), on_conversation)
    }

    fn supports_source_boundaries(&self) -> bool {
        self.inner.supports_source_boundaries()
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let ownership = PiFamilyOwnership::live();
        let mut additional_roots = Vec::new();
        if ctx.use_default_detection() {
            additional_roots.extend(
                ownership
                    .omp_scan_roots()
                    .iter()
                    .map(|(path, profile)| (ScanRoot::local(path.clone()), profile.clone())),
            );
        }
        additional_roots.extend(
            unrecognized_direct_session_roots(ctx, &ownership)
                .into_iter()
                .map(|root| {
                    let profile = direct_root_profile(&root, &ownership);
                    (root, profile)
                }),
        );
        ownership.scan_with_source_boundaries(
            &self.inner,
            ctx,
            "omp",
            &additional_roots,
            hooks,
            on_conversation,
        )
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let ownership = PiFamilyOwnership::live();
        let mut sources = self.inner.discover_source_files(ctx)?;

        if ctx.use_default_detection() {
            let roots = ownership
                .omp_scan_roots()
                .iter()
                .map(|(path, _)| ScanRoot::local(path.clone()))
                .collect::<Vec<_>>();
            let fallback =
                franken_agent_detection::connectors::pi_wire::discover_sources(&roots, ctx, "omp");
            append_missing_sources(&mut sources, fallback);
        }

        let direct_roots = unrecognized_direct_session_roots(ctx, &ownership);
        if !direct_roots.is_empty() {
            let fallback = franken_agent_detection::connectors::pi_wire::discover_sources(
                &direct_roots,
                ctx,
                "omp",
            );
            append_missing_sources(&mut sources, fallback);
        }
        sources.retain(|source| ownership.owner(&source.source_path) == PiFamilyOwner::Omp);
        Ok(sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{Origin, Platform};
    use serde_json::json;

    fn write_session(store_root: &Path, id: &str) -> PathBuf {
        let session_dir = store_root.join("sessions/project");
        fs::create_dir_all(&session_dir).expect("create test session directory");
        let path = session_dir.join(format!("2026-08-24T12-00-00_{id}.jsonl"));
        let transcript = [
            json!({"type":"session","id":id,"timestamp":"2026-08-24T12:00:00Z","cwd":"/project"}),
            json!({"type":"message","timestamp":"2026-08-24T12:00:01Z","message":{"role":"user","content":id}}),
        ]
        .into_iter()
        .map(|entry| entry.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(&path, format!("{transcript}\n")).expect("write test session");
        path
    }

    #[test]
    fn pi_family_source_boundaries_preserve_ownership_identity_and_profiles() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let copied_home = temp.path().join("copied-home");
        let pi_path = write_session(&copied_home.join(".pi/agent"), "pi-session");
        let omp_path = write_session(&copied_home.join(".omp/profiles/work/agent"), "omp-session");
        let root = ScanRoot::remote(
            copied_home,
            Origin::remote_with_host("laptop", "laptop.example"),
            Some(Platform::Macos),
        );
        let ctx = ScanContext::with_roots(temp.path().join("cass-state"), vec![root], None);
        // (session id, connector, expected source path, expected profile)
        type Case = (
            &'static str,
            Box<dyn Connector>,
            PathBuf,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "pi-session",
                Box::new(super::super::pi_agent::PiAgentConnector::new()),
                pi_path,
                None,
            ),
            (
                "omp-session",
                Box::new(OmpConnector::new()),
                omp_path,
                Some("work"),
            ),
        ];
        for (id, connector, expected_path, profile) in cases {
            assert!(connector.supports_streaming_scan());
            assert!(connector.supports_source_boundaries());
            let discovered = connector.discover_source_files(&ctx)?;
            assert_eq!(discovered.len(), 1, "only this provider's source is owned");
            let mut admitted = Vec::new();
            let mut completed = Vec::new();
            let mut conversations = Vec::new();
            connector.scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        admitted.push(source.clone());
                        true
                    }),
                    on_source_complete: Some(&mut |completion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        completed.push(completion.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    conversations.push(conversation);
                    Ok(())
                },
            )?;
            assert_eq!(admitted, discovered, "admission retains discovery identity");
            assert_eq!(
                completed, discovered,
                "completion retains discovery identity"
            );
            assert_eq!(conversations.len(), 1);
            let conversation = &conversations[0];
            assert_eq!(conversation.source_path, expected_path);
            assert_eq!(conversation.external_id.as_deref(), Some(id));
            assert_eq!(
                conversation
                    .metadata
                    .get("profile")
                    .and_then(|value| value.as_str()),
                profile,
            );
        }
        Ok(())
    }

    #[test]
    fn pi_family_source_admission_skip_survives_overlapping_fallback_roots() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cases: Vec<(&str, &str, Box<dyn Connector>)> = vec![
            (
                ".pi/agent",
                "pi_agent",
                Box::new(franken_agent_detection::PiAgentConnector::new()),
            ),
            (
                ".omp/agent",
                "omp",
                Box::new(franken_agent_detection::OmpConnector::new()),
            ),
        ];
        for (layout, slug, inner) in cases {
            let path = temp.path().join(layout);
            write_session(&path, slug);
            let root = ScanRoot::local(path.clone());
            let ctx =
                ScanContext::with_roots(temp.path().join("cass-state"), vec![root.clone()], None);
            let mut admissions = 0;
            let policy = ownership(None, None, None, Vec::new(), None);
            policy.scan_with_source_boundaries(
                inner.as_ref(),
                &ctx,
                slug,
                &[
                    (root.clone(), None),
                    (root.with_path(path.join("sessions")), None),
                ],
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        admissions += 1;
                        false
                    }),
                    on_source_complete: Some(&mut |_| {
                        anyhow::bail!("a reused source must not emit completion")
                    }),
                },
                &mut |_| anyhow::bail!("a reused source must not be parsed by the fallback"),
            )?;
            assert_eq!(admissions, 1, "each source is offered to the ledger once");
        }
        Ok(())
    }

    #[test]
    fn pi_family_callback_failure_withholds_source_completion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cases: Vec<(&str, Box<dyn Connector>)> = vec![
            (
                ".pi/agent",
                Box::new(super::super::pi_agent::PiAgentConnector::new()),
            ),
            (".omp/agent", Box::new(OmpConnector::new())),
        ];
        for (layout, connector) in cases {
            let path = temp.path().join(layout);
            write_session(&path, "callback-error");
            let ctx = ScanContext::with_roots(
                temp.path().join("cass-state"),
                vec![ScanRoot::local(path)],
                None,
            );
            let mut completions = 0;
            let result = connector.scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        completions += 1;
                        Ok(())
                    }),
                },
                &mut |_| anyhow::bail!("fixture persistence failure"),
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("fixture persistence failure")
            );
            assert_eq!(
                completions, 0,
                "failed persistence cannot certify this source"
            );
        }
        Ok(())
    }

    fn ownership(
        pi_sessions_dir: Option<PathBuf>,
        omp_session_dir: Option<PathBuf>,
        shared_agent_dir: Option<PathBuf>,
        omp_store_roots: Vec<PathBuf>,
        active_profile: Option<&str>,
    ) -> PiFamilyOwnership {
        PiFamilyOwnership {
            pi_sessions_dir,
            omp_session_dir,
            shared_agent_dir,
            omp_config_root: None,
            omp_store_roots: omp_store_roots
                .into_iter()
                .map(|path| (path, None))
                .collect(),
            active_profile: active_profile.map(str::to_owned),
        }
    }

    #[test]
    fn profile_paths_are_validated_across_omp_layouts() {
        assert_eq!(
            profile_from_session_path(Path::new(
                "/home/dev/.omp/profiles/work/agent/sessions/project/session.jsonl"
            )),
            Some("work".to_string())
        );
        assert_eq!(
            profile_from_session_path(Path::new(
                "/home/dev/custom-omp/profiles/review/agent/sessions/project/session.jsonl"
            )),
            Some("review".to_string())
        );
        assert_eq!(
            profile_from_session_path(Path::new(
                "/home/dev/.local/share/omp/profiles/fast/sessions/project/session.jsonl"
            )),
            Some("fast".to_string())
        );
        assert_eq!(
            profile_from_session_path(Path::new(
                r"C:\Users\dev\.omp\profiles\windows\agent\sessions\project\session.jsonl"
            )),
            Some("windows".to_string()),
            "profile provenance must survive cross-platform archived paths"
        );
        assert_eq!(
            profile_from_session_path(Path::new(
                "/home/dev/.omp/profiles/con/agent/sessions/project/session.jsonl"
            )),
            None,
            "reserved profile names must never reach `omp --profile`"
        );
    }

    #[test]
    fn sanitized_remote_profile_paths_require_the_production_mirror_slot() -> anyhow::Result<()> {
        fn check_valid_root(remote_root: &str) -> anyhow::Result<()> {
            let safe_name = crate::sources::sync::path_to_safe_dirname(remote_root);
            let production_path = PathBuf::from("/cass/remotes/build-host/mirror")
                .join(&safe_name)
                .join("work/agent/sessions/project/session.jsonl");
            anyhow::ensure!(
                profile_from_session_path(&production_path)
                    .as_deref()
                    .is_some_and(|profile| profile.eq("work")),
                "production mirror profile was not recovered from {production_path:?}"
            );

            let incidental_path = PathBuf::from("/cass/ordinary-cache")
                .join(&safe_name)
                .join("work/agent/sessions/project/session.jsonl");
            anyhow::ensure!(
                profile_from_session_path(&incidental_path).is_none(),
                "a sanitized profile root outside remotes/<source>/mirror is not provenance"
            );

            Ok(())
        }

        check_valid_root("~/.omp/profiles")?;
        check_valid_root("/home/dev/.omp/profiles")?;

        let safe_name = crate::sources::sync::path_to_safe_dirname("~/.omp/profiles");
        let invalid_profile = PathBuf::from("/cass/remotes/build-host/mirror")
            .join(safe_name)
            .join("con/agent/sessions/project/session.jsonl");
        anyhow::ensure!(
            profile_from_session_path(&invalid_profile).is_none(),
            "reserved profile names must stay invalid after mirror flattening"
        );

        Ok(())
    }

    #[test]
    fn canonical_and_xdg_paths_are_unambiguous_omp_owners() {
        assert!(has_omp_layout_marker(Path::new(
            "/home/dev/.omp/agent/sessions/project/session.jsonl"
        )));
        assert!(has_omp_layout_marker(Path::new(
            "/home/dev/.local/share/omp/profiles/work/sessions/project/session.jsonl"
        )));
        assert!(has_omp_layout_marker(Path::new(
            "/srv/custom-data/omp/sessions/-home-dev-project/session.jsonl"
        )));
        assert!(has_omp_layout_marker(Path::new(
            "/srv/custom-data/omp/profiles/work/sessions/-home-dev-project/session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            "/home/dev/.pi/agent/sessions/project/session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            "/home/dev/.omp-cache/agent/sessions/project/session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            "/srv/omp/sessions/project/session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            "/srv/omp/profiles/work/docs/session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            "/home/dev/.local/share/omp/profiles/work/docs/session.jsonl"
        )));
        assert!(has_omp_layout_marker(Path::new(
            r"C:\Users\dev\.omp\agent\sessions\project\session.jsonl"
        )));
        assert!(!has_omp_layout_marker(Path::new(
            r"C:\Users\dev\.omp-cache\agent\sessions\project\session.jsonl"
        )));
    }

    #[test]
    fn parent_traversal_invalidates_all_pi_family_layout_evidence() {
        let policy = ownership(None, None, None, Vec::new(), None);
        for path in [
            Path::new("/archive/.omp/agent/../../.pi/agent/sessions/x.jsonl"),
            Path::new(r"C:\archive\.omp\agent\..\..\.pi\agent\sessions\x.jsonl"),
            Path::new("/archive/.pi/agent/../../.omp/agent/sessions/x.jsonl"),
            Path::new(r"C:\archive\.pi\agent\..\..\.omp\agent\sessions\x.jsonl"),
        ] {
            assert_eq!(classify_omp_archive_path(path), None);
            assert!(!has_pi_agent_layout_marker(path));
            assert_eq!(
                policy.owner(path),
                PiFamilyOwner::Unknown,
                "a lexical parent traversal must fail closed for both providers: {}",
                path.display()
            );
        }

        let omp_root = PathBuf::from("/srv/omp-sessions");
        let omp_policy = ownership(None, Some(omp_root.clone()), None, Vec::new(), None);
        assert_eq!(
            omp_policy.owner(&omp_root.join("../pi-sessions/project/x.jsonl")),
            PiFamilyOwner::Unknown,
            "a missing historical path must not escape an explicit OMP root through lexical prefix matching"
        );
        let pi_root = PathBuf::from("/srv/pi-sessions");
        let pi_policy = ownership(Some(pi_root.clone()), None, None, Vec::new(), None);
        assert_eq!(
            pi_policy.owner(&pi_root.join("../omp-sessions/project/x.jsonl")),
            PiFamilyOwner::Unknown,
            "a missing historical path must not escape an explicit Pi root through lexical prefix matching"
        );
    }

    #[test]
    fn archive_context_tracks_ownership_roots_not_profile_metadata() {
        let root = PathBuf::from("/srv/omp-sessions");
        let mut work = ownership(
            None,
            Some(root.clone()),
            None,
            vec![root.clone()],
            Some("work"),
        );
        work.omp_store_roots[0].1 = Some("work".to_string());
        let mut review = work.clone();
        review.active_profile = Some("review".to_string());
        review.omp_store_roots[0].1 = Some("review".to_string());
        assert_eq!(
            work.archive_reclassification_context(),
            review.archive_reclassification_context(),
            "profile tags change metadata and resume behavior, not archive ownership"
        );

        let mut moved = review;
        moved.omp_session_dir = Some(PathBuf::from("/srv/other-omp-sessions"));
        assert_ne!(
            work.archive_reclassification_context(),
            moved.archive_reclassification_context(),
            "a provider-qualified ownership root change must invalidate migration completion"
        );
    }

    #[test]
    fn scan_reuse_context_tracks_ownership_and_profile_metadata() {
        let root = PathBuf::from("/fixture/omp-sessions");
        let mut work = ownership(
            None,
            Some(root.clone()),
            None,
            vec![root.clone()],
            Some("work"),
        );
        work.omp_store_roots[0].1 = Some("work".to_string());
        let original = work.scan_reuse_context().unwrap();
        assert_eq!(
            work.scan_reuse_context().as_deref(),
            Some(original.as_str())
        );

        let mut profile = work.clone();
        profile.active_profile = Some("review".to_string());
        assert_ne!(profile.scan_reuse_context().unwrap(), original);
        let mut tagged_root = work.clone();
        tagged_root.omp_store_roots[0].1 = Some("review".to_string());
        assert_ne!(tagged_root.scan_reuse_context().unwrap(), original);

        let mut pi_override = work.clone();
        pi_override.pi_sessions_dir = Some(root.clone());
        assert_eq!(work.owner(&root), PiFamilyOwner::Omp);
        assert_eq!(pi_override.owner(&root), PiFamilyOwner::PiAgent);
        assert_ne!(pi_override.scan_reuse_context().unwrap(), original);

        let mut shared = work.clone();
        shared.shared_agent_dir = Some(PathBuf::from("/fixture/shared-agent"));
        assert_ne!(shared.scan_reuse_context().unwrap(), original);
        let mut config = work;
        config.omp_config_root = Some(PathBuf::from("/fixture/custom-config"));
        assert_ne!(config.scan_reuse_context().unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn scan_reuse_context_detects_retargeted_ownership_aliases() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        let alias = temp.path().join("session-override");
        symlink(&first, &alias)?;
        let policy = ownership(None, Some(alias.clone()), None, vec![alias.clone()], None);
        let original = policy.scan_reuse_context().unwrap();
        assert_eq!(policy.owner(&first), PiFamilyOwner::Omp);
        assert_eq!(policy.owner(&second), PiFamilyOwner::Unknown);

        // Retain the prior alias so the fixture never needs to remove a file.
        fs::rename(&alias, temp.path().join("previous-session-override"))?;
        symlink(&second, &alias)?;
        assert_eq!(policy.owner(&first), PiFamilyOwner::Unknown);
        assert_eq!(policy.owner(&second), PiFamilyOwner::Omp);
        assert_ne!(policy.scan_reuse_context().unwrap(), original);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scan_reuse_context_refuses_non_unicode_ownership_paths() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/fixture/\xff".to_vec()));
        let policy = ownership(Some(path), None, None, Vec::new(), None);
        assert!(policy.scan_reuse_context().is_none());
    }

    #[test]
    fn sanitized_omp_markers_require_the_exact_production_mirror_slot() {
        let tilde_name = crate::sources::sync::path_to_safe_dirname("~/.omp/agent/sessions");
        let absolute_name = crate::sources::sync::path_to_safe_dirname(
            "/home/dev/.local/share/omp/profiles/work/sessions",
        );
        for safe_name in [&tilde_name, &absolute_name] {
            let production_path = PathBuf::from("/cass/remotes/build-host/mirror")
                .join(safe_name)
                .join("sessions/project/session.jsonl");
            assert_eq!(
                classify_omp_archive_path(&production_path),
                Some(OmpArchivePathClass::ConfigOrMirror)
            );

            let incidental_path = PathBuf::from("/cass/ordinary-cache")
                .join(safe_name)
                .join("sessions/project/session.jsonl");
            assert_eq!(classify_omp_archive_path(&incidental_path), None);
        }

        assert_eq!(
            classify_omp_archive_path(Path::new(
                "/cass/remotes/build-host/mirror/.omp_agent_sessions_not-a-hash/sessions/session.jsonl"
            )),
            None,
            "a marker-shaped mirror name without the sync hash is not trustworthy provenance"
        );
        assert_eq!(
            classify_omp_archive_path(Path::new(
                "/cass/remotes/build-host/mirror/.omp_backup_0123456789abcdef/sessions/session.jsonl"
            )),
            None,
            "an unrelated dot-directory must not become OMP merely because its name starts with .omp"
        );
        for invalid_hash in [
            "0123456",
            "0123456789abcdef0",
            "0123456789abcdeF",
            "0123456789abcdeg",
        ] {
            let path = PathBuf::from("/cass/remotes/build-host/mirror")
                .join(format!(".omp_agent_sessions_{invalid_hash}"))
                .join("sessions/session.jsonl");
            assert_eq!(
                classify_omp_archive_path(&path),
                None,
                "only the lowercase 8-to-16-character hex producer range is valid: {invalid_hash}"
            );
        }
    }

    #[test]
    fn resolved_config_store_rejects_copies_and_inactive_default_store() {
        let home = Path::new("/home/dev");
        assert!(path_is_in_resolved_config_store_from(
            Path::new("/home/dev/.omp/agent/sessions/project/session.jsonl"),
            home,
            ".omp",
            None,
        ));
        assert!(!path_is_in_resolved_config_store_from(
            Path::new("/archive/dev/.omp/agent/sessions/project/session.jsonl"),
            home,
            ".omp",
            None,
        ));
        assert!(!path_is_in_resolved_config_store_from(
            Path::new("/home/dev/.omp/agent/sessions/project/session.jsonl"),
            home,
            ".omp",
            Some("work"),
        ));
        assert!(path_is_in_resolved_config_store_from(
            Path::new("/home/dev/custom/profiles/work/agent/sessions/project/session.jsonl"),
            home,
            "custom",
            Some("other"),
        ));
    }

    #[test]
    fn provider_specific_overrides_beat_conflicting_layout_markers() {
        let pi_root = PathBuf::from("/srv/omp/sessions");
        let pi_policy = ownership(Some(pi_root.clone()), None, None, Vec::new(), None);
        assert_eq!(
            pi_policy.owner(&pi_root.join("project/session.jsonl")),
            PiFamilyOwner::PiAgent,
            "PI_SESSIONS_DIR must outrank the broad /omp/sessions heuristic"
        );

        let omp_root = PathBuf::from("/srv/.pi/agent/sessions");
        let omp_policy = ownership(None, Some(omp_root.clone()), None, Vec::new(), None);
        assert_eq!(
            omp_policy.owner(&omp_root.join("project/session.jsonl")),
            PiFamilyOwner::Omp,
            "PI_CODING_AGENT_SESSION_DIR must outrank the .pi layout heuristic"
        );
    }

    #[test]
    fn shared_agent_override_has_one_legacy_owner() {
        let shared = PathBuf::from("/srv/shared-agent");
        let policy = ownership(None, None, Some(shared.clone()), Vec::new(), None);
        assert_eq!(
            policy.owner(&shared.join("sessions/project/session.jsonl")),
            PiFamilyOwner::PiAgent
        );
    }

    #[test]
    fn conventional_xdg_and_cass_override_roots_are_scannable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let xdg_app = home.join(".local/share/omp");
        let cass_root = temp.path().join("custom-omp-store");
        write_session(&xdg_app, "xdg-default");
        write_session(&cass_root, "cass-override");

        let roots =
            local_omp_store_roots_from(Some(&home), None, None, Some(&cass_root), ".omp", None);
        assert!(roots.iter().any(|(root, _)| root == &xdg_app));
        assert!(roots.iter().any(|(root, _)| root == &cass_root));

        let ctx = ScanContext::local_default(temp.path().join("cass-state"), None);
        let mut conversations =
            franken_agent_detection::connectors::pi_wire::scan_homes_tagged(&roots, &ctx, "omp")
                .expect("scan provider-qualified OMP roots");
        conversations.sort_by(|left, right| left.external_id.cmp(&right.external_id));
        assert_eq!(conversations.len(), 2);
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.agent_slug == "omp")
        );
    }

    #[test]
    fn structural_profile_replaces_a_conflicting_fallback_tag() {
        let temp = tempfile::tempdir().expect("tempdir");
        let profile_root = temp.path().join("share/omp/profiles/work");
        write_session(&profile_root, "profile-authority");
        let ctx = ScanContext::local_default(temp.path().join("cass-state"), None);
        let mut conversations = franken_agent_detection::connectors::pi_wire::scan_homes_tagged(
            &[(profile_root, Some("other".to_string()))],
            &ctx,
            "omp",
        )
        .expect("scan deliberately mistagged profile root");
        assert_eq!(conversations[0].metadata["profile"], "other");

        let ownership = ownership(None, None, None, Vec::new(), None);
        fill_missing_profiles(&mut conversations, &ownership);

        assert_eq!(conversations[0].metadata["profile"], "work");
    }

    #[test]
    fn missing_profile_fallback_is_limited_to_the_live_session_override() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_root = temp.path().join("cass-archive");
        write_session(&archive_root, "archive-profile");
        let ctx = ScanContext::local_default(temp.path().join("cass-state"), None);
        let mut archived = franken_agent_detection::connectors::pi_wire::scan_homes_tagged(
            &[(archive_root.clone(), None)],
            &ctx,
            "omp",
        )
        .expect("scan untagged CASS archive");
        let archive_policy = ownership(None, None, None, vec![archive_root], Some("local-profile"));

        fill_missing_profiles(&mut archived, &archive_policy);

        assert!(
            archived[0]
                .metadata
                .get("profile")
                .and_then(serde_json::Value::as_str)
                .is_none(),
            "an unrelated process profile must not relabel an untagged CASS archive"
        );

        let override_root = temp.path().join("live-session-override");
        write_session(&override_root, "live-profile");
        let mut live = franken_agent_detection::connectors::pi_wire::scan_homes_tagged(
            &[(override_root.clone(), None)],
            &ctx,
            "omp",
        )
        .expect("scan untagged live override");
        let live_policy = ownership(
            None,
            Some(override_root),
            None,
            Vec::new(),
            Some("local-profile"),
        );

        fill_missing_profiles(&mut live, &live_policy);

        assert_eq!(live[0].metadata["profile"], "local-profile");
    }

    #[test]
    fn only_the_live_session_override_inherits_the_active_profile() {
        let local_profile = Some("local-profile");
        let archive_root = PathBuf::from("/cass/archives/custom-store");
        let archive_policy = ownership(None, None, None, vec![archive_root.clone()], local_profile);
        let local_archive = ScanRoot::local(archive_root);
        assert_eq!(direct_root_profile(&local_archive, &archive_policy), None);

        let remote = ScanRoot::remote(
            PathBuf::from("/cass/remotes/build-host/mirror/custom-store"),
            Origin::remote_with_host("build-host", "build-host.example"),
            Some(Platform::Linux),
        );
        assert_eq!(direct_root_profile(&remote, &archive_policy), None);

        let structural = ScanRoot::local(PathBuf::from(
            "/home/dev/.local/share/omp/profiles/work/sessions",
        ));
        assert_eq!(
            direct_root_profile(&structural, &archive_policy).as_deref(),
            Some("work")
        );

        let override_root = PathBuf::from("/srv/omp-live-sessions");
        let override_policy = ownership(
            None,
            Some(override_root.clone()),
            None,
            Vec::new(),
            local_profile,
        );
        let live_override = ScanRoot::local(override_root.join("project"));
        assert_eq!(
            direct_root_profile(&live_override, &override_policy).as_deref(),
            local_profile
        );
    }

    #[test]
    fn declared_broad_root_does_not_sweep_sibling_pi_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let copied_home = temp.path().join("copied-home");
        write_session(&copied_home.join(".omp/agent"), "omp-only");
        write_session(&copied_home.join(".pi/agent"), "pi-only");

        let roots = declared_omp_store_roots(&copied_home);
        assert!(
            roots
                .iter()
                .any(|(root, _)| root == &copied_home.join(".omp/agent"))
        );
        assert!(!roots.iter().any(|(root, _)| root == &copied_home));
        assert!(
            roots
                .iter()
                .all(|(root, _)| !root.starts_with(copied_home.join(".pi")))
        );
    }

    #[test]
    fn pi_family_session_folder_scope_handles_sessions_sidecars_profiles_and_overrides() {
        let main_a = Path::new(
            "/home/u/.omp/agent/sessions/--tmp-proj-a--/2026-11-01T10-00-00-000Z_0199c0de.jsonl",
        );
        let sidecar_a = Path::new(
            "/home/u/.omp/agent/sessions/--tmp-proj-a--/2026-11-01T10-00-00-000Z_0199c0de/0-Worker.jsonl",
        );
        let main_b = Path::new(
            "/home/u/.omp/agent/sessions/--tmp-proj-b--/2026-11-01T10-00-00-000Z_0199c0de.jsonl",
        );
        let profile_work = Path::new(
            "/home/u/.omp/profiles/work/agent/sessions/--tmp-proj-a--/2026-11-01_0199c0de.jsonl",
        );
        let direct_override =
            Path::new("/srv/custom-omp/--tmp-proj-c--/2026-11-01_0199c0de/0-Worker.jsonl");

        assert_eq!(
            pi_family_session_folder_scope(main_a).as_deref(),
            Some("--tmp-proj-a--")
        );
        assert_eq!(
            pi_family_session_folder_scope(sidecar_a).as_deref(),
            Some("--tmp-proj-a--")
        );
        assert_eq!(
            pi_family_session_folder_scope(main_b).as_deref(),
            Some("--tmp-proj-b--")
        );
        assert_eq!(
            pi_family_session_folder_scope(profile_work).as_deref(),
            Some("profile:work/--tmp-proj-a--")
        );
        assert_eq!(
            pi_family_session_folder_scope(direct_override).as_deref(),
            Some("--tmp-proj-c--")
        );
        assert_eq!(
            pi_family_scoped_external_id("0199c0de", main_b).as_deref(),
            Some("0199c0de@--tmp-proj-b--")
        );
        assert_eq!(
            pi_family_scoped_external_id("0199c0de@--tmp-proj-b--", main_b).as_deref(),
            Some("0199c0de@--tmp-proj-b--")
        );
        assert!(pi_family_external_id_matches_scoped(
            main_b,
            Some("0199c0de"),
            Some("0199c0de@--tmp-proj-b--")
        ));
        assert!(!pi_family_external_id_matches_scoped(
            main_a,
            Some("0199c0de"),
            Some("0199c0de@--tmp-proj-b--")
        ));
    }
}
