//! Source-ingest dependency capabilities at the CASS connector boundary.
//!
//! The pinned FAD trait does not expose this contract. Keep it in the runtime
//! registration, rather than teaching the indexer a list of provider names.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) mod observation;

use super::ConnectorFactory;

/// Whether discovery of a new sibling can change a source's parsed result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SourceDependencyPolicy {
    /// Conservative default, including unknown and newly registered connectors.
    /// A newly appearing WAL, metadata file, or other optional sidecar matters.
    #[default]
    ObserveParentDirectory,
    /// Parsing reads only the primary source. Explicit dependencies, should a
    /// connector supply any, are still validated; only the implicit parent is
    /// omitted. This is an opt-in parser contract, not an inference from an
    /// empty `required_sidecars` list on one particular scan.
    SelfContained,
    /// Pi-family JSONL transcripts read only the selected file, while their
    /// SQLite stores can acquire a previously absent WAL. Keep the directory
    /// guard for every format other than the explicitly self-contained one.
    SelfContainedJsonl,
    /// SQLite stores whose parse reads only the database plus its named
    /// sidecars. The parent directory is irrelevant, but presence and absence
    /// of `-wal`, `-shm` and `-journal` must be recorded explicitly so a later
    /// sidecar appearance (or a vanished one) invalidates the receipt.
    SqliteBundle,
}

impl SourceDependencyPolicy {
    pub(crate) fn observes_parent_directory(self) -> bool {
        matches!(self, Self::ObserveParentDirectory | Self::SelfContainedJsonl)
    }

    pub(crate) fn observes_parent_directory_for_path(self, path: &Path) -> bool {
        self.observes_parent_directory()
            && !(self == Self::SelfContainedJsonl
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl")))
    }

    /// Capture explicit dependency evidence for paths that discovery does not
    /// list (notably absent SQLite sidecars). Unlike self-contained policies,
    /// these still need the discovery-time snapshot.
    pub(crate) fn requires_dependency_capture(self) -> bool {
        self.observes_parent_directory() || self == Self::SqliteBundle
    }

    /// Explicit files whose presence/absence is part of a source's parse
    /// contract, independent of whether the file currently exists.
    pub(crate) fn explicit_dependency_paths(self, source_path: &Path) -> Vec<PathBuf> {
        if self != Self::SqliteBundle {
            return Vec::new();
        }
        ["-wal", "-shm", "-journal"]
            .into_iter()
            .map(|suffix| {
                let mut path = source_path.as_os_str().to_os_string();
                path.push(suffix);
                PathBuf::from(path)
            })
            .collect()
    }
}

/// Dependencies declared by the registered source slug, for both receipt
/// construction and pre-scan capture. Unknown slugs return no extra paths.
pub(crate) fn dependency_paths_for(provider_slug: &str, source_path: &Path) -> Vec<PathBuf> {
    source_dependency_policy(provider_slug).explicit_dependency_paths(source_path)
}

/// Explicit opt-in owned by the concrete connector adapter.
pub(crate) trait SourceDependencyCapability {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy;

    /// Exclusions are applied to the entire source BEFORE its admission hook,
    /// never to messages or reconstruction inputs within an admitted source.
    /// This is independent of self-containment: a single-file container could
    /// still apply exclusions to only some of the sessions stored inside it.
    const WHOLE_SOURCE_EXCLUSIONS: bool = false;
}

// Both adapters delegate source boundaries to FAD's single-transcript readers.
// Revisit these declarations if either adapter starts consulting sibling files.
impl SourceDependencyCapability for super::claude_code::ClaudeCodeConnector {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy = SourceDependencyPolicy::SelfContained;
    // FAD rejects the session path before should_scan, then parses it whole.
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

impl SourceDependencyCapability for super::codex::CodexConnector {
    // Physical rollout sources remain self-contained. Opt-in SQLite recovery
    // supplies virtual per-thread sources without filesystem observations;
    // source_observations_after_scan cannot certify those for unchanged-file
    // reuse. Their reader instead validates both database/sidecar snapshots.
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy = SourceDependencyPolicy::SelfContained;
    // The CASS budget/exclusion adapter rejects the rollout before either
    // parser pass or the host hook. Archived rollouts use the same admission.
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

impl SourceDependencyCapability for super::pi_agent::PiAgentConnector {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy = SourceDependencyPolicy::SelfContainedJsonl;
    // pi_wire rejects the primary source path before its admission hook.
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

impl SourceDependencyCapability for super::omp::OmpConnector {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy = SourceDependencyPolicy::SelfContainedJsonl;
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

// Codebuff excludes the entire chat if either its transcript or consulted
// run-state path is excluded, before calling the host's admission predicate.
// The optional sidecar still affects reconstruction: keep parent observation.
impl SourceDependencyCapability for super::codebuff::CodebuffConnector {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy =
        SourceDependencyPolicy::ObserveParentDirectory;
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

// Hermes stores are SQLite databases plus fixed-name sidecars. Reading one
// never consults sibling stores or unrelated files, so reuse must not depend on
// the containing directory's mtime; instead the explicit `-wal`, `-shm` and
// `-journal` paths are observed, including when absent.
impl SourceDependencyCapability for super::hermes::HermesConnector {
    const SOURCE_DEPENDENCIES: SourceDependencyPolicy = SourceDependencyPolicy::SqliteBundle;
    // Exclusions are applied to the store and all of its sidecars before the
    // scanner opens or queries the database.
    const WHOLE_SOURCE_EXCLUSIONS: bool = true;
}

pub(crate) struct ConnectorRegistration {
    pub(crate) name: &'static str,
    pub(crate) source_slug: &'static str,
    pub(crate) factory: ConnectorFactory,
    pub(crate) source_dependencies: SourceDependencyPolicy,
    whole_source_exclusions: bool,
}

impl ConnectorRegistration {
    pub(crate) fn new(name: &'static str, factory: ConnectorFactory) -> Self {
        Self {
            name,
            source_slug: name,
            factory,
            source_dependencies: SourceDependencyPolicy::default(),
            whole_source_exclusions: false,
        }
    }

