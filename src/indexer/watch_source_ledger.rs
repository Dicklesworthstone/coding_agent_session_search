//! Durable source observations for the live watcher.
//!
//! A provider-wide timestamp cannot identify the files left behind by an active
//! writer. Reuse the startup source contract, but certify publication only after
//! every conversation from a stable source has reached a committed lexical
//! batch. Recovery may then skip those sources even while a sibling retains
//! root-wide replay debt.

use super::watch_source_cache::SourceObservationLookup;
use super::*;
use crate::franken_sync::compat::TransactionExt;
use crate::raw_mirror::PendingCapture;
use crate::storage::sqlite::SourceIngestLedgerEntry;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};

#[cfg(test)]
#[path = "watch_source_ledger_tests.rs"]
mod boundary_tests;

const MAX_RECEIPT_ENTRIES: usize = 65_536;
const MAX_RECEIPT_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECEIPT_ENTRY_BYTES: usize = 256 * 1024;
const MAX_REUSED_PATH_BYTES: usize = 8 * 1024 * 1024;
const MAX_INVALIDATION_BYTES: usize = 8 * 1024 * 1024;
const MAX_CANONICAL_REFUSAL_BYTES: usize = 8 * 1024 * 1024;

struct Completion {
    remaining: usize,
    entry: SourceIngestLedgerEntry,
    partial: bool,
    certified: bool,
    /// A complete prefix still needs its bounded proof through publication
    /// when the live parsing policy cannot be encoded for durable reuse.
    /// Such proof authorizes this scan only, never a reusable source receipt.
    can_publish_receipt: bool,
    /// The scan left the earlier messages of this rewritten source to the
    /// archive. Its saved receipt stays until the archive has taken them.
    history_unchecked: bool,
    owed_captures: Vec<PendingCapture>,
    budget_bytes: usize,
}

impl Completion {
    fn published_observation(&self) -> Result<Cow<'_, str>> {
        if self.owed_captures.is_empty() {
            return Ok(Cow::Borrowed(&self.entry.observation));
        }
        let mut value: serde_json::Value = serde_json::from_str(&self.entry.observation)?;
        crate::raw_mirror::record_pending_captures(&mut value, &self.owed_captures);
        Ok(Cow::Owned(serde_json::to_string(&value)?))
    }

    /// A file with several conversations reports the same copy for each.
    fn owe_capture(&mut self, owed: PendingCapture) {
        match self
            .owed_captures
            .iter_mut()
            .find(|known| known.source_path == owed.source_path)
        {
            Some(known) => *known = owed,
            None => self.owed_captures.push(owed),
        }
    }
}

#[derive(Default)]
pub(super) struct WatchSourceLedger {
    completions: HashMap<PathBuf, Completion>,
    /// Hermes files a conversation under `<database>/<session>`, while its
    /// store completes under the physical database path: the first to the
    /// second.
    session_stores: HashMap<PathBuf, PathBuf>,
    completion_bytes: usize,
    admitted_keys: BTreeSet<String>,
    prefix_invalidations: HashMap<String, String>,
    invalidation_bytes: usize,
    canonical_refused_paths: HashSet<PathBuf>,
    canonical_refused_keys: HashSet<String>,
    canonical_refusal_bytes: usize,
    reused_path_bytes: usize,
    pub(super) reused_sources: Vec<PathBuf>,
    pub(super) active_sources_skipped: usize,
    pub(super) unstable_sources: bool,
    /// A session was read up to its last complete record and is still being
    /// written. It must be read again, but nothing it held was left out.
    pub(super) growing_sources: bool,
    /// GH #573: for a configured local root, the sources the connector's
    /// default local roots own. They are skipped before parsing.
    pub(super) earlier_local_claims: Option<LocalSourceClaims>,
    /// Where the raw mirror lives. Without it, a source that owes a raw copy
    /// is always read again.
    pub(super) capture_data_dir: Option<PathBuf>,
}

