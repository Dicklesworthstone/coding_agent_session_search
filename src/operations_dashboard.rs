//! Operations dashboard entry points: pure fixture projection plus explicit,
//! bounded live intake for repository state, caller-scoped search/capsule
//! summaries, and opt-in metadata-only privacy inventory. The underlying
//! workflow renderer remains isolated from provider I/O.

mod projection;
mod repository;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub use projection::{DashboardSectionState, SCHEMA_VERSION, UNDERLYING_JSON_SURFACES};

use crate::pages::redact::redact_swarm_text;
use crate::privacy_exposure::PrivacyInventoryScope;

const MAX_SCOPED_JSON_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CAPSULE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CAPSULE_FILES: usize = 64;

/// Caller-supplied scoped source for live dashboard observations.
#[derive(Debug, Clone, Default)]
pub enum ScopedSourceInput {
    /// Caller did not request or supply this provider (passive default).
    #[default]
    Unrequested,
    /// Caller explicitly reports that the provider could not be read.
    Unavailable { reason: String },
    /// Caller supplies an already-collected bounded robot JSON payload.
    Observed(Value),
    /// Read a single bounded JSON payload from a regular file (`O_NOFOLLOW`).
    FromJsonFile(PathBuf),
    /// Read bounded capsule manifest JSON files from a regular directory.
    FromDirectory(PathBuf),
}

/// Options controlling bounded, read-only live dashboard collection.
#[derive(Debug, Clone, Default)]
pub struct OperationsDashboardLiveOptions {
    /// Repository root to inspect (defaults to current working directory).
    pub repository_root: Option<PathBuf>,
    /// Optional scoped search summary (`results` / `hits` / `trust_assessments`).
    pub search_results: ScopedSourceInput,
    /// Optional scoped repro-capsule list, file, or directory.
    pub repro_capsules: ScopedSourceInput,
    /// Opt-in metadata-only privacy exposure inventory (passive policy-only when `None`).
    pub privacy_inventory: Option<PrivacyInventoryScope>,
}

/// Render supplied robot payloads without consulting the local machine.
#[must_use]
pub fn render_operations_dashboard_fixture(fixture_id: &str, source: Option<&Value>) -> Value {
    let dashboard = projection::render_operations_dashboard_fixture(fixture_id, source);
    attach_repository(
        dashboard,
        repository::project(source.and_then(|value| value.get("repository"))),
        None,
    )
}

/// Collect passive live policy plus repository-local Git index/ref state and
/// Beads metadata. Unrequested search/capsule/privacy-inventory providers remain
/// explicitly `unrequested` rather than placeholder empty arrays.
#[must_use]
pub fn render_operations_dashboard_live() -> Value {
    render_operations_dashboard_live_with_options(&OperationsDashboardLiveOptions::default())
}