    pub(crate) fn with_source_capability<T: SourceDependencyCapability>(
        mut self,
        source_slug: &'static str,
    ) -> Self {
        self.source_slug = source_slug;
        self.source_dependencies = T::SOURCE_DEPENDENCIES;
        self.whole_source_exclusions = T::WHOLE_SOURCE_EXCLUSIONS;
        self
    }
}

#[derive(Clone, Copy, Default)]
struct SourceCapabilities {
    dependencies: SourceDependencyPolicy,
    whole_source_exclusions: bool,
}

/// Resolve source slugs from the same registrations that construct connectors.
/// Initialization happens once, not once per transcript on the reuse fast path.
fn source_capabilities(source_slug: &str) -> SourceCapabilities {
    static CAPABILITIES: OnceLock<HashMap<&'static str, SourceCapabilities>> = OnceLock::new();
    CAPABILITIES
        .get_or_init(|| {
            let mut policies = HashMap::new();
            for registration in super::get_connector_registrations() {
                let capabilities = SourceCapabilities {
                    dependencies: registration.source_dependencies,
                    whole_source_exclusions: registration.whole_source_exclusions,
                };
                policies.insert(registration.name, capabilities);
                policies.insert(registration.source_slug, capabilities);
            }
            policies
        })
        .get(source_slug)
        .copied()
        .unwrap_or_default()
}

pub(crate) fn source_dependency_policy(source_slug: &str) -> SourceDependencyPolicy {
    source_capabilities(source_slug).dependencies
}

/// An unrelated exclusion must not force every admitted transcript to reparse.
/// Require an explicit declaration from both the running registration and its
/// source identity. Unknown adapters cannot borrow a known provider's promise.
/// The indexer still withholds completion if its own prepare callback filters
/// any conversation; aggregate scan watermarks must also remain conservative.
pub(crate) fn can_reuse_with_path_exclusions(connector_name: &str, source_slug: &str) -> bool {
    source_capabilities(connector_name).whole_source_exclusions
        && source_capabilities(source_slug).whole_source_exclusions
}

#[cfg(test)]
mod tests {
    use super::*;

    /// f3grf: the raw mirror files a connector's sources under the slug its
    /// conversations carry, so a pre-parse capture and the parsed
    /// conversation's capture of the same file share one manifest.
    #[test]
    fn f3grf_archive_provider_slug_is_the_registration_source_slug() {
        assert_eq!(super::super::archive_provider_slug("claude"), "claude_code");
        assert_eq!(super::super::archive_provider_slug("codex"), "codex");
        assert_eq!(
            super::super::archive_provider_slug("future-connector"),
            "future-connector"
        );
    }