impl WatchSourceLedger {
    /// Sources whose complete delivered stream and reconstruction inputs were
    /// observed stable. These paths certify parsing, not publication: callers
    /// must still require every admitted canonical/lexical batch to commit.
    pub(super) fn completed_source_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.completions
            .iter()
            .filter(|(path, completion)| {
                self.may_publish_source(path) && completion.certified && !completion.partial
            })
            .map(|(path, _)| path)
    }

    /// The source whose completion covers a conversation filed under `path`.
    fn completing_source(&self, path: &Path) -> PathBuf {
        path.parent()
            .and_then(|store| self.session_stores.get(store))
            .map_or(path, PathBuf::as_path)
            .to_path_buf()
    }

    fn note_reused_source(&mut self, path: &Path) {
        let path_bytes = path.as_os_str().len();
        if self.reused_sources.len() < MAX_RECEIPT_ENTRIES
            && self.reused_path_bytes.saturating_add(path_bytes) <= MAX_REUSED_PATH_BYTES
        {
            self.reused_path_bytes += path_bytes;
            self.reused_sources.push(path.to_path_buf());
        }
    }

    /// Typed prefix packets enter the spool provisionally. A missing final
    /// validation must discard that packet, not demote it to ordinary ingest.
    pub(super) fn may_publish_source(&self, path: &Path) -> bool {
        !self.canonical_refused_paths.contains(path)
            && self.completions.get(path).is_none_or(|completion| {
                completion.certified && !self.canonical_refused_keys.contains(&completion.entry.key)
            })
    }

    /// A read-only canonical preflight refused this source before mutation.
    /// Keep explicit eligibility state even without an optimization receipt:
    /// absence must never turn a refused source back into ordinary admission.
    /// Aliases sharing the same durable source key remain refused as well.
    pub(super) fn defer_canonical_source(&mut self, path: &Path) -> Result<()> {
        let key = self.completions.get(path).map(|entry| &entry.entry.key);
        let new_path = !self.canonical_refused_paths.contains(path);
        let new_key = key.is_some_and(|key| !self.canonical_refused_keys.contains(key));
        let bytes = self
            .canonical_refusal_bytes
            .saturating_add(if new_path { path.as_os_str().len() } else { 0 })
            .saturating_add(if new_key {
                key.map_or(0, String::len)
            } else {
                0
            });
        anyhow::ensure!(
            (!new_path || self.canonical_refused_paths.len() < MAX_RECEIPT_ENTRIES)
                && (!new_key || self.canonical_refused_keys.len() < MAX_RECEIPT_ENTRIES)
                && bytes <= MAX_CANONICAL_REFUSAL_BYTES,
            "watch canonical refusal identities exceed their retention budget"
        );
        if let Some(key) = key.filter(|_| new_key) {
            self.canonical_refused_keys.insert(key.clone());
        }
        if new_path {
            self.canonical_refused_paths.insert(path.to_path_buf());
        }
        if let Some(completion) = self.completions.get_mut(path) {
            completion.certified = false;
        }
        self.canonical_refusal_bytes = bytes;
        self.unstable_sources = true;
        Ok(())
    }

    pub(super) fn has_canonical_refusals(&self) -> bool {
        !self.canonical_refused_paths.is_empty()
    }

    pub(super) fn align_prefix_metadata(
        &self,
        conversation: &mut NormalizedConversation,
    ) -> Result<()> {
        let packet_has_prefix = crate::connectors::codex::StablePrefixProvider::ALL
            .iter()
            .any(|provider| {
                conversation
                    .metadata
                    .get("cass")
                    .and_then(|cass| cass.get(provider.metadata_key()))
                    .is_some()
            });
        let completion = self
            .completions
            .get(&conversation.source_path)
            .filter(|completion| completion.certified);
        let Some(completion) = completion else {
            anyhow::ensure!(
                !packet_has_prefix,
                "watch prefix packet has no certified source completion"
            );
            return Ok(());
        };
        let saved: serde_json::Value = serde_json::from_str(&completion.entry.observation)?;
        if let Some(prefix) = crate::connectors::codex::observation_receipt(&saved)? {
            align_source_prefix_metadata(conversation, &prefix)?;
        } else {
            anyhow::ensure!(
                !packet_has_prefix,
                "watch prefix packet lost its source completion evidence"
            );
        }
        Ok(())
    }

    pub(super) fn revalidate_prefixes(
        &mut self,
        active_filter: &ActiveSessionSourceFilter,
        progress: Option<&IndexingProgress>,
    ) -> Result<()> {
        for (path, completion) in &mut self.completions {
            if let Some(progress) = progress {
                progress.check_stop()?;
            }
            if !completion.certified {
                continue;
            }
            match revalidate_prefix_observation(&mut completion.entry.observation) {
                Err(_) => {
                    completion.certified = false;
                    self.unstable_sources = true;
                    active_filter.defer_source(path);
                }
                Ok(Some(prefix)) if prefix.partial => {
                    // A later source in the scan may have taken long enough
                    // for this one to grow. Publish only its retained prefix.
                    completion.partial = true;
                    self.growing_sources = true;
                    active_filter.defer_source(path);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Discover with no wall-clock cutoff when the connector can identify
    /// sources. This also finds imported/backdated files and restart gaps.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan(
        &mut self,
        connector: &dyn Connector,
        connector_name: &str,
        ctx: &ScanContext,
        saved: &HashMap<String, String>,
        allow_reuse: bool,
        replay_canonical: bool,
        active_filter: &ActiveSessionSourceFilter,
        progress: Option<&IndexingProgress>,
        deliver: &mut dyn FnMut(NormalizedConversation) -> Result<bool>,
    ) -> Result<()> {
        self.scan_with_ledger_lookup(
            connector,
            connector_name,
            ctx,
            saved,
            allow_reuse,
            replay_canonical,
            active_filter,
            progress,
            &mut |_| Ok(SourceObservationLookup::Unusable),
            deliver,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan_with_ledger_lookup(
        &mut self,
        connector: &dyn Connector,
        connector_name: &str,
        ctx: &ScanContext,
        saved: &HashMap<String, String>,
        allow_reuse: bool,
        replay_canonical: bool,
        active_filter: &ActiveSessionSourceFilter,
        progress: Option<&IndexingProgress>,
        lookup: &mut dyn FnMut(&str) -> Result<SourceObservationLookup>,
        deliver: &mut dyn FnMut(NormalizedConversation) -> Result<bool>,
    ) -> Result<()> {
        if !connector.supports_source_boundaries() {
            return connector
                .scan_with_callback(ctx, &mut |conversation| deliver(conversation).map(|_| ()));
        }
        let mut ctx = ctx.clone();
        ctx.since_ts = None;
        let (producer_contract, source_reuse_enabled) =
            source_ledger_producer_contract(connector_name)?;
        // As in startup, a self-contained provider needs no second inventory
        // merely to prove that it has no sidecars. Unknown policies fail closed.
        let dependencies = if !crate::connectors::source_dependencies::source_dependency_policy(
            connector_name,
        )
        .observes_parent_directory()
        {
            Default::default()
        } else {
            let mut path_bytes = 0usize;
            crate::connectors::source_dependencies::observation::DependencyObservations::capture(
                connector
                    .discover_source_files(&ctx)?
                    .into_iter()
                    .take(MAX_RECEIPT_ENTRIES)
                    .map(|source| source.source_path)
                    .take_while(|path| {
                        path_bytes = path_bytes.saturating_add(path.as_os_str().len());
                        path_bytes <= MAX_REUSED_PATH_BYTES
                    }),
            )
        };
        let primary_before = RefCell::new(None);
        let parent_before = RefCell::new(None);
        let current_source = RefCell::new(None::<DiscoveredSourceFile>);
        let sessions = RefCell::new(crate::connectors::hermes::SessionReuse::default());
        let filtered = Cell::new(false);
        let ledger = RefCell::new(self);
        let terminal_admission_error = RefCell::new(None);
        let source_failures =
            RefCell::new(crate::connectors::codex::SourceAdmissionFailures::default());
        let sibling_prefixes = OnceCell::<SiblingPrefixIndex>::new();
        // Admitted on their earlier messages alone, with their ledger keys.
        let rewritten_sources = RefCell::new(Vec::<(PathBuf, Option<String>)>::new());
        let mut should_scan = |source: &DiscoveredSourceFile| {
            if terminal_admission_error.borrow().is_some() {
                return false;
            }
            if progress.is_some_and(IndexingProgress::stop_requested) {
                return false;
            }
            // Codex and Claude omit completion when their file changes during
            // parsing. Observe the preceding admission at the next boundary
            // as well, so that omission cannot silently consume its event.
            if let Some(previous) = current_source.borrow_mut().take()
                && super::watch_source_stability::observed_source_changed(
                    &previous,
                    &[],
                    primary_before.borrow().as_ref(),
                    parent_before.borrow().as_ref(),
                    &dependencies.files,
                )
            {
                ledger.borrow_mut().unstable_sources = true;
            }
            if let Some(progress) = progress {
                progress.tick_activity();
            }
            if should_skip_foreign_zcode_source(connector_name, &source.source_path) {
                filtered.set(true);
                return false;
            }
            // GH #573: a default local root owns and indexes this file.
            if ledger
                .borrow()
                .earlier_local_claims
                .as_ref()
                .is_some_and(|claims| claims.owns(&source.source_path))
            {
                return false;
            }
            filtered.set(
                scan_path_exclusions_active()
                    && !crate::connectors::source_dependencies::can_reuse_with_path_exclusions(
                        connector_name,
                        &source.provider_slug,
                    ),
            );
            let key = source_ledger_key(source, &ctx);
            let mut saved_observation = key
                .as_ref()
                .and_then(|key| saved.get(key))
                .map(|observation| Cow::Borrowed(observation.as_str()));
            let prefix_provider =
                crate::connectors::codex::StablePrefixProvider::from_slug(&source.provider_slug);
            if prefix_provider.is_some()
                && saved_observation.is_none()
                && saved.contains_key(super::watch_source_cache::INCOMPLETE_SOURCE_LEDGER_KEY)
            {
                let resolved = key
                    .as_deref()
                    .map_or(Ok(SourceObservationLookup::Unusable), &mut *lookup);
                match resolved {
                    Ok(SourceObservationLookup::Absent) => {}
                    Ok(SourceObservationLookup::Observation(observation)) => {
                        // This owned value lives only through admission. Its
                        // validated overlap may enter the bounded invalidation
                        // set, but the optimization cache never grows here.
                        saved_observation = Some(Cow::Owned(observation));
                    }
                    Ok(SourceObservationLookup::Unusable) => {
                        ledger.borrow_mut().unstable_sources = true;
                        active_filter.defer_source(&source.source_path);
                        tracing::warn!(source_path = %source.source_path.display(),
                            "watch source observation cannot be read within its budget; preserving source evidence");
                        return false;
                    }
                    Err(error) => {
                        ledger.borrow_mut().unstable_sources = true;
                        active_filter.defer_source(&source.source_path);
                        *terminal_admission_error.borrow_mut() =
                            Some(error.context("reading omitted watch source observation"));
                        return false;
                    }
                }
            }
            let saved_observation = saved_observation.as_deref();
            let reuse_allowed = source_reuse_enabled
                && allow_reuse
                && env!("CASS_SOURCE_INGEST_REUSE") == "true"
                && !filtered.get();
            let standing = saved_observation
                .filter(|_| reuse_allowed)
                .and_then(|observation| {
                    crate::raw_mirror::standing_refusals(
                        ledger.borrow().capture_data_dir.as_deref(),
                        observation,
                    )
                });
            let reusable = standing.is_some()
                && saved_observation.is_some_and(|observation| {
                    (!replay_canonical || observation_has_watch_publication(observation))
                        && source_ledger_matches_with_contract(
                            observation,
                            source,
                            &producer_contract,
                        )
                });
            if reusable {
                let mut ledger = ledger.borrow_mut();
                ledger.note_reused_source(&source.source_path);
                if let Some((data_dir, standing)) = ledger.capture_data_dir.as_deref().zip(standing)
                {
                    crate::raw_mirror::note_standing_refusals(
                        data_dir,
                        crate::connectors::archive_provider_slug(connector_name),
                        &source.origin,
                        standing,
                    );
                }
                return false;
            }
            if connector_name == "hermes" {
                // A replay must deliver every session it is to publish again.
                sessions.borrow_mut().offer(
                    saved_observation.filter(|_| reuse_allowed && !replay_canonical),
                    &producer_contract,
                );
            }
            // A local writer's lock is a retry condition, not evidence that
            // the saved prefix is corrupt. Leave its durable proof untouched
            // and let healthy siblings publish; verify the entire previous
            // object/content proof once this source can be admitted again.
            if should_skip_active_session_source_before_parse(
                active_filter,
                source.origin.kind,
                &source.source_path,
                connector_name,
            ) {
                ledger.borrow_mut().active_sources_skipped += 1;
                return false;
            }
            if let Some(provider) = prefix_provider {
                let sibling_observation = if saved_observation.is_none() {
                    sibling_prefixes
                        .get_or_init(|| SiblingPrefixIndex::from_saved(saved))
                        .lookup(provider, &source.source_path, source.origin.is_remote())
                } else {
                    None
                };
                let effective_prefix_observation = saved_observation
                    .map(Cow::Borrowed)
                    .or_else(|| sibling_observation.map(Cow::Owned));
                if let Err(error) = crate::connectors::codex::set_previous_prefix_receipt_for(
                    provider,
                    &source.source_path,
                    effective_prefix_observation.as_deref(),
                ) {
                    let reconcile_sources =
                        crate::storage::sqlite::source_prefix_reconciliation_authorized();
                    if super::may_read_rewritten_source(
                        provider,
                        &source.source_path,
                        effective_prefix_observation.as_deref(),
                        reconcile_sources,
                        &error,
                    ) {
                        tracing::info!(
                            connector = connector_name,
                            source = %source.source_path.display(),
                            error = %error,
                            reconcile_sources,
                            "reading a watch source again whose saved prefix receipt no longer matches"
                        );
                        if !reconcile_sources {
                            rewritten_sources
                                .borrow_mut()
                                .push((source.source_path.clone(), key.clone()));
                        }
                    } else {
                        ledger.borrow_mut().unstable_sources = true;
                        active_filter.defer_source(&source.source_path);
                        source_failures.borrow_mut().record(source, error);
                        return false;
                    }
                }
            }
            if let Some(key) = key {
                let invalidation = if prefix_provider.is_some() {
                    match saved_observation
                        .map(invalidated_prefix_observation)
                        .transpose()
                    {
                        Ok(value) => value.flatten(),
                        Err(error) => {
                            ledger.borrow_mut().unstable_sources = true;
                            active_filter.defer_source(&source.source_path);
                            source_failures.borrow_mut().record(source, error);
                            return false;
                        }
                    }
                } else {
                    None
                };
                let mut ledger = ledger.borrow_mut();
                let previous_bytes = ledger
                    .prefix_invalidations
                    .get(&key)
                    .map_or(0, |value| key.len() + value.len());
                let next_bytes = ledger
                    .invalidation_bytes
                    .saturating_sub(previous_bytes)
                    .saturating_add(
                        invalidation
                            .as_ref()
                            .map_or(0, |value| key.len() + value.len()),
                    );
                if (!ledger.admitted_keys.contains(&key)
                    && ledger.admitted_keys.len() >= MAX_RECEIPT_ENTRIES)
                    || next_bytes > MAX_INVALIDATION_BYTES
                {
                    // Never erase unknown high-water proofs to make room.
                    // Stop admitting new mutations and retain discovery debt.
                    ledger.unstable_sources = true;
                    active_filter.defer_source(&source.source_path);
                    return false;
                }
                ledger.invalidation_bytes = next_bytes;
                ledger.admitted_keys.insert(key.clone());
                if let Some(invalidation) = invalidation {
                    ledger.prefix_invalidations.insert(key, invalidation);
                }
            }
            *primary_before.borrow_mut() = source_file_observation(&source.source_path);
            *parent_before.borrow_mut() = dependencies.parent_for(&source.source_path).cloned();
            *current_source.borrow_mut() = Some(source.clone());
            true
        };
        let mut complete = |completion: &franken_agent_detection::connectors::SourceCompletion| {
            if let Some(progress) = progress {
                progress.check_stop()?;
            }
            let sessions = sessions.borrow();
            let prefix_observation =
                source_prefix_ledger_observation(&completion.source, &producer_contract, true)?;
            let partial =
                crate::connectors::codex::current_prefix_receipt(&completion.source.source_path)
                    .is_some_and(|receipt| receipt.partial)
                    || prefix_observation.as_ref().is_some_and(|value| {
                        crate::connectors::codex::observation_receipt(value)
                            .is_ok_and(|prefix| prefix.is_some_and(|prefix| prefix.partial))
                    });
            if partial {
                ledger.borrow_mut().growing_sources = true;
                active_filter.defer_source(&completion.source.source_path);
            }
            // A source can deliver nothing because it holds nothing, or because
            // the ledger already covers every session in it.
            let unchanged = completion.conversations_emitted == 0 && sessions.reused_any();
            // The packet's typed prefix proof is checked again by canonical
            // preflight. Retain its certified completion even if the producer
            // contract forbids caching: removing the provisional entry here
            // would deliver a packet that can never pass that preflight.
            // Uncacheable partial prefixes retain their existing deferral.
            if (!source_reuse_enabled && (partial || prefix_observation.is_none()))
                || filtered.get()
                || (completion.conversations_emitted == 0 && !unchanged)
            {
                return Ok(());
            }
            let Some(key) = source_ledger_key(&completion.source, &ctx) else {
                return Ok(());
            };
            let mut store_moved = sessions.store_moved();
            let mut value = if let Some(observation) = prefix_observation {
                anyhow::ensure!(
                    completion.required_sidecars.is_empty(),
                    "prefix receipt cannot certify unobserved sidecars"
                );
                observation
            } else if !store_moved
                && let Some((primary, dependencies)) = source_observations_after_scan(
                    &completion.source,
                    &completion.required_sidecars,
                    primary_before.borrow().as_ref(),
                    parent_before.borrow().as_ref(),
                    &dependencies.files,
                )
            {
                let mut value = serde_json::json!({
                    "primary": primary,
                    "dependencies": dependencies,
                    "producer_contract": producer_contract,
                });
                // A replay reads this to skip a source. It accounts for each
                // canonical conversation by path, and a Hermes session's is
                // not its store's: replays read those stores in full.
                if connector_name != "hermes" {
                    value["watch_published"] = serde_json::Value::Bool(true);
                }
                value
            } else {
                if store_moved
                    || super::watch_source_stability::observed_source_changed(
                        &completion.source,
                        &completion.required_sidecars,
                        primary_before.borrow().as_ref(),
                        parent_before.borrow().as_ref(),
                        &dependencies.files,
                    )
                {
                    ledger.borrow_mut().unstable_sources = true;
                }
                let Some(value) =
                    sessions.uncertified_record(&completion.source.source_path, &producer_contract)
                else {
                    return Ok(());
                };
                store_moved = true;
                value
            };
            sessions.record_in(&mut value);
            let mut observation = ReceiptBuffer::default();
            if serde_json::to_writer(&mut observation, &value).is_err() {
                return Ok(());
            }
            let entry = SourceIngestLedgerEntry {
                key,
                observation: String::from_utf8(observation.0)
                    .expect("JSON serialization produces UTF-8"),
            };
            let mut ledger = ledger.borrow_mut();
            let bytes = entry.key.capacity()
                + entry.observation.capacity()
                + completion.source.source_path.as_os_str().len();
            let previous = ledger.completions.get(&completion.source.source_path);
            let retained = ledger
                .completion_bytes
                .saturating_sub(previous.map_or(0, |value| value.budget_bytes));
            if (previous.is_none() && ledger.completions.len() >= MAX_RECEIPT_ENTRIES)
                || retained.saturating_add(bytes) > MAX_RECEIPT_BYTES
            {
                // Lack of an optimization receipt never drops source content.
                // The canonical and lexical batches still publish normally.
                return Ok(());
            }
            if unchanged {
                ledger.note_reused_source(&completion.source.source_path);
            }
            ledger.completion_bytes = retained + bytes;
            ledger.completions.insert(
                completion.source.source_path.clone(),
                Completion {
                    remaining: completion.conversations_emitted,
                    entry,
                    partial: partial || store_moved,
                    certified: true,
                    can_publish_receipt: source_reuse_enabled,
                    history_unchecked: crate::connectors::codex::stable_prefix::history_unchecked(
                        &completion.source.source_path,
                    ),
                    owed_captures: Vec::new(),
                    budget_bytes: bytes,
                },
            );
            Ok(())
        };
        let result = crate::connectors::hermes::scan_with_session_reuse(
            connector,
            connector_name,
            &ctx,
            &sessions,
            &mut franken_agent_detection::connectors::SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                if let Some(progress) = progress {
                    progress.check_stop()?;
                }
                if connector_name == "hermes"
                    && let Some(store) = conversation.source_path.parent()
                    && let Some(source) = current_source.borrow().as_ref()
                {
                    let mut ledger = ledger.borrow_mut();
                    if !ledger.session_stores.contains_key(store) {
                        ledger
                            .session_stores
                            .insert(store.to_path_buf(), source.source_path.clone());
                    }
                }
                if crate::connectors::codex::current_prefix_receipt(&conversation.source_path)
                    .is_some()
                {
                    // Reserve enough for the maximum permitted serialized
                    // receipt BEFORE the packet can enter the publication
                    // spool. Sources complete sequentially, so this reserves
                    // one entry, not a maximum entry per previously read file.
                    let source = current_source
                        .borrow()
                        .clone()
                        .context("prefix delivery lacks an admitted source")?;
                    let key = source_ledger_key(&source, &ctx);
                    let mut ledger = ledger.borrow_mut();
                    let bytes = MAX_RECEIPT_ENTRY_BYTES
                        .saturating_add(conversation.source_path.as_os_str().len())
                        .saturating_add(key.as_ref().map_or(0, String::capacity));
                    if key.is_none()
                        || ledger.completions.len() >= MAX_RECEIPT_ENTRIES
                        || ledger.completion_bytes.saturating_add(bytes) > MAX_RECEIPT_BYTES
                    {
                        ledger.unstable_sources = true;
                        filtered.set(true);
                        active_filter.defer_source(&conversation.source_path);
                        return Ok(());
                    }
                    let value =
                        source_prefix_ledger_observation(&source, &producer_contract, false)?
                            .context("prefix delivery lacks its typed proof")?;
                    let mut observation = ReceiptBuffer::default();
                    serde_json::to_writer(&mut observation, &value)?;
                    let entry = SourceIngestLedgerEntry {
                        key: key.context("prefix delivery lacks its ledger key")?,
                        observation: String::from_utf8(observation.0)
                            .expect("JSON serialization produces UTF-8"),
                    };
                    ledger.completion_bytes += bytes;
                    ledger.completions.insert(
                        conversation.source_path.clone(),
                        Completion {
                            remaining: 0,
                            entry,
                            partial: true,
                            certified: false,
                            can_publish_receipt: false,
                            history_unchecked:
                                crate::connectors::codex::stable_prefix::history_unchecked(
                                    &source.source_path,
                                ),
                            owed_captures: Vec::new(),
                            budget_bytes: bytes,
                        },
                    );
                }
                if !deliver(conversation)? {
                    filtered.set(true);
                }
                Ok(())
            },
        );
        if let Some(previous) = current_source.borrow_mut().take()
            && super::watch_source_stability::observed_source_changed(
                &previous,
                &[],
                primary_before.borrow().as_ref(),
                parent_before.borrow().as_ref(),
                &dependencies.files,
            )
        {
            ledger.borrow_mut().unstable_sources = true;
        }
        if let Some(progress) = progress {
            progress.check_stop()?;
        }
        {
            let mut ledger = ledger.borrow_mut();
            for (path, key) in rewritten_sources.into_inner() {
                if ledger.completions.contains_key(&path) {
                    continue;
                }
                // The parser refused this source because an earlier message
                // changed, and nothing of it was delivered. As for a source
                // refused before parsing, its saved proof stays as it is.
                if let Some(key) = key {
                    ledger.admitted_keys.remove(&key);
                    if let Some(value) = ledger.prefix_invalidations.remove(&key) {
                        ledger.invalidation_bytes = ledger
                            .invalidation_bytes
                            .saturating_sub(key.len() + value.len());
                    }
                }
                ledger.unstable_sources = true;
                active_filter.defer_source(&path);
            }
            let mut incomplete = false;
            for (path, completion) in &ledger.completions {
                if !completion.certified {
                    incomplete = true;
                    active_filter.defer_source(path);
                }
            }
            ledger.unstable_sources |= incomplete;
        }
        let result = terminal_admission_error.into_inner().map_or(result, Err);
        source_failures.into_inner().finish(result)
    }

    /// An earlier publication receipt must not survive another attempted
    /// mutation of that same source. Invalidate before the first transaction;
    /// a crash then leaves replay debt plus an unacknowledged source.
    pub(super) fn begin_publication(
        &self,
        storage: &FrankenStorage,
        debt: &WatchLexicalReplayDebt,
        progress: Option<&IndexingProgress>,
    ) -> Result<()> {
        #[cfg(test)]
        inject_watch_lexical_test_failure(WatchLexicalTestFault::DebtWrite)?;
        let (debt_key, debt_value) = debt.metadata()?;
        persist::with_ephemeral_writer(
            storage,
            false,
            "invalidating watch source receipts",
            |writer| {
                let mut tx = writer.raw().transaction()?;
                tx.execute_compat(
                    "INSERT OR IGNORE INTO meta(key, value) VALUES(?1, ?2)",
                    &[
                        ParamValue::from(debt_key.as_str()),
                        ParamValue::from(debt_value.as_str()),
                    ],
                )?;
                for key in &self.admitted_keys {
                    if let Some(progress) = progress {
                        progress.check_stop()?;
                    }
                    if let Some(observation) = self.prefix_invalidations.get(key) {
                        // Keep the last admitted overlap even when publication
                        // is invalidated. Deleting it would permit divergent
                        // bytes to reuse already occupied message indices.
                        tx.execute_compat(
                            "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                            &[
                                ParamValue::from(key.as_str()),
                                ParamValue::from(observation.as_str()),
                            ],
                        )?;
                    } else {
                        tx.execute_compat(
                            "DELETE FROM meta WHERE key = ?1",
                            &[ParamValue::from(key.as_str())],
                        )?;
                    }
                    if let Some(progress) = progress {
                        progress.tick_activity();
                    }
                }
                for completion in self.completions.values() {
                    if !completion.certified {
                        continue;
                    }
                    // The archive has yet to take the earlier messages of this
                    // source. Until it has, the saved receipt written above is
                    // the overlap to keep (`publish_batch` replaces it).
                    if completion.history_unchecked
                        && self
                            .prefix_invalidations
                            .contains_key(&completion.entry.key)
                    {
                        continue;
                    }
                    let Some(observation) =
                        invalidated_prefix_observation(&completion.entry.observation)?
                    else {
                        continue;
                    };
                    if let Some(progress) = progress {
                        progress.check_stop()?;
                    }
                    // The new prefix is a write-ahead overlap proof, not a
                    // publication receipt. Persist it with debt before the
                    // first canonical chunk, including first-ever admission.
                    tx.execute_compat(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                        &[
                            ParamValue::from(completion.entry.key.as_str()),
                            ParamValue::from(observation.as_str()),
                        ],
                    )?;
                    if let Some(progress) = progress {
                        progress.tick_activity();
                    }
                }
                if let Some(progress) = progress {
                    progress.check_stop()?;
                }
                tx.commit()?;
                Ok(())
            },
        )
    }

    pub(super) fn owe_capture(&mut self, owed: PendingCapture) {
        if let Some(completion) = self.completions.get_mut(&owed.source_path) {
            completion.owe_capture(owed);
        }
    }

    /// Settle a Hermes scan before its publication. Its stores were captured
    /// before they were read: the sessions themselves have no file to capture.
    /// A store that changed without changing a session delivers nothing, so
    /// no batch would write its record.
    pub(super) fn settle_hermes_stores(
        &mut self,
        storage: &FrankenStorage,
        data_dir: &Path,
        source_id: &str,
    ) -> Result<()> {
        let mut unchanged = Vec::new();
        for (database, completion) in &mut self.completions {
            for path in [
                database.clone(),
                crate::connectors::hermes::sidecar_path(database, "-wal"),
            ] {
                if let Some(owed) =
                    crate::raw_mirror::pending_capture(data_dir, "hermes", source_id, &path)
                {
                    completion.owe_capture(owed);
                }
            }
            if completion.certified && completion.remaining == 0 {
                unchanged.push(database.clone());
            }
        }
        for database in unchanged {
            let Some(completion) = self.completions.remove(&database) else {
                continue;
            };
            let entry = SourceIngestLedgerEntry {
                observation: completion.published_observation()?.into_owned(),
                key: completion.entry.key,
            };
            persist::with_ephemeral_writer(
                storage,
                false,
                "recording a changed Hermes store with no changed sessions",
                |writer| writer.record_filtered_source_completion(&entry),
            )?;
            // The publication of a sibling must not invalidate this record.
            self.admitted_keys.remove(&entry.key);
        }
        Ok(())
    }

    pub(super) fn publish_batch(
        &mut self,
        storage: &FrankenStorage,
        conversations: &[NormalizedConversation],
        completed_debts: &[&WatchLexicalReplayDebt],
    ) -> Result<()> {
        let mut ready = Vec::new();
        for conversation in conversations {
            if !self.may_publish_source(&conversation.source_path) {
                continue;
            }
            let source = self.completing_source(&conversation.source_path);
            if let Some(completion) = self.completions.get_mut(&source)
                && completion.certified
            {
                completion.remaining = completion.remaining.saturating_sub(1);
                if completion.remaining == 0 {
                    ready.push(source);
                }
            }
        }
        // A sibling's unresolved discovery cannot revoke this source's
        // successful publication. The canonical coverage census can discharge
        // root debt on a later all-reused scan, without forcing an already
        // committed source through parsing and lexical publication again.
        if ready.is_empty() && completed_debts.is_empty() {
            return Ok(());
        }
        let reconcile_sources = crate::storage::sqlite::source_prefix_reconciliation_authorized();
        persist::with_ephemeral_writer(
            storage,
            false,
            "acknowledging published watch sources",
            |writer| {
                let mut tx = writer.raw().transaction()?;
                let mut reconciled_prefix_targets = Vec::new();
                for path in &ready {
                    let Some(completion) = self.completions.get(path) else {
                        continue;
                    };
                    if reconcile_sources
                        && !completion.partial
                        && let Some(target) =
                            ReconciledPrefixSiblingTarget::from_entry(&completion.entry)?
                    {
                        reconciled_prefix_targets.push(target);
                    }
                    if !completion.can_publish_receipt {
                        // Keep the invalidated write-ahead overlap proof. It
                        // protects a later parse after a crash or source growth
                        // but cannot authorize source reuse under this policy.
                        // A source whose history only the archive could check
                        // gets its proof now that the archive has taken it.
                        if completion.history_unchecked
                            && let Some(observation) =
                                invalidated_prefix_observation(&completion.entry.observation)?
                        {
                            tx.execute_compat(
                                "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                                &[
                                    ParamValue::from(completion.entry.key.as_str()),
                                    ParamValue::from(observation.as_str()),
                                ],
                            )?;
                        }
                        continue;
                    }
                    let observation = completion.published_observation()?;
                    tx.execute_compat(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                        &[
                            ParamValue::from(completion.entry.key.as_str()),
                            ParamValue::from(&*observation),
                        ],
                    )?;
                }
                if !reconciled_prefix_targets.is_empty() {
                    sync_reconciled_sibling_prefix_entries_in_tx(
                        &mut tx,
                        &reconciled_prefix_targets,
                    )?;
                }
                // The last receipt and its covered debt disappear together.
                // Otherwise a crash between them leaves an all-reused scan
                // with no batch capable of completing the pending recovery.
                for debt in completed_debts {
                    #[cfg(test)]
                    inject_watch_lexical_test_failure(WatchLexicalTestFault::DebtClear)?;
                    let (key, value) = debt.metadata()?;
                    tx.execute_compat(
                        "DELETE FROM meta WHERE key = ?1 AND value = ?2",
                        &[ParamValue::from(key), ParamValue::from(value)],
                    )?;
                }
                tx.commit()?;
                Ok(())
            },
        )?;
        for path in ready {
            self.completions.remove(&path);
        }
        Ok(())
    }
}

fn observation_has_watch_publication(observation: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(observation)
        .ok()
        .is_some_and(|value| value["watch_published"].as_bool() == Some(true))
}

/// GH #616: Lazy lookup of prior prefix receipts persisted under a sibling
/// scan-context ledger key (for example ordinary `cass index` vs `--watch-once`).
/// Used strictly to enforce prefix-continuity admission on cache misses; never
/// authorizes source reuse across distinct scan contexts.
struct SiblingPrefixEntry {
    key: String,
    committed_bytes: u64,
    observation: String,
    source_path: PathBuf,
}

struct SiblingPrefixIndex {
    by_raw: HashMap<(&'static str, PathBuf, bool), SiblingPrefixEntry>,
    by_canonical: HashMap<(&'static str, PathBuf, bool), SiblingPrefixEntry>,
}

impl SiblingPrefixIndex {
    fn from_saved(saved: &HashMap<String, String>) -> Self {
        let mut by_raw: HashMap<(&'static str, PathBuf, bool), SiblingPrefixEntry> = HashMap::new();
        let mut by_canonical: HashMap<(&'static str, PathBuf, bool), SiblingPrefixEntry> =
            HashMap::new();
        for (key, value) in saved {
            if !key.starts_with("source_ingest_v1:") {
                continue;
            }
            let Ok(json) = serde_json::from_str::<serde_json::Value>(value) else {
                continue;
            };
            let Ok(Some(receipt)) = crate::connectors::codex::observation_receipt(&json) else {
                continue;
            };
            let is_remote = json["source_origin_remote"].as_bool().unwrap_or(false);
            let slug = receipt.provider.slug();
            let raw_key = (slug, receipt.source_path.clone(), is_remote);
            let should_replace = |existing: Option<&SiblingPrefixEntry>| {
                existing.is_none_or(|prev| {
                    (receipt.committed_bytes, key.as_str())
                        > (prev.committed_bytes, prev.key.as_str())
                })
            };
            if should_replace(by_raw.get(&raw_key)) {
                by_raw.insert(
                    raw_key,
                    SiblingPrefixEntry {
                        key: key.clone(),
                        committed_bytes: receipt.committed_bytes,
                        observation: value.clone(),
                        source_path: receipt.source_path.clone(),
                    },
                );
            }
            if let Ok(canonical) = dunce::canonicalize(&receipt.source_path) {
                let canon_key = (slug, canonical, is_remote);
                if should_replace(by_canonical.get(&canon_key)) {
                    by_canonical.insert(
                        canon_key,
                        SiblingPrefixEntry {
                            key: key.clone(),
                            committed_bytes: receipt.committed_bytes,
                            observation: value.clone(),
                            source_path: receipt.source_path,
                        },
                    );
                }
            }
        }
        Self {
            by_raw,
            by_canonical,
        }
    }

    fn lookup(
        &self,
        provider: crate::connectors::codex::StablePrefixProvider,
        source_path: &Path,
        is_remote: bool,
    ) -> Option<String> {
        let slug = provider.slug();
        let entry = self
            .by_raw
            .get(&(slug, source_path.to_path_buf(), is_remote))
            .or_else(|| {
                let canonical = dunce::canonicalize(source_path).ok()?;
                self.by_canonical.get(&(slug, canonical, is_remote))
            })?;
        if entry.source_path == source_path {
            return Some(entry.observation.clone());
        }
        let mut json: serde_json::Value = serde_json::from_str(&entry.observation).ok()?;
        let receipt_obj = json
            .get_mut(provider.observation_key())
            .and_then(serde_json::Value::as_object_mut)?;
        receipt_obj.insert(
            "source_path".to_string(),
            serde_json::to_value(source_path).ok()?,
        );
        serde_json::to_string(&json).ok()
    }
}

#[cfg(test)]
mod canonical_refusal_tests {
    use super::*;

    fn completion(key: &str, remaining: usize) -> Completion {
        Completion {
            remaining,
            entry: SourceIngestLedgerEntry {
                key: key.to_owned(),
                observation: "{\"watch_published\":true}".to_owned(),
            },
            partial: false,
            certified: true,
            can_publish_receipt: true,
            history_unchecked: false,
            owed_captures: Vec::new(),
            budget_bytes: 0,
        }
    }

    fn packet(path: &Path) -> NormalizedConversation {
        NormalizedConversation {
            agent_slug: "codex".to_owned(),
            external_id: Some("alias-fixture".to_owned()),
            title: None,
            workspace: None,
            source_path: path.to_path_buf(),
            started_at: None,
            ended_at: None,
            metadata: serde_json::Value::Null,
            messages: Vec::new(),
        }
    }

    #[test]
    fn canonical_refusal_shared_key_aliases_cannot_publish_or_consume_remaining_packets()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("archive.db"))?;
        let path = temp.path().join("rollout.jsonl");
        let alias = temp.path().join("alias.jsonl");
        let key = "source_ingest_v1:canonical-refusal-alias";
        let proof = "{\"watch_published\":false,\"publication_invalidated\":true}";
        storage.raw().execute_compat(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)",
            &[ParamValue::from(key), ParamValue::from(proof)],
        )?;
        let mut ledger = WatchSourceLedger::default();
        ledger.completions.insert(path.clone(), completion(key, 2));
        ledger.completions.insert(alias.clone(), completion(key, 1));
        ledger.defer_canonical_source(&path)?;
        assert!(!ledger.may_publish_source(&path));
        assert!(!ledger.may_publish_source(&alias));
        assert_eq!(ledger.completed_source_paths().count(), 0);
        let charged = ledger.canonical_refusal_bytes;
        ledger.defer_canonical_source(&path)?;
        assert_eq!(
            ledger.canonical_refusal_bytes, charged,
            "duplicate deferral is idempotent"
        );
        ledger.publish_batch(
            &storage,
            &[packet(&path), packet(&path), packet(&alias)],
            &[],
        )?;
        assert_eq!(ledger.completions[&path].remaining, 2);
        assert_eq!(ledger.completions[&alias].remaining, 1);
        assert_eq!(
            storage
                .source_ingest_ledger_entries()?
                .get(key)
                .map(String::as_str),
            Some(proof)
        );
        Ok(())
    }

    /// GH #593: omp shortens earlier messages in place, so the scan of such a
    /// rewritten session leaves them to the archive. Its saved receipt stays
    /// until the archive has taken the session; only then does the new one
    /// replace it.
    #[test]
    fn unchecked_history_keeps_the_saved_receipt_until_the_archive_takes_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("archive.db"))?;
        let path = temp.path().join("session.jsonl");
        let key = "source_ingest_v1:unchecked-history";
        let saved = "{\"omp_prefix\":{\"message_count\":2},\
                     \"watch_published\":false,\"publication_invalidated\":true}";
        storage.raw().execute_compat(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)",
            &[ParamValue::from(key), ParamValue::from(saved)],
        )?;
        let receipt = || -> Result<Option<String>> {
            Ok(storage.source_ingest_ledger_entries()?.remove(key))
        };
        let mut ledger = WatchSourceLedger::default();
        ledger.admitted_keys.insert(key.to_owned());
        ledger
            .prefix_invalidations
            .insert(key.to_owned(), saved.to_owned());
        let mut unchecked = completion(key, 1);
        unchecked.entry.observation = "{\"omp_prefix\":{\"message_count\":3}}".to_owned();
        unchecked.can_publish_receipt = false;
        unchecked.history_unchecked = true;
        ledger.completions.insert(path.clone(), unchecked);
        let root = ScanRoot::local(temp.path().to_path_buf());
        let debt = WatchLexicalReplayDebt::for_root(ConnectorKind::Omp, &root);
        ledger.begin_publication(&storage, &debt, None)?;
        assert_eq!(
            receipt()?.as_deref(),
            Some(saved),
            "the archive has not taken the session yet"
        );
        ledger.publish_batch(&storage, &[packet(&path)], &[])?;
        let published: serde_json::Value =
            serde_json::from_str(&receipt()?.context("the receipt is gone")?)?;
        assert_eq!(published["omp_prefix"]["message_count"], 3);
        assert_eq!(published["publication_invalidated"], true);
        assert_eq!(published["watch_published"], false);
        Ok(())
    }

    #[test]
    fn canonical_refusal_without_completion_stays_explicit_and_budget_failure_is_atomic()
    -> Result<()> {
        let path = PathBuf::from("/source/without-completion.jsonl");
        let mut ledger = WatchSourceLedger::default();
        assert!(ledger.may_publish_source(&path));
        ledger.defer_canonical_source(&path)?;
        assert!(
            !ledger.may_publish_source(&path),
            "missing completion must not restore authority"
        );
        ledger
            .completions
            .insert(path.clone(), completion("source_ingest_v1:late", 1));
        assert!(
            !ledger.may_publish_source(&path),
            "a later completion must not erase a refusal"
        );
        ledger.canonical_refusal_bytes = MAX_CANONICAL_REFUSAL_BYTES;
        let other = PathBuf::from("/source/over-budget.jsonl");
        let error = ledger.defer_canonical_source(&other).unwrap_err();
        assert!(error.to_string().contains("retention budget"));
        assert!(!ledger.canonical_refused_paths.contains(&other));
        assert!(ledger.canonical_refused_keys.is_empty());
        assert!(!ledger.may_publish_source(&path));
        assert!(ledger.has_canonical_refusals());
        Ok(())
    }
}