/// Collect live dashboard observations according to explicit caller scope.
/// Every section's availability, count, and warning state is derived directly
/// from per-source outcomes with no fixed placeholder subtraction.
#[must_use]
pub fn render_operations_dashboard_live_with_options(
    options: &OperationsDashboardLiveOptions,
) -> Value {
    let mut source = json!({
        "guide": crate::guide_planner::render_guide_catalog("live", "live"),
        "workflow_macros": crate::workflow_macros::render_workflow_macros_live(),
        "resource_plan": crate::resource_plan::render_resource_plan_live(None),
    });
    let mut states = BTreeMap::from([
        ("guide", DashboardSectionState::StaticPolicy),
        ("workflow_macros", DashboardSectionState::StaticPolicy),
        ("resource_plan", DashboardSectionState::StaticPolicy),
    ]);

    let (privacy_payload, privacy_state) = match &options.privacy_inventory {
        Some(scope) => {
            let payload =
                crate::privacy_exposure::render_privacy_exposure_live_with_inventory(scope);
            let state = match payload.pointer("/summary/coverage").and_then(Value::as_str) {
                Some("observed" | "limited") => DashboardSectionState::Observed,
                Some("observed-empty") => DashboardSectionState::ObservedEmpty,
                Some("denied") => DashboardSectionState::Unavailable {
                    reason: "privacy-inventory-access-denied".to_string(),
                },
                _ => DashboardSectionState::StaticPolicy,
            };
            (payload, state)
        }
        None => (
            crate::privacy_exposure::render_privacy_exposure_live(),
            DashboardSectionState::StaticPolicy,
        ),
    };
    source["privacy_exposure"] = privacy_payload;
    states.insert("privacy_exposure", privacy_state);

    let (search_payload, search_state) = resolve_search_input(&options.search_results);
    if let Some(payload) = search_payload {
        source["search_results"] = payload;
    }
    states.insert("search_results", search_state);

    let (capsules_payload, capsules_state) = resolve_capsules_input(&options.repro_capsules);
    if let Some(payload) = capsules_payload {
        source["repro_capsules"] = payload;
    }
    states.insert("repro_capsules", capsules_state);

    let repo_source = match options.repository_root.clone().map_or_else(
        || std::env::current_dir().map_err(|_| "current-directory-unavailable"),
        Ok,
    ) {
        Ok(root) => repository::collect(&root),
        Err(kind) => json!({
            "git": {"status": "unavailable", "error_kind": kind},
            "beads": {"status": "unavailable", "error_kind": kind}
        }),
    };
    let repo_card = repository::project(Some(&repo_source));
    let repo_state = classify_repository_state(repo_card.as_ref());
    states.insert("repository", repo_state);

    let mut dashboard =
        projection::render_operations_dashboard_from_observations("live", "live", &source, &states);
    if let Some(contract) = repo_source.get("collection_contract") {
        dashboard["_meta"]["repository_collection"] = contract.clone();
    }
    attach_repository(dashboard, repo_card, Some(&states))
}