    #[test]
    fn gh512_capabilities_follow_the_runtime_registry_and_default_closed() {
        for slug in ["claude", "claude_code", "codex"] {
            assert_eq!(
                source_dependency_policy(slug),
                SourceDependencyPolicy::SelfContained
            );
        }
        for registration in super::super::get_connector_registrations() {
            if !matches!(
                registration.source_slug,
                "claude_code" | "codex" | "pi_agent" | "omp" | "hermes"
            ) {
                assert_eq!(
                    registration.source_dependencies,
                    SourceDependencyPolicy::ObserveParentDirectory
                );
            }
            if registration.source_slug == "hermes" {
                assert_eq!(
                    registration.source_dependencies,
                    SourceDependencyPolicy::SqliteBundle
                );
            }
            assert_eq!(
                source_dependency_policy(registration.source_slug),
                registration.source_dependencies
            );
        }
        assert_eq!(
            source_dependency_policy("future-connector"),
            SourceDependencyPolicy::ObserveParentDirectory
        );
    }

    #[test]
    fn gh574_pi_family_jsonl_reuses_siblings_but_sqlite_keeps_directory_guard() {
        for slug in ["pi_agent", "omp"] {
            let policy = source_dependency_policy(slug);
            assert_eq!(policy, SourceDependencyPolicy::SelfContainedJsonl);
            assert!(policy.observes_parent_directory());
            for file in ["session.jsonl", "session.JSONL"] {
                assert!(!policy.observes_parent_directory_for_path(Path::new(file)));
            }
            for file in ["sessions.db", "sessions.sqlite", "unknown"] {
                assert!(policy.observes_parent_directory_for_path(Path::new(file)));
            }
        }
        assert!(
            source_dependency_policy("unknown")
                .observes_parent_directory_for_path(Path::new("session.jsonl"))
        );
    }

    #[test]
    fn gh512_whole_source_exclusions_require_explicit_runtime_capabilities() {
        for (registration, source) in [
            ("claude", "claude_code"),
            ("codex", "codex"),
            ("codebuff", "codebuff"),
            ("pi_agent", "pi_agent"),
            ("omp", "omp"),
            ("hermes", "hermes"),
        ] {
            assert!(can_reuse_with_path_exclusions(registration, source));
            assert!(!can_reuse_with_path_exclusions("unknown", source));
            assert!(!can_reuse_with_path_exclusions(registration, "unknown"));
        }
        for registration in super::super::get_connector_registrations() {
            assert_eq!(
                can_reuse_with_path_exclusions(registration.name, registration.source_slug),
                registration.whole_source_exclusions,
            );
            if !matches!(
                registration.source_slug,
                "claude_code" | "codex" | "codebuff" | "pi_agent" | "omp" | "hermes"
            ) {
                assert!(!registration.whole_source_exclusions);
            }
        }
    }

    #[test]
    fn hermes_sqlite_bundle_declares_explicit_sidecar_paths() {
        let policy = source_dependency_policy("hermes");
        assert_eq!(policy, SourceDependencyPolicy::SqliteBundle);
        assert!(!policy.observes_parent_directory());
        assert!(policy.requires_dependency_capture());
        assert_eq!(
            source_dependency_policy("unknown"),
            SourceDependencyPolicy::ObserveParentDirectory
        );
        assert_eq!(
            source_dependency_policy("unknown").explicit_dependency_paths(Path::new(
                "/stores/state.db"
            )),
            Vec::<PathBuf>::new()
        );
        let paths = dependency_paths_for("hermes", Path::new("/stores/state.db"));
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/stores/state.db-wal"),
                PathBuf::from("/stores/state.db-shm"),
                PathBuf::from("/stores/state.db-journal"),
            ]
        );
        assert!(dependency_paths_for("unknown", Path::new("/stores/state.db")).is_empty());
    }

    #[test]
    fn gh511_whole_chat_exclusions_do_not_make_codebuff_self_contained() {
        assert!(can_reuse_with_path_exclusions("codebuff", "codebuff"));
        assert_eq!(
            source_dependency_policy("codebuff"),
            SourceDependencyPolicy::ObserveParentDirectory
        );
        assert!(!can_reuse_with_path_exclusions("codebuff", "unknown"));
        assert!(!can_reuse_with_path_exclusions("unknown", "codebuff"));
    }

    #[test]
    fn gh512_self_containment_does_not_imply_whole_source_filtering() {
        struct PartiallyFilteredContainer;
        impl SourceDependencyCapability for PartiallyFilteredContainer {
            const SOURCE_DEPENDENCIES: SourceDependencyPolicy =
                SourceDependencyPolicy::SelfContained;
        }
        let factory = super::super::get_connector_factories()[0].1;
        let registration = ConnectorRegistration::new("fixture", factory)
            .with_source_capability::<PartiallyFilteredContainer>("fixture");
        assert_eq!(
            registration.source_dependencies,
            SourceDependencyPolicy::SelfContained
        );
        assert!(!registration.whole_source_exclusions);
    }
}