#[derive(Default)]
struct ReceiptBuffer(Vec<u8>);

impl std::io::Write for ReceiptBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let length = self.0.len().saturating_add(bytes.len());
        if length > MAX_RECEIPT_ENTRY_BYTES {
            return Err(std::io::Error::other(
                "watch receipt exceeds its memory budget",
            ));
        }
        if length > self.0.capacity() {
            self.0.reserve_exact(length - self.0.len());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn receipt_serialization_budget_does_not_retain_an_oversized_payload() {
        let mut buffer = ReceiptBuffer::default();
        buffer
            .write_all(&vec![b'x'; MAX_RECEIPT_ENTRY_BYTES - 1])
            .unwrap();
        buffer.write_all(b"y").unwrap();
        assert!(buffer.write_all(b"z").is_err());
        assert_eq!(buffer.0.len(), MAX_RECEIPT_ENTRY_BYTES);
        assert_eq!(buffer.0.capacity(), MAX_RECEIPT_ENTRY_BYTES);
    }

    #[test]
    fn receipt_budget_rejects_a_single_large_write_before_allocating() {
        let mut buffer = ReceiptBuffer::default();
        assert!(
            buffer
                .write_all(&vec![b'x'; MAX_RECEIPT_ENTRY_BYTES + 1])
                .is_err()
        );
        assert!(buffer.0.is_empty());
        assert_eq!(buffer.0.capacity(), 0);
    }
}