fn classify_repository_state(repository: Option<&Value>) -> DashboardSectionState {
    let Some(repo) = repository else {
        return DashboardSectionState::Unavailable {
            reason: "repository-not-collected".to_string(),
        };
    };
    let git_status = repo
        .pointer("/git/provider/status")
        .or_else(|| repo.pointer("/git/status"))
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    let beads_status = repo
        .pointer("/beads/provider/status")
        .or_else(|| repo.pointer("/beads/status"))
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    if git_status == "unavailable" && beads_status == "unavailable" {
        return DashboardSectionState::Unavailable {
            reason: "repository-sources-unavailable".to_string(),
        };
    }
    let staged = repo
        .pointer("/git/staged_changes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let merge = repo
        .pointer("/git/merge_in_progress")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let candidates = repo
        .pointer("/beads/locally_unblocked_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !staged && !merge && candidates == 0 && beads_status != "unavailable" {
        DashboardSectionState::ObservedEmpty
    } else {
        DashboardSectionState::Observed
    }
}

fn resolve_search_input(input: &ScopedSourceInput) -> (Option<Value>, DashboardSectionState) {
    match input {
        ScopedSourceInput::Unrequested => (None, DashboardSectionState::Unrequested),
        ScopedSourceInput::Unavailable { reason } => (
            None,
            DashboardSectionState::Unavailable {
                reason: redact_swarm_text(reason),
            },
        ),
        ScopedSourceInput::Observed(value) => classify_search_value(value.clone()),
        ScopedSourceInput::FromJsonFile(path) => {
            match read_bounded_json_file(path, MAX_SCOPED_JSON_BYTES) {
                Ok(value) => classify_search_value(value),
                Err(reason) => (None, DashboardSectionState::Unavailable { reason }),
            }
        }
        ScopedSourceInput::FromDirectory(_) => (
            None,
            DashboardSectionState::Unavailable {
                reason: "search-results-requires-json-file".to_string(),
            },
        ),
    }
}

fn classify_search_value(value: Value) -> (Option<Value>, DashboardSectionState) {
    let has_results = value
        .get("results")
        .or_else(|| value.get("hits"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let has_trust = value
        .get("trust_assessments")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let valid_container = value.is_object()
        && (value.get("results").is_some()
            || value.get("hits").is_some()
            || value.get("trust_assessments").is_some());
    if !valid_container {
        return (
            None,
            DashboardSectionState::Unavailable {
                reason: "search-results-invalid-shape".to_string(),
            },
        );
    }
    let state = if has_results || has_trust {
        DashboardSectionState::Observed
    } else {
        DashboardSectionState::ObservedEmpty
    };
    (Some(value), state)
}

fn resolve_capsules_input(input: &ScopedSourceInput) -> (Option<Value>, DashboardSectionState) {
    match input {
        ScopedSourceInput::Unrequested => (None, DashboardSectionState::Unrequested),
        ScopedSourceInput::Unavailable { reason } => (
            None,
            DashboardSectionState::Unavailable {
                reason: redact_swarm_text(reason),
            },
        ),
        ScopedSourceInput::Observed(value) => classify_capsules_value(value.clone()),
        ScopedSourceInput::FromJsonFile(path) => {
            match read_bounded_json_file(path, MAX_CAPSULE_FILE_BYTES) {
                Ok(value) => {
                    if value.is_array() {
                        classify_capsules_value(value)
                    } else if value.pointer("/manifest/capsule_id").is_some() {
                        let local_ref = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(|name| format!("capsules/{name}"));
                        let wrapped = json!([{
                            "local_ref": local_ref,
                            "payload": value
                        }]);
                        classify_capsules_value(wrapped)
                    } else {
                        (
                            None,
                            DashboardSectionState::Unavailable {
                                reason: "repro-capsule-invalid-shape".to_string(),
                            },
                        )
                    }
                }
                Err(reason) => (None, DashboardSectionState::Unavailable { reason }),
            }
        }
        ScopedSourceInput::FromDirectory(dir) => read_capsules_directory(dir),
    }
}

fn classify_capsules_value(value: Value) -> (Option<Value>, DashboardSectionState) {
    let Some(items) = value.as_array() else {
        return (
            None,
            DashboardSectionState::Unavailable {
                reason: "repro-capsules-invalid-shape".to_string(),
            },
        );
    };
    let state = if items.is_empty() {
        DashboardSectionState::ObservedEmpty
    } else {
        DashboardSectionState::Observed
    };
    (Some(value), state)
}

fn read_capsules_directory(dir: &Path) -> (Option<Value>, DashboardSectionState) {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return (
                None,
                DashboardSectionState::Unavailable {
                    reason: "repro-capsules-access-denied".to_string(),
                },
            );
        }
        Err(_) => {
            return (
                None,
                DashboardSectionState::Unavailable {
                    reason: "repro-capsules-directory-unavailable".to_string(),
                },
            );
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return (
            None,
            DashboardSectionState::Unavailable {
                reason: "repro-capsules-unsafe-directory".to_string(),
            },
        );
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return (
                None,
                DashboardSectionState::Unavailable {
                    reason: "repro-capsules-access-denied".to_string(),
                },
            );
        }
        Err(_) => {
            return (
                None,
                DashboardSectionState::Unavailable {
                    reason: "repro-capsules-unreadable".to_string(),
                },
            );
        }
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            files.push(path);
        }
    }
    files.sort();
    let mut capsules = Vec::new();
    for path in files.into_iter().take(MAX_CAPSULE_FILES) {
        let Ok(payload) = read_bounded_json_file(&path, MAX_CAPSULE_FILE_BYTES) else {
            return (
                None,
                DashboardSectionState::Unavailable {
                    reason: "repro-capsule-file-unreadable".to_string(),
                },
            );
        };
        if payload.pointer("/manifest/capsule_id").is_some() {
            let local_ref = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| format!("capsules/{name}"));
            capsules.push(json!({
                "local_ref": local_ref,
                "payload": payload
            }));
        }
    }
    let state = if capsules.is_empty() {
        DashboardSectionState::ObservedEmpty
    } else {
        DashboardSectionState::Observed
    };
    (Some(Value::Array(capsules)), state)
}

fn read_bounded_json_file(path: &Path, max_bytes: u64) -> Result<Value, String> {
    let meta = fs::symlink_metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => "access-denied".to_string(),
        std::io::ErrorKind::NotFound => "source-not-found".to_string(),
        _ => "source-unreadable".to_string(),
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("unsafe-nonregular-source".to_string());
    }
    if meta.len() > max_bytes {
        return Err("source-exceeds-size-limit".to_string());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => "access-denied".to_string(),
        _ => "source-unreadable".to_string(),
    })?;
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "source-read-failed".to_string())?;
    if bytes.len() as u64 > max_bytes {
        return Err("source-exceeds-size-limit".to_string());
    }
    serde_json::from_slice(&bytes).map_err(|_| "source-invalid-json".to_string())
}

fn attach_repository(
    mut dashboard: Value,
    repository: Option<Value>,
    section_states: Option<&BTreeMap<&'static str, DashboardSectionState>>,
) -> Value {
    let Some(repository) = repository else {
        return dashboard;
    };
    let candidates = repository
        .pointer("/beads/locally_unblocked_count")
        .and_then(Value::as_u64);
    let is_warning = repository["status"] == "warning";
    let existing_warning = dashboard["status"] == "warning";
    let observations_complete = dashboard
        .pointer("/summary/observations_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    dashboard["status"] = json!(if is_warning || existing_warning {
        "warning"
    } else if observations_complete {
        "ok"
    } else {
        "partial"
    });
    if section_states.is_none() {
        dashboard["summary"]["available_section_count"] = json!(
            dashboard["summary"]["available_section_count"]
                .as_u64()
                .unwrap_or(0)
                + 1
        );
        dashboard["summary"]["observations_complete"] = json!(false);
    }
    dashboard["summary"]["empty"] = json!(false);
    dashboard["summary"]["repository_candidate_count"] = json!(candidates);
    if dashboard["summary"]["current_goal"].is_null() && !existing_warning {
        dashboard["summary"]["recommended_action"] = json!(if is_warning {
            "review-repository-and-task-warnings"
        } else if candidates.is_some_and(|count| count > 0) {
            "inspect-local-candidates-and-confirm-reservations"
        } else {
            "review-local-provider-coverage"
        });
    }
    dashboard["cards"]["repository"] = repository;
    dashboard
}

/// Render already-collected data only. The repository card is inserted at the
/// end of the existing offline template's main region; user data is escaped
/// before insertion and cannot supply the structural closing tag.
#[must_use]
pub fn render_operations_dashboard_html(dashboard: &Value) -> String {
    let html = projection::render_operations_dashboard_html(dashboard);
    let Some(card) = dashboard.pointer("/cards/repository") else {
        return html;
    };
    let mut additional = repository::html(card);
    let mut uncollected = Vec::new();
    if let Some(unavailable) = dashboard
        .pointer("/_meta/unavailable_sections")
        .and_then(Value::as_array)
    {
        for name in unavailable.iter().filter_map(Value::as_str).take(16) {
            let clean = redact_swarm_text(name).chars().take(80).collect::<String>();
            let reason = dashboard
                .pointer(&format!("/_meta/section_states/{name}/reason"))
                .and_then(Value::as_str)
                .map(|r| {
                    format!(
                        " ({})",
                        redact_swarm_text(r).chars().take(80).collect::<String>()
                    )
                })
                .unwrap_or_default();
            uncollected.push(format!("{clean}: unavailable{reason}"));
        }
    }
    if let Some(unrequested) = dashboard
        .pointer("/_meta/unrequested_sections")
        .and_then(Value::as_array)
    {
        for name in unrequested.iter().filter_map(Value::as_str).take(16) {
            let clean = redact_swarm_text(name).chars().take(80).collect::<String>();
            uncollected.push(format!("{clean}: unrequested"));
        }
    }
    if !uncollected.is_empty() {
        let names = uncollected
            .iter()
            .map(|item| html_escape(item))
            .collect::<Vec<_>>()
            .join(", ");
        additional.push_str(&format!("<section class=\"card\"><h2>Uncollected sources</h2><p class=\"muted\">{names}. Empty cards are not proof that these sources contain no records.</p></section>"));
    }
    html.replacen("</main>", &format!("{additional}\n</main>"), 1)
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository_fixture() -> Value {
        json!({
            "git": {"status": "partial", "payload": {"staged_changes": true, "detached_head": false, "merge_in_progress": false}},
            "beads": {"status": "ok", "payload": {
                "complete": true, "counts": {"open": 2}, "locally_unblocked_count": 2,
                "candidate_tasks": [{"id": "task-1", "title": "Implement native search", "priority": 0, "status": "open", "readiness": "locally-unblocked"}]
            }}
        })
    }

    #[test]
    fn existing_fixture_contracts_are_unchanged_without_repository_input() {
        for source in [
            json!({}),
            json!({"guide": {"intent": {"raw": "fix-ci"}}}),
            json!({"next_proof_command": "cass health --json"}),
        ] {
            let expected = projection::render_operations_dashboard_fixture("same", Some(&source));
            let actual = render_operations_dashboard_fixture("same", Some(&source));
            assert_eq!(actual, expected);
            assert_eq!(
                render_operations_dashboard_html(&actual),
                projection::render_operations_dashboard_html(&expected)
            );
        }
    }

    #[test]
    fn repository_only_input_is_visible_but_never_claims_complete_coordination() {
        let source = json!({"repository": repository_fixture()});
        let dashboard = render_operations_dashboard_fixture("repository", Some(&source));
        assert_eq!(dashboard["status"], "partial");
        assert_eq!(dashboard["summary"]["empty"], false);
        assert_eq!(dashboard["summary"]["repository_candidate_count"], 2);
        assert_eq!(
            dashboard["summary"]["recommended_action"],
            "inspect-local-candidates-and-confirm-reservations"
        );
        assert_eq!(
            dashboard["cards"]["repository"]["coordination_verified"],
            false
        );
        let html = render_operations_dashboard_html(&dashboard);
        assert_eq!(html.matches("Repository and task cockpit").count(), 1);
        assert!(html.find("task-1").unwrap() < html.find("</main>").unwrap());
        assert_eq!(html.matches("</main>").count(), 1);
        assert!(!html.contains("<script"));
    }

    #[test]
    fn uncollected_sources_remain_explicit_in_the_offline_html() {
        let mut dashboard = render_operations_dashboard_fixture(
            "repository",
            Some(&json!({"repository": repository_fixture()})),
        );
        dashboard["_meta"]["unavailable_sections"] = json!(["repro_capsules", "search_results"]);
        let html = render_operations_dashboard_html(&dashboard);
        assert!(html.contains("Uncollected sources"));
        assert!(html.contains("Empty cards are not proof"));
    }

    #[test]
    fn merge_warning_cannot_be_overridden_by_locally_unblocked_tasks() {
        let mut source = repository_fixture();
        source["git"]["payload"]["merge_in_progress"] = json!(true);
        let dashboard =
            render_operations_dashboard_fixture("merge", Some(&json!({"repository": source})));
        assert_eq!(dashboard["status"], "warning");
        assert_eq!(
            dashboard["summary"]["recommended_action"],
            "review-repository-and-task-warnings"
        );
    }

    #[test]
    fn active_guided_goal_keeps_its_original_recommendation() {
        let source = json!({"repository": repository_fixture(), "current_goal": "recover safely", "guide": {"recommended_action": "preserve-archive-first"}});
        let dashboard = render_operations_dashboard_fixture("goal", Some(&source));
        assert_eq!(
            dashboard["summary"]["recommended_action"],
            "preserve-archive-first"
        );
    }

    #[test]
    fn scoped_live_dashboard_matches_json_html_with_trust_warning_and_redacted_capsule() {
        let dir = tempfile::tempdir().unwrap();
        let search_path = dir.path().join("search.json");
        let capsules_dir = dir.path().join("capsules");
        fs::create_dir_all(&capsules_dir).unwrap();
        let secret = ["sk-ant-", "api03-", "CAPSULE_SECRET_TOKEN"].concat();

        fs::write(
            &search_path,
            serde_json::to_vec(&json!({
                "results": [{
                    "trust": {
                        "trust_tier": "stale",
                        "confidence": "medium",
                        "stale_reason": format!("index behind /home/alice/repo {secret}"),
                        "recommended_followup": "cass index --json",
                        "provenance_refs": ["run:101"]
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            capsules_dir.join("cap-01.json"),
            serde_json::to_vec(&json!({
                "status": "ok",
                "manifest": {
                    "capsule_id": "capsule-blake3:deadbeef",
                    "incident_kind": "search-drift"
                },
                "rerun": {
                    "targets_live_data": false,
                    "command_template": "cass swarm repro-capsule --json --fixture cap.json"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let dashboard =
            render_operations_dashboard_live_with_options(&OperationsDashboardLiveOptions {
                repository_root: Some(dir.path().to_path_buf()),
                search_results: ScopedSourceInput::FromJsonFile(search_path),
                repro_capsules: ScopedSourceInput::FromDirectory(capsules_dir),
                privacy_inventory: None,
            });

        assert_eq!(dashboard["status"], "warning");
        assert_eq!(dashboard["summary"]["trust_warning_count"], 1);
        assert_eq!(dashboard["summary"]["repro_capsule_count"], 1);
        assert_eq!(
            dashboard["_meta"]["section_states"]["search_results"]["state"],
            "observed"
        );
        assert_eq!(
            dashboard["_meta"]["section_states"]["repro_capsules"]["state"],
            "observed"
        );
        assert_eq!(
            dashboard["_meta"]["section_states"]["privacy_exposure"]["state"],
            "static-policy"
        );
        assert_eq!(dashboard["summary"]["unrequested_section_count"], 0);
        // guide, workflow_macros, resource_plan, privacy_exposure, search_results, repro_capsules = 6
        // (repository dir has no .git/.beads -> git & beads unavailable -> unavailable)
        assert_eq!(dashboard["summary"]["available_section_count"], 6);
        assert_eq!(dashboard["summary"]["observed_section_count"], 2);
        assert_eq!(dashboard["summary"]["unavailable_section_count"], 1);
        assert_eq!(
            dashboard["_meta"]["unavailable_sections"],
            json!(["repository"])
        );

        let serialized = serde_json::to_string(&dashboard).unwrap();
        assert!(!serialized.contains("CAPSULE_SECRET_TOKEN"));
        assert!(!serialized.contains("/home/alice/repo"));

        let html = render_operations_dashboard_html(&dashboard);
        assert!(html.contains("capsule-blake3:deadbeef"));
        assert!(html.contains("stale"));
        assert!(!html.contains("CAPSULE_SECRET_TOKEN"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn provider_omission_denial_and_observed_empty_recompute_totals_without_fixed_subtraction() {
        let dir = tempfile::tempdir().unwrap();
        let empty_capsules = dir.path().join("empty-capsules");
        fs::create_dir_all(&empty_capsules).unwrap();

        // 1. Default passive live options: search & capsules are unrequested, not unavailable or placeholder-available.
        let passive =
            render_operations_dashboard_live_with_options(&OperationsDashboardLiveOptions {
                repository_root: Some(dir.path().to_path_buf()),
                ..OperationsDashboardLiveOptions::default()
            });
        assert_eq!(
            passive["_meta"]["section_states"]["search_results"]["state"],
            "unrequested"
        );
        assert_eq!(
            passive["_meta"]["section_states"]["repro_capsules"]["state"],
            "unrequested"
        );
        assert_eq!(
            passive["_meta"]["unrequested_sections"],
            json!(["repro_capsules", "search_results"])
        );
        assert_eq!(passive["summary"]["available_section_count"], 4);
        assert_eq!(passive["summary"]["unrequested_section_count"], 2);
        assert_eq!(passive["summary"]["observations_complete"], false);

        // 2. Observed empty search + observed empty capsules + denied privacy inventory.
        let denied =
            render_operations_dashboard_live_with_options(&OperationsDashboardLiveOptions {
                repository_root: Some(dir.path().to_path_buf()),
                search_results: ScopedSourceInput::Observed(json!({"results": []})),
                repro_capsules: ScopedSourceInput::FromDirectory(empty_capsules),
                privacy_inventory: None,
            });
        assert_eq!(
            denied["_meta"]["section_states"]["search_results"]["state"],
            "observed-empty"
        );
        assert_eq!(
            denied["_meta"]["section_states"]["repro_capsules"]["state"],
            "observed-empty"
        );
        assert_eq!(denied["summary"]["available_section_count"], 6);
        assert_eq!(denied["summary"]["observed_section_count"], 2);
        assert_eq!(denied["summary"]["trust_warning_count"], 0);
        assert_eq!(denied["summary"]["repro_capsule_count"], 0);

        // 3. Explicit access denial on search & capsules.
        let unavailable =
            render_operations_dashboard_live_with_options(&OperationsDashboardLiveOptions {
                repository_root: Some(dir.path().to_path_buf()),
                search_results: ScopedSourceInput::Unavailable {
                    reason: "permission denied on /home/alice/archive".to_string(),
                },
                repro_capsules: ScopedSourceInput::FromDirectory(dir.path().join("missing-dir")),
                privacy_inventory: None,
            });
        assert_eq!(
            unavailable["_meta"]["section_states"]["search_results"]["state"],
            "unavailable"
        );
        assert_eq!(
            unavailable["_meta"]["section_states"]["repro_capsules"]["state"],
            "unavailable"
        );
        assert_eq!(unavailable["summary"]["available_section_count"], 4);
        assert_eq!(unavailable["summary"]["unavailable_section_count"], 3);
        let html = render_operations_dashboard_html(&unavailable);
        assert!(html.contains("Uncollected sources"));
        assert!(!html.contains("/home/alice/archive"));
    }

    #[test]
    fn live_dashboard_opt_in_privacy_inventory_keeps_default_passive_and_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("home/bob/.codex");
        let mirror = dir.path().join("home/bob/raw-mirror");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&mirror).unwrap();
        fs::write(profile.join("rollout.jsonl"), "secret=DO_NOT_CAPTURE").unwrap();
        fs::write(mirror.join("m1.json"), "{}").unwrap();

        let opts = OperationsDashboardLiveOptions {
            repository_root: Some(dir.path().to_path_buf()),
            search_results: ScopedSourceInput::Unrequested,
            repro_capsules: ScopedSourceInput::Unrequested,
            privacy_inventory: Some(PrivacyInventoryScope {
                profile_roots: vec![crate::privacy_exposure::PrivacyProfileRoot {
                    name: "codex".to_string(),
                    source_class: "local-agent-history".to_string(),
                    path: profile.clone(),
                    enabled: true,
                }],
                raw_mirror_dir: Some(mirror),
                raw_mirror_enabled: Some(true),
                excluded_agents: vec!["cursor".to_string()],
                ..PrivacyInventoryScope::default()
            }),
        };
        let dashboard = render_operations_dashboard_live_with_options(&opts);
        assert_eq!(
            dashboard["_meta"]["section_states"]["privacy_exposure"]["state"],
            "observed"
        );
        assert_eq!(dashboard["summary"]["observed_section_count"], 1);
        let serialized = serde_json::to_string(&dashboard).unwrap();
        assert!(!serialized.contains("DO_NOT_CAPTURE"));
        assert!(!serialized.contains(&profile.display().to_string()));
    }
}
