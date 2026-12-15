//! E2E tests for `cass sources` CLI commands.
//!
//! Tests the sources subcommands end-to-end:
//! - sources add (with --no-test to skip SSH)
//! - sources list
//! - sources remove
//! - sources doctor (limited without actual SSH)
//! - sources sync (dry-run only)
//!
//! Note: Tests that require actual SSH connectivity are marked #[ignore].

use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::storage::sqlite::FrankenStorage;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

mod util;
use util::e2e_log::{E2eCommandEnvironment, PhaseTracker};

fn tracker_for(test_name: &str) -> PhaseTracker {
    PhaseTracker::new("e2e_sources", test_name)
}

/// Helper: Create a sources.toml config file with given content.
fn create_sources_config(config_dir: &Path, toml_content: &str) {
    let config_file = config_dir.join("cass").join("sources.toml");
    fs::create_dir_all(config_file.parent().unwrap()).unwrap();
    fs::write(&config_file, toml_content).unwrap();
}

/// Helper: Read the sources.toml config file.
fn read_sources_config(config_dir: &Path) -> String {
    let config_file = config_dir.join("cass").join("sources.toml");
    fs::read_to_string(&config_file).unwrap_or_default()
}

#[test]
#[cfg(target_os = "linux")]
fn sources_setup_resume_retains_pending_sync_after_real_transport_failure() {
    use coding_agent_search::sources::probe::HostProbeResult;
    use coding_agent_search::sources::setup::SetupState;

    let tracker =
        tracker_for("sources_setup_resume_retains_pending_sync_after_real_transport_failure");
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let cache = root.path().join("cache");
    let home = root.path().join("home");
    let default_data = root.path().join("cass-data");
    let selected_data = root.path().join("selected-mirrors");
    let selected_db = root.path().join("selected-archive/custom.db");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&default_data).unwrap();
    fs::write(default_data.join("sentinel"), b"default archive untouched").unwrap();
    fs::create_dir_all(cache.join("cass")).unwrap();
    create_sources_config(
        &config,
        "[[sources]]\nname = 'retry-peer'\ntype = 'ssh'\nhost = 'retry-peer'\npaths = ['~/.codex/sessions']\n",
    );
    // Real OpenSSH takes a deterministic failing transport, without contacting
    // any external host or substituting a fake ssh/rsync executable.
    let ssh_config = root.path().join("ssh_config");
    fs::write(
        &ssh_config,
        "Host *\n  ProxyCommand false\n  BatchMode yes\n",
    )
    .unwrap();
    let mut probe = HostProbeResult::unreachable("retry-peer", "unused fixture error");
    probe.reachable = true;
    probe.error = None;
    let state = SetupState {
        discovery_complete: true,
        discovered_hosts: 1,
        discovered_host_names: vec!["retry-peer".into()],
        probing_complete: true,
        probed_hosts: vec![probe],
        selection_complete: true,
        selected_host_names: vec!["retry-peer".into()],
        installation_complete: true,
        indexing_complete: true,
        configuration_complete: true,
        ..Default::default()
    };
    let state_path = cache.join("cass/setup_state.json");
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let config_before = read_sources_config(&config);
    let env = tracker
        .command_environment()
        .with_home(&home)
        .with_var("XDG_CONFIG_HOME", &config)
        .with_var("XDG_CACHE_HOME", &cache)
        .with_var("XDG_DATA_HOME", root.path().join("data"))
        .with_var("CASS_DATA_DIR", &default_data)
        .with_var("CASS_SSH_CONFIG", &ssh_config);
    let args = [
        "sources",
        "setup",
        "--resume",
        "--non-interactive",
        "--skip-install",
        "--skip-index",
    ];
    let failed = env
        .cass_assert_command()
        .arg("--db")
        .arg(&selected_db)
        .args(args)
        .arg("--data-dir")
        .arg(&selected_data)
        .timeout(std::time::Duration::from_secs(30))
        .output()
        .unwrap();
    assert!(
        !failed.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("final sync failed"),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(selected_data.join("sync_index_pending.json").is_file());
    assert!(!default_data.join("sync_index_pending.json").exists());
    assert!(!default_data.join("sync-index.lock").exists());
    assert_eq!(
        fs::read(default_data.join("sentinel")).unwrap(),
        b"default archive untouched"
    );
    for _ in 0..2 {
        let resumed = env
            .cass_assert_command()
            .arg("--db")
            .arg(&selected_db)
            .args(args)
            .arg("--data-dir")
            .arg(&selected_data)
            .arg("--json")
            .timeout(std::time::Duration::from_secs(30))
            .output()
            .unwrap();
        assert!(
            resumed.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&resumed.stderr)
        );
        let result: Value = serde_json::from_slice(&resumed.stdout).unwrap();
        assert_eq!(result["sync"]["status"], "pending");
        let continuation = result["sync"]["command"].as_str().unwrap();
        assert!(continuation.contains(&selected_db.display().to_string()));
        assert!(continuation.contains(&selected_data.display().to_string()));
        assert!(continuation.contains("--db"));
        assert!(continuation.contains("--data-dir"));
        let retained: SetupState = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(retained.selected_host_names, ["retry-peer"]);
        assert!(retained.configuration_complete);
        assert!(!retained.sync_complete);
        assert_eq!(read_sources_config(&config), config_before);
    }
    tracker.complete();
}

fn read_optional_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn directory_member_label(kind: &str, name: &std::ffi::OsStr) -> String {
    format!("{kind}:{}", name.to_string_lossy())
}

fn directory_membership(path: &Path) -> std::io::Result<Vec<String>> {
    let mut members = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let kind = if file_type.is_dir() {
            "dir"
        } else if file_type.is_file() {
            "file"
        } else {
            "other"
        };
        members.push(directory_member_label(kind, &entry.file_name()));
    }
    members.sort();
    Ok(members)
}

fn cass_data_dir(data_root: &Path) -> std::path::PathBuf {
    data_root.join("coding-agent-search")
}

fn seed_archive_conversation(db_path: &Path, agent_slug: &str, marker: &str) {
    let storage = FrankenStorage::open(db_path).unwrap();
    let agent = Agent {
        id: None,
        slug: agent_slug.into(),
        name: agent_slug.into(),
        version: None,
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();
    let conversation = Conversation {
        id: None,
        agent_slug: agent_slug.into(),
        workspace: Some("/tmp/workspace".into()),
        external_id: Some(format!("{agent_slug}-{marker}")),
        title: Some(format!("{agent_slug} {marker}")),
        source_path: format!("/tmp/{agent_slug}-{marker}.jsonl").into(),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_100),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages: vec![
            Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: Some("user".into()),
                created_at: Some(1_700_000_000_010),
                content: format!("{agent_slug} {marker} user"),
                extra_json: serde_json::Value::Null,
                snippets: Vec::new(),
            },
            Message {
                id: None,
                idx: 1,
                role: MessageRole::Agent,
                author: Some("assistant".into()),
                created_at: Some(1_700_000_000_020),
                content: format!("{agent_slug} {marker} assistant"),
                extra_json: serde_json::Value::Null,
                snippets: Vec::new(),
            },
        ],
        source_id: "local".into(),
        origin_host: None,
    };
    storage
        .insert_conversation_tree(agent_id, None, &conversation)
        .unwrap();
}

fn isolated_agent_exclusion_command(
    tracker: &PhaseTracker,
    home: &Path,
    config: &Path,
    data: &Path,
) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::from_std(isolated_agent_exclusion_std_command(
        tracker, home, config, data,
    ));
    command.timeout(std::time::Duration::from_secs(90));
    command
}

fn isolated_agent_exclusion_std_command(
    tracker: &PhaseTracker,
    home: &Path,
    config: &Path,
    data: &Path,
) -> std::process::Command {
    let mut command = tracker.cass_std_command();
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", "")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("CASS_DATA_DIR", data)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("RAYON_NUM_THREADS", "2")
        .current_dir(home);
    if let Ok(system_root) = dotenvy::var("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    tracker.command_environment().apply_to_std(&mut command);
    command
}

fn agent_exclusion_archive_rows(data: &Path) -> Vec<(i64, String, String, i64, i64, String)> {
    agent_exclusion_archive_rows_at(&data.join("agent_search.db"))
}

fn agent_exclusion_archive_rows_at(db_path: &Path) -> Vec<(i64, String, String, i64, i64, String)> {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let rows = storage
        .raw()
        .query_map_collect(
            "SELECT c.id, a.slug, c.external_id, m.id, m.idx, m.content
             FROM conversations c JOIN agents a ON a.id = c.agent_id
             JOIN messages m ON m.conversation_id = c.id ORDER BY m.id",
            &[],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                    row.get_typed(5)?,
                ))
            },
        )
        .unwrap();
    storage.close_without_checkpoint().unwrap();
    rows
}

/// A stopped watch spool can contain sessions that never reached canonical
/// storage. Full recovery must ingest that tail and publish it before clearing
/// the exact database's debt; rebuilding only existing canonical rows cannot.
#[test]
#[cfg(target_os = "linux")]
fn full_opencode_scan_finishes_interrupted_watch_publication() {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::franken_sync::{Connection, params};
    use std::collections::BTreeMap;

    fn write_store(path: &Path, sessions: &[(&str, &str)]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let connection = Connection::open(path.to_string_lossy().as_ref()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS session_v2 (
                id TEXT PRIMARY KEY, title TEXT, directory TEXT, project_id TEXT,
                time_created INTEGER, time_updated INTEGER
             );
             CREATE TABLE IF NOT EXISTS session_message (
                id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
                data TEXT, time_created INTEGER
             );",
            )
            .unwrap();
        for (id, body) in sessions {
            connection.execute_compat(
                "INSERT INTO session_v2(id, title, directory, project_id, time_created, time_updated)
                 VALUES (?1, ?1, '/watch-recovery', 'gh578', ?2, ?2)",
                params![*id, 1_790_000_000_000_i64],
            ).unwrap();
            connection
                .execute_compat(
                    "INSERT INTO session_message(id, session_id, type, seq, data, time_created)
                 VALUES (?1, ?2, 'user', 0, ?3, ?4)",
                    params![
                        format!("message-{id}"),
                        *id,
                        serde_json::json!({"text": body}).to_string(),
                        1_790_000_000_000_i64
                    ],
                )
                .unwrap();
        }
    }

    fn debt(connector: &str, source_id: &str, path: &Path) -> (String, String) {
        let value = serde_json::json!({
            "connector": connector, "source_id": source_id, "path": path
        })
        .to_string();
        let key = format!(
            "watch_lexical_replay_v1:{}",
            blake3::hash(value.as_bytes()).to_hex()
        );
        (key, value)
    }

    fn save_debts(archive: &Path, records: &[(String, String)]) {
        let storage = FrankenStorage::open(archive).unwrap();
        for (key, value) in records {
            storage
                .raw()
                .execute_compat(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                    params![key.as_str(), value.as_str()],
                )
                .unwrap();
        }
        storage.close().unwrap();
    }

    fn read_debts(archive: &Path) -> BTreeMap<String, String> {
        let storage = FrankenStorage::open_readonly(archive).unwrap();
        let rows: Vec<(String, String)> = storage
            .raw()
            .query_map_collect(
                "SELECT key, value FROM meta
             WHERE key >= 'watch_lexical_replay_v1:' AND key < 'watch_lexical_replay_v1;'",
                &[],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .unwrap();
        storage.close_without_checkpoint().unwrap();
        rows.into_iter().collect()
    }

    let tracker = tracker_for("full_opencode_scan_finishes_interrupted_watch_publication");
    for streaming in ["1", "0"] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let config = temp.path().join("config");
        let data = temp.path().join("data");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config).unwrap();
        let archive = data.join("agent_search.db");
        let primary = home.join(".local/share/opencode/opencode.db");
        let secondary = home.join(".config/opencode/opencode.db");
        let empty = config.join("opencode/opencode.db");
        let failed = temp.path().join("failed.db");
        write_store(&primary, &[("baseline-578", "watchfullbaseline578")]);
        write_store(
            &secondary,
            &[
                ("baseline-578", "watchfullsuppressedcopy578"),
                ("secondary-578", "watchfullsecondary578"),
            ],
        );
        write_store(&empty, &[]);
        let alias = temp.path().join("primary-alias.db");
        std::os::unix::fs::symlink(&primary, &alias).unwrap();

        let command = || {
            let mut command = isolated_agent_exclusion_command(&tracker, &home, &config, &data);
            command.env("CASS_STREAMING_INDEX", streaming);
            // This higher-priority store must not be certified by a
            // successful native sibling. It is absent, and then unreadable,
            // below; an absent store is skipped like the read error FAD used
            // to swallow.
            command.env("OPENCODE_SQLITE_DB", &failed);
            command
        };
        let index = |arguments: &[&str]| {
            command().args(arguments).assert().success();
        };
        let hits = |term: &str| -> Vec<Value> {
            let output = command()
                .args([
                    "search",
                    term,
                    "--robot",
                    "--mode",
                    "lexical",
                    "--no-daemon",
                ])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            serde_json::from_slice::<Value>(&output).unwrap()["hits"]
                .as_array()
                .unwrap()
                .clone()
        };

        index(&["index", "--full", "--json"]);
        assert_eq!(hits("watchfullbaseline578").len(), 1);
        assert!(hits("watchfullsuppressedcopy578").is_empty());
        // This session predates the next incremental watermark, just like an
        // unconsumed historical tail of an interrupted watch callback.
        write_store(&primary, &[("unconsumed-578", "watchfullunconsumed578")]);
        let primary_debt = debt("oc", "local", &primary);
        let alias_debt = debt("OpenCode", "local", &alias);
        let records = vec![
            primary_debt.clone(),
            alias_debt.clone(),
            debt("oc", "local", &secondary),
            debt("oc", "local", &empty),
            debt("oc", "local", &failed),
            debt("oc", "local", primary.parent().unwrap()),
            debt("cx", "local", &primary),
            debt("oc", "different-origin", &primary),
            (
                "watch_lexical_replay_v1:unreadable".into(),
                "{incomplete".into(),
            ),
        ];
        save_debts(&archive, &records);
        let before = read_debts(&archive);

        index(&["index", "--full", "--force-rebuild", "--json"]);
        assert_eq!(
            read_debts(&archive),
            before,
            "canonical-only rebuild lacks source coverage"
        );
        assert!(hits("watchfullunconsumed578").is_empty());
        assert!(
            !agent_exclusion_archive_rows(&data)
                .iter()
                .any(|row| row.5.contains("watchfullunconsumed578"))
        );

        // Since FAD 224184d (pinned by e3455ac81, #590) an unreadable store's
        // error is no longer swallowed: the run fails (exit 9) after the
        // healthy stores are delivered. Their tail is indexed and published,
        // but the census is incomplete, so no debt is acknowledged, not even
        // the primary database's.
        fs::write(&failed, b"not a SQLite database\n").unwrap();
        let output = command()
            .args(["index", "--full", "--json", "--no-progress-events"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(9), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let opencode = report["indexing_stats"]["connectors"]
            .as_array()
            .expect("connector summaries")
            .iter()
            .find(|connector| connector["name"] == "opencode")
            .expect("OpenCode scan report");
        assert!(
            opencode["error"]
                .as_str()
                .expect("store read error")
                .contains(failed.to_string_lossy().as_ref()),
            "{opencode}"
        );
        assert_eq!(hits("watchfullunconsumed578").len(), 1);
        assert!(
            agent_exclusion_archive_rows(&data)
                .iter()
                .any(|row| row.5.contains("watchfullunconsumed578"))
        );
        assert_eq!(
            read_debts(&archive),
            before,
            "a store read failure leaves the full census incomplete"
        );

        // Once that store is readable (and empty, so it owns no session), a
        // full census proves the primary database.
        fs::remove_file(&failed).unwrap();
        write_store(&failed, &[]);
        index(&["index", "--full", "--json"]);
        assert_eq!(hits("watchfullunconsumed578").len(), 1);
        let mut expected = before;
        expected.remove(&primary_debt.0);
        expected.remove(&alias_debt.0);
        assert_eq!(
            read_debts(&archive),
            expected,
            "clear only the fully consumed and published exact store, preserving all other debt bytes"
        );

        // A verified unchanged full scan must also finish old publication
        // debt; no new canonical insert is required to authorize recovery.
        save_debts(&archive, std::slice::from_ref(&primary_debt));
        index(&["index", "--full", "--json"]);
        assert_eq!(read_debts(&archive), expected);

        // Filtering the first DB cannot promote the secondary database into
        // full coverage, even though it can emit a formerly suppressed ID.
        save_debts(&archive, std::slice::from_ref(&primary_debt));
        let excluded_before = read_debts(&archive);
        command()
            .env("CASS_EXCLUDE_PATHS", &primary)
            .args(["index", "--full", "--json"])
            .assert()
            .success();
        assert_eq!(read_debts(&archive), excluded_before);
    }
    tracker.complete();
}

// =============================================================================
// sources list tests
// =============================================================================

/// Discovery must use the operator's override, including quoted Include files.
#[test]
fn sources_discover_uses_private_ssh_config_override_and_includes() {
    let tracker = tracker_for("sources_discover_uses_private_ssh_config_override_and_includes");
    let root = tempfile::tempdir().unwrap().keep();
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let config = root.join("private-config");
    let included = root.join("fleet hosts.conf");
    fs::write(&config, format!("Include \"{}\"\n", included.display())).unwrap();
    fs::write(
        &included,
        "Host workstation laptop\n HostName example.invalid\n",
    )
    .unwrap();
    create_sources_config(
        &root.join("config"),
        "[[sources]]\nname = \"workstation\"\ntype = \"ssh\"\nhost = \"operator@different.invalid\"\npaths = [\"~/.codex/sessions\"]\n",
    );
    let output = tracker
        .cass_std_command()
        .args(["sources", "discover", "--json"])
        .env("HOME", &home)
        .env("CASS_SSH_CONFIG", &config)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let hosts = result["hosts"].as_array().expect("discovered host array");
    assert_eq!(hosts.len(), 2, "{result}");
    assert_eq!(hosts[0]["name"], "workstation");
    assert_eq!(hosts[1]["name"], "laptop");
    assert_eq!(hosts[0]["already_configured"], false);
    // A missing optional CLI must retain configured hosts and report fallback.
    // This uses a genuinely empty executable search path, not a fake tailscale.
    let fallback = tracker
        .cass_std_command()
        .args(["sources", "discover", "--tailscale", "--json"])
        .env("HOME", &home)
        .env("PATH", root.join("no-executables"))
        .env("CASS_SSH_CONFIG", &config)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(fallback.status.success());
    let fallback: Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(fallback["hosts"], result["hosts"]);
    assert!(
        fallback["discovery_warning"]
            .as_str()
            .unwrap()
            .contains("could not start")
    );
    create_sources_config(
        &root.join("config"),
        "[[sources]]\nname = \"my-archive\"\ntype = \"ssh\"\nhost = \"operator@example.invalid\"\npaths = [\"~/.codex/sessions\"]\n",
    );
    let skipped = tracker
        .cass_std_command()
        .args(["sources", "discover", "--skip-existing", "--json"])
        .env("HOME", &home)
        .env("CASS_SSH_CONFIG", &config)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(skipped.status.success());
    let skipped: Value = serde_json::from_slice(&skipped.stdout).unwrap();
    assert_eq!(skipped["status"], "all_existing");
    tracker.complete();
}

/// Real mirror ingestion must return one JSON document on success and lock refusal.
#[test]
fn sources_reingest_json_preserves_index_result_and_busy_exit() {
    use coding_agent_search::sources::sync::path_to_safe_dirname;
    use fs2::FileExt;

    let tracker = tracker_for("sources_reingest_json_preserves_index_result_and_busy_exit");
    let root = tempfile::tempdir().unwrap().keep();
    let home = root.join("home");
    let config = root.join("config");
    let data = root.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".env"), "").unwrap();
    let remote_path = "/synthetic/.codex/sessions";
    let mirror = data
        .join("remotes/workstation/mirror")
        .join(path_to_safe_dirname(remote_path));
    fs::create_dir_all(&mirror).unwrap();
    create_sources_config(
        &config,
        r#"
[[sources]]
name = "workstation"
type = "ssh"
host = "operator@workstation.invalid"
paths = ["/synthetic/.codex/sessions"]
sync_schedule = "manual"
"#,
    );
    fs::write(mirror.join("rollout-fleet.jsonl"), concat!(
        "{\"timestamp\":\"2026-09-01T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"fleet-json-contract\",\"cwd\":\"/synthetic/project\",\"cli_version\":\"0.42.0\"}}\n",
        "{\"timestamp\":\"2026-09-01T00:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"fleetjsoncontractmarker\"}]}}\n"
    )).unwrap();
    let command = || {
        let mut command = tracker.cass_std_command();
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", root.join("xdg"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728")
            .current_dir(&home);
        tracker.command_environment().apply_to_std(&mut command);
        command
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data.join("index-run.lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    let busy = command()
        .args(["sources", "reingest", "--from-mirror", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        busy.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&busy.stderr)
    );
    let refused: Value =
        serde_json::from_slice(&busy.stdout).expect("one JSON response on index refusal");
    assert_eq!(refused["status"], "index_failed");
    assert_eq!(refused["indexing"]["success"], false);
    assert_eq!(refused["indexing"]["code"], 7);
    assert!(
        refused["indexing"]["error"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(
        !data.join("agent_search.db").exists(),
        "a refused mirror preview must not create/open the archive for writing"
    );
    FileExt::unlock(&lock).unwrap();

    let ingested = command()
        .args(["sources", "reingest", "--from-mirror", "--json"])
        .output()
        .unwrap();
    assert!(
        ingested.status.success(),
        "{}",
        String::from_utf8_lossy(&ingested.stderr)
    );
    let result: Value =
        serde_json::from_slice(&ingested.stdout).expect("one JSON response after indexing");
    assert_eq!(result["status"], "complete");
    assert_eq!(result["indexing"]["success"], true);
    assert_eq!(result["indexing"]["messages"], 1);
    let found = command()
        .args([
            "search",
            "fleetjsoncontractmarker",
            "--robot",
            "--mode",
            "lexical",
            "--source",
            "workstation",
            "--no-maintenance",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert!(
        found.status.success(),
        "{}",
        String::from_utf8_lossy(&found.stderr)
    );
    let searched: Value = serde_json::from_slice(&found.stdout).unwrap();
    let hits = searched["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{searched}");
    assert_eq!(hits[0]["source_id"], "workstation");
    tracker.complete();
}

#[test]
fn sources_reingest_honors_selected_db_and_data_dir() {
    assert_sources_selected_archive(false, false);
}

#[test]
fn sources_reingest_honors_cass_db_path() {
    assert_sources_selected_archive(true, false);
}

#[test]
fn sources_reingest_honors_explicit_split_data_dir() {
    assert_sources_selected_archive(false, true);
}

/// Exercise the real CLI and archive, with the live default represented by a
/// separate sentinel. Search cannot repair a missed or misdirected ingest.
fn assert_sources_selected_archive(db_from_env: bool, split_data_dir: bool) {
    use coding_agent_search::sources::sync::path_to_safe_dirname;
    use fs2::FileExt;

    let case = if split_data_dir {
        "sources_reingest_honors_explicit_split_data_dir"
    } else if db_from_env {
        "sources_reingest_honors_cass_db_path"
    } else {
        "sources_reingest_honors_selected_db_and_data_dir"
    };
    let tracker = tracker_for(case);
    let root = tempfile::tempdir().unwrap().keep();
    let home = root.join("home");
    let config = root.join("config");
    let default_data = root.join("default-data");
    let archive_dir = root.join("selected-archive");
    let data_dir = if split_data_dir {
        root.join("selected-assets")
    } else {
        archive_dir.clone()
    };
    let db_path = archive_dir.join("custom.db");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&default_data).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(home.join(".env"), "").unwrap();
    create_sources_config(
        &config,
        r#"
[[sources]]
name = "workstation"
type = "ssh"
host = "operator@workstation.invalid"
paths = ["/synthetic/.codex/sessions"]
sync_schedule = "manual"
"#,
    );

    let mirror_path = |data: &Path| {
        data.join("remotes/workstation/mirror")
            .join(path_to_safe_dirname("/synthetic/.codex/sessions"))
            .join("rollout-selected.jsonl")
    };
    let seed_mirror = |path: &Path, marker: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let meta = serde_json::json!({
            "timestamp": "2026-09-01T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": marker,
                "cwd": "/synthetic/project",
                "cli_version": "0.42.0"
            }
        });
        let message = serde_json::json!({
            "timestamp": "2026-09-01T00:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": marker}]
            }
        });
        fs::write(path, format!("{meta}\n{message}\n")).unwrap();
    };
    let default_db = default_data.join("agent_search.db");
    seed_archive_conversation(&default_db, "codex", "defaultarchivesentinel");
    let default_rows = agent_exclusion_archive_rows_at(&default_db);
    let default_mirror = mirror_path(&default_data);
    seed_mirror(&default_mirror, "defaultmirroruntouched");
    seed_mirror(&mirror_path(&data_dir), "selectedarchivemirrorproof");
    let default_db_before = fs::read(&default_db).unwrap();
    let default_mirror_before = fs::read(&default_mirror).unwrap();
    let default_members_before = directory_membership(&default_data).unwrap();

    let command = |args: &[&str]| {
        let mut command =
            isolated_agent_exclusion_std_command(&tracker, &home, &config, &default_data);
        command.env("CODEX_HOME", home.join(".codex"));
        if db_from_env {
            command.env("CASS_DB_PATH", &db_path);
        } else {
            command.arg("--db").arg(&db_path);
        }
        command.args(args);
        if split_data_dir {
            command.arg("--data-dir").arg(&data_dir);
        }
        command
    };
    let run = |args: &[&str], expected_code: i32| {
        let output = util::timeout::spawn_with_timeout_or_diag(
            command(args),
            case,
            Some(&data_dir),
            std::time::Duration::from_secs(90),
        );
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "{args:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };

    // Admission must use the selected assets before any SSH attempt. PATH is
    // empty in this isolated command environment; no fake transport is used.
    let sync_lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data_dir.join("sync-index.lock"))
        .unwrap();
    sync_lock.lock_exclusive().unwrap();
    let refused_sync = run(&["sources", "sync", "--source", "workstation", "--json"], 7);
    assert!(
        String::from_utf8_lossy(&refused_sync.stderr)
            .contains("Cannot acquire or persist source sync indexing state"),
        "{}",
        String::from_utf8_lossy(&refused_sync.stderr)
    );
    assert!(!default_data.join("sync-index.lock").exists());
    FileExt::unlock(&sync_lock).unwrap();

    // The nested index must refuse the selected data directory's real lease,
    // including a split layout, before creating either possible database.
    let index_lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data_dir.join("index-run.lock"))
        .unwrap();
    index_lock.lock_exclusive().unwrap();
    let refused = run(&["sources", "reingest", "--from-mirror", "--json"], 7);
    let refused: Value = serde_json::from_slice(&refused.stdout)
        .expect("one JSON document on selected index refusal");
    assert_eq!(refused["status"], "index_failed", "{refused}");
    assert_eq!(refused["indexing"]["code"], 7, "{refused}");
    assert_eq!(refused["data_dir"], data_dir.display().to_string());
    assert!(!db_path.exists());
    assert!(!data_dir.join("agent_search.db").exists());
    FileExt::unlock(&index_lock).unwrap();

    let ingested = run(&["sources", "reingest", "--from-mirror", "--json"], 0);
    let ingested: Value = serde_json::from_slice(&ingested.stdout)
        .expect("one JSON document after selected ingestion");
    assert_eq!(ingested["status"], "complete", "{ingested}");
    assert_eq!(ingested["indexing"]["success"], true, "{ingested}");
    assert_eq!(ingested["indexing"]["messages"], 1, "{ingested}");
    assert_eq!(ingested["data_dir"], data_dir.display().to_string());
    assert_eq!(
        ingested["mirror_roots"],
        serde_json::json!([mirror_path(&data_dir)
            .parent()
            .unwrap()
            .display()
            .to_string()])
    );
    assert!(
        db_path.is_file(),
        "the exact selected database was not created"
    );
    assert!(
        !data_dir.join("agent_search.db").exists(),
        "nested indexing silently discarded the nonstandard selected DB name"
    );

    let found = run(
        &[
            "search",
            "selectedarchivemirrorproof",
            "--robot",
            "--mode",
            "lexical",
            "--source",
            "workstation",
            "--no-maintenance",
            "--no-daemon",
        ],
        0,
    );
    let found: Value = serde_json::from_slice(&found.stdout).unwrap();
    let hits = found["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{found}");
    assert_eq!(hits[0]["source_id"], "workstation", "{found}");

    if !db_from_env && !split_data_dir {
        // Read-only status and doctor must inspect the same mirror and exact
        // custom DB, not a sibling named agent_search.db or the default archive.
        fs::write(
            data_dir.join("sync_status.json"),
            serde_json::to_vec(&serde_json::json!({
                "sources": {
                    "workstation": {
                        "last_sync": i64::MAX,
                        "last_result": "success",
                        "files_synced": 1,
                        "bytes_transferred": 1,
                        "duration_ms": 1
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let listed = run(&["sources", "list", "--json"], 0);
        let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
        assert!(
            listed["sources"][0]["sync_health"]["staleness_ms"].is_number(),
            "{listed}"
        );
        let probe_path = root.join("source-doctor-probe.json");
        fs::write(
            &probe_path,
            serde_json::to_vec(&serde_json::json!({
                "host": "operator@workstation.invalid",
                "os": "Linux",
                "cass_version": env!("CARGO_PKG_VERSION"),
                "remote_path": "nonempty"
            }))
            .unwrap(),
        )
        .unwrap();
        let mut doctor = command(&["sources", "doctor", "--json"]);
        doctor.env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path);
        let diagnosed = util::timeout::spawn_with_timeout_or_diag(
            doctor,
            case,
            Some(&data_dir),
            std::time::Duration::from_secs(30),
        );
        assert_eq!(
            diagnosed.status.code(),
            Some(1),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&diagnosed.stdout),
            String::from_utf8_lossy(&diagnosed.stderr)
        );
        let diagnosed: Value = serde_json::from_slice(&diagnosed.stdout).unwrap();
        assert_eq!(
            diagnosed["sources"][0]["state"], "stale_index",
            "{diagnosed}"
        );

        run(&["sources", "remove", "workstation", "--purge", "--yes"], 0);
        assert!(!data_dir.join("remotes/workstation").exists());
    }
    assert_eq!(fs::read(&default_db).unwrap(), default_db_before);
    assert_eq!(fs::read(&default_mirror).unwrap(), default_mirror_before);
    assert_eq!(
        directory_membership(&default_data).unwrap(),
        default_members_before,
        "selected source operations wrote into the default data directory"
    );
    assert_eq!(agent_exclusion_archive_rows_at(&default_db), default_rows);
    if split_data_dir {
        assert!(!archive_dir.join("sync-index.lock").exists());
        assert!(!archive_dir.join("remotes").exists());
    }
    tracker.complete();
}

#[test]
fn sources_reingest_scope_streaming() {
    assert_sources_reingest_scope("1");
}

#[test]
fn sources_reingest_scope_batch() {
    assert_sources_reingest_scope("0");
}

fn assert_sources_reingest_scope(streaming: &str) {
    use coding_agent_search::sources::sync::path_to_safe_dirname;

    let tracker = tracker_for(&format!("sources_reingest_scope_{streaming}"));
    let root = tempfile::tempdir().unwrap().keep();
    let home = root.join("home");
    let config = root.join("config");
    let data = root.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".env"), "").unwrap();
    // Windows home discovery need not honor HOME. Limit ordinary local
    // discovery to this fixture's provider and set its explicit data root.
    let disabled_agents: Vec<_> = coding_agent_search::connectors::get_connector_factories()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| *name != "codex")
        .collect();
    let disabled_agents = toml::to_string(&std::collections::BTreeMap::from([(
        "disabled_agents",
        disabled_agents,
    )]))
    .unwrap();
    create_sources_config(
        &config,
        &format!(
            r#"{disabled_agents}
[[sources]]
name = "alpha"
type = "ssh"
host = "operator@alpha.invalid"
paths = ["/synthetic/.codex/sessions"]
[[sources]]
name = "beta"
type = "ssh"
host = "operator@beta.invalid"
paths = ["~"]
[[sources]]
name = "absent"
type = "ssh"
host = "operator@absent.invalid"
paths = ["/synthetic/.codex/sessions"]
"#
        ),
    );
    let seed = |path: &Path, id: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let meta = serde_json::json!({"timestamp":"2026-09-01T00:00:00Z", "type":"session_meta", "payload":{"id":id,"cwd":"/synthetic/project","cli_version":"0.42.0"}});
        let message = serde_json::json!({"timestamp":"2026-09-01T00:00:01Z", "type":"response_item", "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("mirrorscopeproof {id}")}]}});
        fs::write(path, format!("{meta}\n{message}\n")).unwrap();
    };
    let alpha = data
        .join("remotes/alpha/mirror")
        .join(path_to_safe_dirname("/synthetic/.codex/sessions"));
    let beta = data
        .join("remotes/beta/mirror")
        .join(path_to_safe_dirname("~"))
        .join(".codex/sessions");
    seed(&alpha.join("rollout-alpha.jsonl"), "alpha-first");
    seed(&beta.join("rollout-beta.jsonl"), "beta-first");
    seed(
        &home.join(".codex/sessions/rollout-local.jsonl"),
        "local-first",
    );
    let command = || {
        let mut command = tracker.cass_std_command();
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", root.join("xdg"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728")
            .env("CASS_STREAMING_INDEX", streaming)
            .env("CODEX_HOME", home.join(".codex"))
            .current_dir(&home);
        tracker.command_environment().apply_to_std(&mut command);
        command
    };
    let run = |args: &[&str], code| {
        let output = command().args(args).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    // A mixed valid/invalid selection must fail before the first writable open.
    run(
        &["sources", "reingest", "--source", "alpha,unknown", "--json"],
        2,
    );
    assert!(!data.join("agent_search.db").exists());
    let ingest = |args: &[&str]| {
        let output = run(args, 0);
        let payload: Value = serde_json::from_slice(&output.stdout).expect("single reingest JSON");
        assert_eq!(payload["status"], "complete", "{payload}");
        assert_eq!(payload["indexing"]["success"], true, "{payload}");
        payload
    };
    let search_sources = |expected: &[&str]| {
        let output = run(
            &[
                "search",
                "mirrorscopeproof",
                "--robot",
                "--mode",
                "lexical",
                "--no-maintenance",
                "--no-daemon",
            ],
            0,
        );
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut actual: Vec<_> = payload["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["source_id"].as_str().unwrap())
            .collect();
        actual.sort_unstable();
        assert_eq!(
            actual, expected,
            "unselected mirror/local history was ingested: {payload}"
        );
    };
    let first = ingest(&["sources", "reingest", "--source", "ALPHA", "--json"]);
    assert_eq!(first["sources"], serde_json::json!(["alpha"]));
    assert_eq!(first["missing_mirrors"], serde_json::json!([]));
    assert_eq!(first["mirror_roots"].as_array().unwrap().len(), 1);
    search_sources(&["alpha"]);
    {
        let storage = FrankenStorage::open(&data.join("agent_search.db")).unwrap();
        assert_eq!(storage.get_last_scan_ts().unwrap(), None);
        assert_eq!(storage.get_connector_last_scan_ts("codex").unwrap(), None);
        storage.set_last_scan_ts(1234).unwrap();
        storage.set_connector_last_scan_ts("codex", 1234).unwrap();
    }
    seed(&alpha.join("rollout-alpha-second.jsonl"), "alpha-second");
    ingest(&[
        "sources", "reingest", "--source", "alpha", "--full", "--json",
    ]);
    search_sources(&["alpha", "alpha"]);
    ingest(&["sources", "reingest", "--source", "alpha", "--json"]);
    search_sources(&["alpha", "alpha"]);
    let all = ingest(&["sources", "reingest", "--json"]);
    assert_eq!(all["missing_mirrors"], serde_json::json!(["absent"]));
    search_sources(&["alpha", "alpha", "beta"]);
    {
        let storage = FrankenStorage::open_readonly(&data.join("agent_search.db")).unwrap();
        assert_eq!(storage.get_last_scan_ts().unwrap(), Some(1234));
        assert_eq!(
            storage.get_connector_last_scan_ts("codex").unwrap(),
            Some(1234)
        );
    }
    // A subsequent ordinary scan must still see local history that predates
    // all the mirror-only runs. Neither scan mode may hide it with a watermark.
    run(&["index", "--json"], 0);
    search_sources(&["alpha", "alpha", "beta", "local"]);
    tracker.complete();
}

/// Test: sources list with no configured sources shows appropriate message.
#[test]
fn sources_list_empty() {
    let tracker = tracker_for("sources_list_empty");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start("run_sources_list", Some("Run sources list with no config"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list command");
    tracker.end(
        "run_sources_list",
        Some("Run sources list with no config"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify empty sources message"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No sources configured") || stdout.contains("0 sources"),
        "Expected empty sources message, got: {stdout}"
    );
    tracker.end("verify_output", Some("Verify empty sources message"), start);

    tracker.complete();
}

/// Test: sources list with configured sources shows them.
#[test]
fn sources_list_with_sources() {
    let tracker = tracker_for("sources_list_with_sources");

    let start = tracker.start("setup", Some("Create config with one source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
sync_schedule = "manual"
"#,
    );
    tracker.end("setup", Some("Create config with one source"), start);

    let start = tracker.start("run_sources_list", Some("Run sources list"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list command");
    tracker.end("run_sources_list", Some("Run sources list"), start);

    let start = tracker.start("verify_output", Some("Verify source appears in output"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("laptop"),
        "Expected source name in output, got: {stdout}"
    );
    tracker.end(
        "verify_output",
        Some("Verify source appears in output"),
        start,
    );

    tracker.complete();
}

#[test]
fn privacy_preview_only_reads_policy_even_with_an_unusable_archive() -> anyhow::Result<()> {
    let tracker = tracker_for("privacy_preview_only_reads_policy");
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let config = root.path().join("config");
    let data = root.path().join("data");
    fs::create_dir_all(&data)?;
    util::seed_codex_session(
        &home.join(".codex"),
        "rollout-policy.jsonl",
        "privateprovidermarker",
        false,
    );
    let db = data.join("agent_search.db");
    fs::write(&db, b"invalidprivatemarker")?;
    for enabled in [true, false] {
        let mut command = isolated_agent_exclusion_command(&tracker, &home, &config, &data);
        if !enabled {
            command.env("CASS_RAW_MIRROR", "off");
        }
        let output = command
            .env(
                "CASS_EXCLUDE_PATHS",
                "/private/unsafeone, /private/unsafetwo",
            )
            .env("CASS_EXCLUDE_WORKSPACES", "/private/unsafeproject/*")
            .args(["swarm", "privacy-preview", "--json"])
            .output()?;
        assert!(output.status.success());
        let v: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(v["raw_mirror"]["enabled"], enabled);
        let source = if enabled {
            "default"
        } else {
            "CASS_RAW_MIRROR"
        };
        assert_eq!(v["raw_mirror"]["policy_source"], source);
        assert_eq!(v["summary"]["coverage"], "policy-only");
        assert!(v["summary"]["secret_sample_count"].is_null());
        assert_eq!(v["exclusions"]["CASS_EXCLUDE_PATHS"], 2);
        assert_eq!(v["exclusions"]["CASS_EXCLUDE_WORKSPACES"], 1);
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains("/private/unsafe"));
            assert!(!text.contains("privateprovidermarker"));
            assert!(!text.contains("invalidprivatemarker"));
        }
        assert_eq!(fs::read(&db)?, b"invalidprivatemarker");
        assert!(!config.join("cass/sources.toml").exists());
    }
    tracker.complete();
    Ok(())
}

#[test]
fn sources_agents_exclude_help_warns_about_purging_and_documents_retention() -> anyhow::Result<()> {
    let tracker = tracker_for("sources_agents_exclude_help_warns_about_purging");
    let output = tracker
        .cass_assert_command()
        .args(["sources", "agents", "exclude", "--help"])
        .output()?;
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout)?;
    let normalized = help.split_whitespace().collect::<Vec<_>>().join(" ");
    let recipe = "cass sources agents exclude openclaw --keep-indexed-data";
    assert!(normalized.contains("purge its archived history"));
    assert!(normalized.contains(recipe));
    assert!(normalized.contains("restart any watcher"));
    let readme = include_str!("../README.md");
    let examples: Vec<_> = readme
        .lines()
        .map(|line| line.trim_start_matches("# "))
        .filter(|line| line.starts_with("cass sources agents exclude openclaw"))
        .collect();
    assert_eq!(examples, vec![recipe, recipe]);
    tracker.complete();
    Ok(())
}

#[test]
fn sources_agents_exclude_and_list_json() -> Result<(), Box<dyn std::error::Error>> {
    let tracker = tracker_for("sources_agents_exclude_and_list_json");

    let tmp = tempfile::TempDir::new()?;
    let config_dir = tmp.path().join("config");
    let data_dir = cass_data_dir(&tmp.path().join("data"));
    fs::create_dir_all(&config_dir)?;

    let start = tracker.start(
        "exclude_agent",
        Some("Exclude openclaw from future indexing runs"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "agents",
            "exclude",
            "openclaw",
            "--keep-indexed-data",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()?;
    tracker.end(
        "exclude_agent",
        Some("Exclude openclaw from future indexing runs"),
        start,
    );
    assert!(
        output.status.success(),
        "exclude failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let config = read_sources_config(&config_dir);
    assert!(
        config.contains("disabled_agents") && config.contains("openclaw"),
        "expected disabled_agents entry in config, got: {config}"
    );

    let start = tracker.start("list_agents_json", Some("List excluded agents in JSON"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "agents", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()?;
    tracker.end(
        "list_agents_json",
        Some("List excluded agents in JSON"),
        start,
    );
    assert!(
        output.status.success(),
        "list failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(json["disabled_agents"], serde_json::json!(["openclaw"]));

    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()?;
    assert!(output.status.success(), "sources list --json failed");
    let json: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(json["disabled_agents"], serde_json::json!(["openclaw"]));

    tracker.complete();
    Ok(())
}

#[test]
fn sources_agents_include_removes_existing_exclusion() {
    let tracker = tracker_for("sources_agents_include_removes_existing_exclusion");

    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(&config_dir, "disabled_agents = [\"openclaw\"]\n");

    let start = tracker.start(
        "include_agent",
        Some("Re-enable openclaw for future indexing runs"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "agents", "include", "openclaw"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources agents include command");
    tracker.end(
        "include_agent",
        Some("Re-enable openclaw for future indexing runs"),
        start,
    );
    assert!(
        output.status.success(),
        "include failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "agents", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources agents list command");
    assert!(output.status.success(), "sources agents list failed");
    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(json["disabled_agents"], serde_json::json!([]));

    tracker.complete();
}

#[test]
fn sources_agents_exclude_purges_local_archive_data_by_default() {
    let tracker = tracker_for("sources_agents_exclude_purges_local_archive_data_by_default");

    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_root = tmp.path().join("data");
    let data_dir = cass_data_dir(&data_root);
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    seed_archive_conversation(&db_path, "openclaw", "purge-me");
    seed_archive_conversation(&db_path, "codex", "keep-me");

    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "agents", "exclude", "openclaw"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()
        .expect("sources agents exclude command");
    assert!(
        output.status.success(),
        "exclude failed: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let storage = FrankenStorage::open(&db_path).unwrap();
    let conversations = storage.list_conversations(10, 0).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].agent_slug, "codex");

    let mut command = tracker.cass_assert_command();
    let search_output = command
        .args(["search", "purge-me", "--robot", "--limit", "5"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()
        .expect("search removed agent data");
    assert!(
        search_output.status.success(),
        "search after purge failed: {}\nstdout: {}\nstderr: {}",
        search_output.status,
        String::from_utf8_lossy(&search_output.stdout),
        String::from_utf8_lossy(&search_output.stderr)
    );
    let removed_hits: Value = serde_json::from_slice(&search_output.stdout).expect("valid json");
    let removed_total = removed_hits
        .get("total")
        .or_else(|| removed_hits.get("count"))
        .and_then(|value| value.as_i64())
        .or_else(|| {
            removed_hits
                .get("results")
                .and_then(|value| value.as_array())
                .map(|values| values.len() as i64)
        })
        .or_else(|| {
            removed_hits
                .get("hits")
                .and_then(|value| value.as_array())
                .map(|values| values.len() as i64)
        })
        .unwrap_or(-1);
    assert_eq!(
        removed_total,
        0,
        "expected removed agent search to have no hits: {}",
        String::from_utf8_lossy(&search_output.stdout)
    );

    let mut command = tracker.cass_assert_command();
    let search_output = command
        .args(["search", "keep-me", "--robot", "--limit", "5"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()
        .expect("search retained agent data");
    assert!(search_output.status.success(), "search kept agent failed");
    let kept_hits: Value = serde_json::from_slice(&search_output.stdout).expect("valid json");
    let kept_total = kept_hits
        .get("total")
        .or_else(|| kept_hits.get("count"))
        .and_then(|value| value.as_i64())
        .or_else(|| {
            kept_hits
                .get("results")
                .and_then(|value| value.as_array())
                .map(|values| values.len() as i64)
        })
        .or_else(|| {
            kept_hits
                .get("hits")
                .and_then(|value| value.as_array())
                .map(|values| values.len() as i64)
        })
        .unwrap_or_default();
    assert!(
        kept_total >= 1,
        "expected retained codex data to remain searchable: {}",
        String::from_utf8_lossy(&search_output.stdout)
    );
}

#[test]
fn sources_agents_exclude_openclaw_purges_named_agents_and_preserves_other_history() {
    #[derive(Debug, serde::Deserialize, PartialEq, Eq)]
    struct Hit {
        conversation_id: i64,
        line_number: usize,
        source_id: String,
        source_path: std::path::PathBuf,
        agent: String,
        created_at: Option<i64>,
        content: String,
    }

    for (selector, include_base) in [
        ("openclaw", false),
        ("open-claw", true),
        ("open_claw", false),
    ] {
        let tracker = tracker_for(&format!(
            "sources_agents_exclude_openclaw_family_{selector}"
        ));
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let config = root.path().join("config");
        let data = root.path().join("data");
        fs::create_dir_all(&home).unwrap();
        let mut agents = vec!["alice", "bob"];
        if include_base {
            agents.push("openclaw");
        }
        let mut providers = Vec::new();
        let mut targets = Vec::new();
        for agent in agents {
            let path = home
                .join(".openclaw/agents")
                .join(agent)
                .join("sessions/history.jsonl");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let needle = format!("excludedfamily{agent}needle");
            let session = serde_json::json!({
                "type": "session", "id": format!("history-{agent}"),
                "cwd": "/synthetic/history", "timestamp": 1_780_000_000_000_i64
            });
            let message = serde_json::json!({
                "type": "message", "timestamp": 1_780_000_001_000_i64,
                "message": {"role": "user", "content": format!("Historical neutral title\n{needle}")}
            });
            fs::write(&path, format!("{session}\n{message}\n")).unwrap();
            let slug = if agent == "openclaw" {
                agent.to_string()
            } else {
                format!("openclaw/{agent}")
            };
            targets.push((slug, needle));
            providers.push(path);
        }
        let kept_needle = "retainedcodexfamilyneedle";
        util::seed_codex_session(
            &home.join(".codex"),
            "rollout-family.jsonl",
            kept_needle,
            false,
        );
        providers.push(home.join(".codex/sessions/2026/04/23/rollout-family.jsonl"));
        let snapshot = || {
            providers
                .iter()
                .map(|path| {
                    (
                        fs::read(path).unwrap(),
                        fs::metadata(path).unwrap().modified().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let command = || isolated_agent_exclusion_command(&tracker, &home, &config, &data);
        let run = |command: &mut assert_cmd::Command| {
            let before = snapshot();
            let output = command.output().unwrap();
            assert_eq!(
                snapshot(),
                before,
                "CLI operations must preserve provider bytes and mtimes"
            );
            assert!(
                output.status.success(),
                "status={} stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            output
        };
        let search = |needle: &str| -> Vec<Hit> {
            let output = run(command().args([
                "search",
                needle,
                "--mode",
                "lexical",
                "--json",
                "--no-maintenance",
                "--limit",
                "10",
            ]));
            let response: Value =
                serde_json::from_slice(&output.stdout).expect("valid search JSON");
            let hits = response
                .get("hits")
                .and_then(Value::as_array)
                .expect("search hits array");
            serde_json::from_value(Value::Array(hits.clone())).expect("complete search identity")
        };
        run(command()
            .args(["index", "--watch-once"])
            .args(&providers)
            .args(["--json", "--no-progress-events"]));
        let initial = agent_exclusion_archive_rows(&data);
        assert_eq!(initial.len(), targets.len() + 1);
        for (slug, needle) in &targets {
            let hits = search(needle);
            assert_eq!(hits.len(), 1, "initial unique hit for {slug}");
            assert_eq!(&hits[0].agent, slug);
        }
        let kept_hits = search(kept_needle);
        assert_eq!(kept_hits.len(), 1);
        assert_eq!(kept_hits[0].agent, "codex");
        let retained_rows = initial
            .iter()
            .filter(|row| row.1 == "codex")
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(retained_rows.len(), 1);

        run(command().args([
            "sources",
            "agents",
            "exclude",
            selector,
            "--keep-indexed-data",
        ]));
        assert_eq!(agent_exclusion_archive_rows(&data), initial);
        for (_, needle) in &targets {
            assert_eq!(
                search(needle).len(),
                1,
                "keep-indexed-data must preserve history"
            );
        }
        let listed = run(command().args(["sources", "agents", "list", "--json"]));
        let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
        assert_eq!(listed["disabled_agents"], serde_json::json!(["openclaw"]));

        let purged = run(command().args(["sources", "agents", "exclude", selector]));
        let stdout = String::from_utf8(purged.stdout).unwrap();
        assert!(
            stdout.contains(&format!(
                "Purged {} conversations and {} messages",
                targets.len(),
                targets.len()
            )),
            "{stdout}"
        );
        assert!(!stdout.contains("No already archived data"), "{stdout}");
        assert_eq!(agent_exclusion_archive_rows(&data), retained_rows);
        for (_, needle) in &targets {
            assert_eq!(
                search(needle).len(),
                0,
                "purged named-agent history must not remain searchable"
            );
        }
        assert_eq!(search(kept_needle), kept_hits);

        let repeated = run(command().args(["sources", "agents", "exclude", selector]));
        assert!(
            String::from_utf8(repeated.stdout)
                .unwrap()
                .contains("No already archived data")
        );
        assert_eq!(agent_exclusion_archive_rows(&data), retained_rows);

        // A provider append after exclusion must not repopulate the purged family.
        let future_needle = "excludedfamilyfutureappendneedle";
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .open(&providers[0])
            .unwrap();
        writeln!(
            writer,
            "{}",
            serde_json::json!({
                "type": "message", "timestamp": 1_780_000_002_000_i64,
                "message": {"role": "assistant", "content": future_needle}
            })
        )
        .unwrap();
        writer.flush().unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        run(command()
            .args(["index", "--watch-once"])
            .args(&providers)
            .args(["--json", "--no-progress-events"]));
        assert_eq!(agent_exclusion_archive_rows(&data), retained_rows);
        for (_, needle) in &targets {
            assert_eq!(search(needle).len(), 0);
        }
        assert_eq!(search(future_needle).len(), 0);
        assert_eq!(search(kept_needle), kept_hits);
        tracker.complete();
    }
}

#[test]
fn sources_agents_exclude_rejects_qualified_names_before_config_or_archive_mutation() {
    let tracker = tracker_for("sources_agents_exclude_rejects_qualified_names");
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    let data = root.path().join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    create_sources_config(&config, "disabled_agents = [\"codex\"]\n");
    let db = data.join("agent_search.db");
    seed_archive_conversation(&db, "openclaw/alice", "retained-qualified");
    seed_archive_conversation(&db, "codex", "retained-codex");
    let archive_bundle = || {
        ["", "-wal", "-shm"]
            .into_iter()
            .map(|suffix| {
                let mut path = db.as_os_str().to_owned();
                path.push(suffix);
                let path = std::path::PathBuf::from(path);
                match fs::metadata(&path) {
                    Ok(metadata) => Ok(Some((fs::read(path)?, metadata.modified()?))),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
    };
    let before_archive = archive_bundle();
    let config_path = config.join("cass/sources.toml");
    let before_config = (
        fs::read(&config_path).unwrap(),
        fs::metadata(&config_path).unwrap().modified().unwrap(),
    );
    for qualified in ["openclaw/alice", " open-claw/Alice "] {
        let output = isolated_agent_exclusion_command(&tracker, &home, &config, &data)
            .args(["sources", "agents", "exclude", qualified])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(11),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("whole connectors"));
        assert_eq!(
            archive_bundle(),
            before_archive,
            "rejected selectors must not open the archive for writing"
        );
        assert_eq!(
            (
                fs::read(&config_path).unwrap(),
                fs::metadata(&config_path).unwrap().modified().unwrap(),
            ),
            before_config,
            "rejected selectors must not persist an inert or widened exclusion"
        );
    }

    // Re-enable removes old inert qualified entries without changing other exclusions.
    create_sources_config(
        &config,
        "disabled_agents = [\"codex\", \"openclaw/alice\"]\n",
    );
    let included = isolated_agent_exclusion_command(&tracker, &home, &config, &data)
        .args(["sources", "agents", "include", "openclaw/alice"])
        .output()
        .unwrap();
    assert!(
        included.status.success(),
        "{}",
        String::from_utf8_lossy(&included.stderr)
    );
    let listed = isolated_agent_exclusion_command(&tracker, &home, &config, &data)
        .args(["sources", "agents", "list", "--json"])
        .output()
        .unwrap();
    assert!(listed.status.success());
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["disabled_agents"], serde_json::json!(["codex"]));
    assert_eq!(archive_bundle(), before_archive);
    tracker.complete();
}

/// Default exclusions must join canonical writer admission before changing
/// configuration or deleting searchable history.
mod agent_exclusion_writer_admission {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    const SELECTED: &str = "exclusionwriterprotectedneedle";
    const RETAINED: &str = "exclusionwriterretainedneedle";

    #[derive(Debug, serde::Deserialize, PartialEq, Eq)]
    struct Hit {
        conversation_id: i64,
        line_number: usize,
        source_id: String,
        source_path: PathBuf,
        agent: String,
        created_at: Option<i64>,
        content: String,
    }

    fn snapshot(paths: &[PathBuf]) -> Vec<Option<(Vec<u8>, SystemTime)>> {
        paths
            .iter()
            .map(|path| match fs::metadata(path) {
                Ok(metadata) => Some((
                    fs::read(path).expect("snapshot file bytes"),
                    metadata.modified().expect("snapshot file mtime"),
                )),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("snapshot {}: {error}", path.display()),
            })
            .collect()
    }

    struct Fixture {
        _root: tempfile::TempDir,
        tracker: PhaseTracker,
        home: PathBuf,
        config: PathBuf,
        data: PathBuf,
        db: PathBuf,
        db_override: Option<PathBuf>,
        providers: Vec<PathBuf>,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            Self::new_with_db(name, None)
        }

        fn new_with_db(name: &str, db_name: Option<&str>) -> Self {
            let root = tempfile::tempdir().unwrap();
            let canonical_root = dunce::canonicalize(root.path()).unwrap();
            let home = canonical_root.join("home");
            let config = canonical_root.join("config");
            let data = canonical_root.join("data");
            let db_override = db_name.map(PathBuf::from);
            let db = db_override
                .as_ref()
                .map(|path| home.join(path))
                .unwrap_or_else(|| data.join("agent_search.db"));
            fs::create_dir_all(&home).unwrap();
            create_sources_config(&config, "disabled_agents = []\n");
            let selected = home.join(".openclaw/agents/alice/sessions/history.jsonl");
            fs::create_dir_all(selected.parent().unwrap()).unwrap();
            let session = serde_json::json!({
                "type": "session", "id": "writer-admission-history",
                "cwd": "/synthetic/history", "timestamp": 1_780_000_000_000_i64
            });
            let message = serde_json::json!({
                "type": "message", "timestamp": 1_780_000_001_000_i64,
                "message": {"role": "user", "content": format!("Historical neutral title\n{SELECTED}")}
            });
            fs::write(&selected, format!("{session}\n{message}\n")).unwrap();
            util::seed_codex_session(
                &home.join(".codex"),
                "rollout-writer-control.jsonl",
                RETAINED,
                false,
            );
            let retained = home.join(".codex/sessions/2026/04/23/rollout-writer-control.jsonl");
            let fixture = Self {
                _root: root,
                tracker: tracker_for(name),
                home,
                config,
                data,
                db,
                db_override,
                providers: vec![selected, retained],
            };
            fixture.success(
                fixture
                    .command()
                    .args(["index", "--watch-once"])
                    .args(&fixture.providers)
                    .args(["--json", "--no-progress-events"]),
            );
            assert_eq!(fixture.rows().len(), 2);
            assert_eq!(fixture.hits(SELECTED).len(), 1);
            assert_eq!(fixture.hits(RETAINED).len(), 1);
            fixture
        }

        fn command(&self) -> assert_cmd::Command {
            let mut command = isolated_agent_exclusion_command(
                &self.tracker,
                &self.home,
                &self.config,
                &self.data,
            );
            if let Some(db) = &self.db_override {
                command.arg("--db").arg(db);
            }
            command
        }

        fn rows(&self) -> Vec<(i64, String, String, i64, i64, String)> {
            agent_exclusion_archive_rows_at(&self.db)
        }

        fn run(&self, command: &mut assert_cmd::Command) -> std::process::Output {
            let before = snapshot(&self.providers);
            let output = command.output().expect("run isolated exclusion CLI");
            assert_eq!(snapshot(&self.providers), before, "provider bundle changed");
            output
        }

        fn success(&self, command: &mut assert_cmd::Command) -> std::process::Output {
            let output = self.run(command);
            assert!(
                output.status.success(),
                "status={} stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            output
        }

        fn hits(&self, needle: &str) -> Vec<Hit> {
            let output = self.success(self.command().args([
                "search",
                needle,
                "--mode",
                "lexical",
                "--json",
                "--no-maintenance",
                "--limit",
                "10",
            ]));
            let response: Value =
                serde_json::from_slice(&output.stdout).expect("valid search JSON");
            assert_ne!(response["budget"]["timed_out"], Value::Bool(true));
            serde_json::from_value(Value::Array(
                response
                    .get("hits")
                    .and_then(Value::as_array)
                    .expect("search hits array")
                    .clone(),
            ))
            .expect("complete search provenance")
        }

        fn archive_bundle(&self) -> Vec<Option<(Vec<u8>, SystemTime)>> {
            snapshot(&["", "-wal", "-shm"].map(|suffix| {
                let mut path = self.db.as_os_str().to_owned();
                path.push(suffix);
                PathBuf::from(path)
            }))
        }

        fn config_snapshot(&self) -> Vec<Option<(Vec<u8>, SystemTime)>> {
            snapshot(&[self.config.join("cass/sources.toml")])
        }

        fn assert_busy(&self, command: &mut assert_cmd::Command) {
            let before_config = self.config_snapshot();
            let output = self.run(
                command
                    .env("CASS_OUTPUT_FORMAT", "json")
                    .timeout(Duration::from_secs(15)),
            );
            assert_eq!(
                output.status.code(),
                Some(7),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let error: Value =
                serde_json::from_slice(&output.stderr).expect("typed busy error JSON");
            assert_eq!(error["error"]["code"], 7);
            assert_eq!(error["error"]["kind"], "index-busy");
            assert_eq!(error["error"]["retryable"], true);
            assert!(
                error["error"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("left configuration and archive data unchanged")
            );
            assert!(
                output.stdout.is_empty(),
                "a refused exclusion must not report success"
            );
            assert_eq!(self.config_snapshot(), before_config);
        }

        fn append_selected(&self, needle: &str) {
            let mut writer = fs::OpenOptions::new()
                .append(true)
                .open(&self.providers[0])
                .unwrap();
            writeln!(
                writer,
                "{}",
                serde_json::json!({
                    "type": "message", "timestamp": chrono::Utc::now().timestamp_millis(),
                    "message": {"role": "assistant", "content": needle}
                })
            )
            .unwrap();
            writer.flush().unwrap();
            writer.sync_all().unwrap();
            drop(writer);
        }

        fn purge_and_assert_no_reimport(&self, expected_messages: usize, retained: &[Hit]) {
            let kept_rows = self
                .rows()
                .into_iter()
                .filter(|row| row.1 == "codex")
                .collect::<Vec<_>>();
            assert_eq!(kept_rows.len(), 1);
            let output = self.success(
                self.command()
                    .args(["sources", "agents", "exclude", "openclaw"]),
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains(&format!(
                "Purged 1 conversations and {expected_messages} messages"
            )));
            assert_eq!(self.rows(), kept_rows);
            assert!(self.hits(SELECTED).is_empty());
            assert_eq!(self.hits(RETAINED), retained);
            let appended = "exclusionwriterafterpurgeneedle";
            self.append_selected(appended);
            self.success(
                self.command()
                    .args(["index", "--watch-once"])
                    .args(&self.providers)
                    .args(["--json", "--no-progress-events"]),
            );
            assert_eq!(self.rows(), kept_rows);
            assert!(self.hits(SELECTED).is_empty());
            assert!(self.hits(appended).is_empty());
            assert_eq!(self.hits(RETAINED), retained);
        }
    }

    #[test]
    fn sources_agents_exclude_refuses_both_writer_leases_before_saving_or_opening_archive() {
        for archive_lease in [false, true] {
            let fixture = Fixture::new(&format!("agent_exclusion_writer_lease_{archive_lease}"));
            let rows = fixture.rows();
            let selected = fixture.hits(SELECTED);
            let retained = fixture.hits(RETAINED);
            let db = fixture.db.clone();
            let lock_path = if archive_lease {
                let mut path = dunce::canonicalize(&db).unwrap().into_os_string();
                path.push(".cass-index-run.lock");
                PathBuf::from(path)
            } else {
                fixture.data.join("index-run.lock")
            };
            let owner = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            owner
                .try_lock()
                .expect("hold the same advisory lease as an index writer");
            let contender = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            assert!(matches!(
                contender.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));

            let mut command = fixture.command();
            // The canonical lease also protects a --db alias whose derived-data
            // directory has no active index-run.lock of its own.
            #[cfg(unix)]
            if archive_lease {
                let alias_dir = fixture.home.join("archive-alias");
                fs::create_dir_all(&alias_dir).unwrap();
                let alias = alias_dir.join("archive.db");
                std::os::unix::fs::symlink(&db, &alias).unwrap();
                command.arg("--db").arg(alias);
            }
            let before_archive = fixture.archive_bundle();
            fixture.assert_busy(command.args(["sources", "agents", "exclude", "openclaw"]));
            assert_eq!(
                fixture.archive_bundle(),
                before_archive,
                "busy admission must not open or checkpoint the archive"
            );
            assert!(matches!(
                contender.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            assert_eq!(fixture.rows(), rows);
            assert_eq!(fixture.hits(SELECTED), selected);
            assert_eq!(fixture.hits(RETAINED), retained);

            let before_archive = fixture.archive_bundle();
            let kept = fixture.success(fixture.command().args([
                "sources",
                "agents",
                "exclude",
                "openclaw",
                "--keep-indexed-data",
            ]));
            assert!(
                String::from_utf8_lossy(&kept.stdout)
                    .contains("Restart any active index/watch process")
            );
            assert_eq!(fixture.archive_bundle(), before_archive);
            fixture.assert_busy(
                fixture
                    .command()
                    .args(["sources", "agents", "exclude", "openclaw"]),
            );
            owner.unlock().unwrap();
            assert!(
                contender.try_lock().is_ok(),
                "owner release must admit a new writer"
            );
            contender.unlock().unwrap();
            fixture.purge_and_assert_no_reimport(1, &retained);
            fixture.tracker.complete();
        }
    }

    #[test]
    fn sources_agents_exclude_with_bare_relative_db_uses_the_index_data_directory() {
        let fixture = Fixture::new_with_db("agent_exclusion_bare_relative_db", Some("archive.db"));
        assert_eq!(fixture.db, fixture.home.join("archive.db"));
        assert!(fixture.db.is_file());
        assert!(!fixture.data.join("agent_search.db").exists());
        assert!(
            coding_agent_search::search::tantivy::expected_index_dir(&fixture.data).is_dir(),
            "the real index command must publish into CASS_DATA_DIR"
        );
        let assert_no_stray_assets = || {
            for name in [
                "index",
                "raw-mirror",
                "index-run.lock",
                "index-run.lock.meta",
            ] {
                assert!(
                    !fixture.home.join(name).exists(),
                    "a bare --db filename must not redirect search assets into the current directory: {name}"
                );
            }
        };
        assert_no_stray_assets();
        let retained = fixture.hits(RETAINED);

        // The selected database is in HOME, but the index command's derived
        // assets and data-dir lease remain in CASS_DATA_DIR.
        let owner = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.data.join("index-run.lock"))
            .unwrap();
        owner.try_lock().unwrap();
        let before_archive = fixture.archive_bundle();
        fixture.assert_busy(
            fixture
                .command()
                .args(["sources", "agents", "exclude", "openclaw"]),
        );
        assert_eq!(fixture.archive_bundle(), before_archive);
        assert_no_stray_assets();
        owner.unlock().unwrap();

        fixture.purge_and_assert_no_reimport(1, &retained);
        assert_eq!(fixture.rows().len(), 1);
        assert_no_stray_assets();
        fixture.tracker.complete();
    }

    #[test]
    #[cfg(unix)]
    fn sources_agents_exclude_refuses_running_watch_then_purges_after_it_stops() {
        use std::time::Instant;

        struct WatchChild(std::process::Child);
        impl Drop for WatchChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let fixture = Fixture::new("agent_exclusion_running_watch");
        let retained = fixture.hits(RETAINED);
        let before_providers = snapshot(&fixture.providers);
        let log_path = fixture.home.join("watch.stderr.log");
        let mut command = isolated_agent_exclusion_std_command(
            &fixture.tracker,
            &fixture.home,
            &fixture.config,
            &fixture.data,
        );
        let mut watcher = WatchChild(
            command
                .arg("--verbose")
                .args([
                    "index",
                    "--watch",
                    "--watch-interval",
                    "1",
                    "--json",
                    "--no-progress-events",
                ])
                .env("RUST_LOG", "info")
                .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "8")
                .stdout(fs::File::create(fixture.home.join("watch.stdout.jsonl")).unwrap())
                .stderr(fs::File::create(&log_path).unwrap())
                .spawn()
                .expect("start real watch process"),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let logs = fs::read_to_string(&log_path).unwrap();
            assert!(
                watcher.0.try_wait().unwrap().is_none(),
                "watch exited: {logs}"
            );
            if logs.contains("watch mode: minimum interval between scan cycles") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watch did not become ready: {logs}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        fixture.assert_busy(
            fixture
                .command()
                .args(["sources", "agents", "exclude", "openclaw"]),
        );
        assert_eq!(fixture.hits(SELECTED).len(), 1);
        assert_eq!(fixture.hits(RETAINED), retained);
        assert_eq!(snapshot(&fixture.providers), before_providers);

        // Refusal leaves the active writer's configuration intact. Prove that
        // this is a functioning watcher, not merely a stale lock/ready log.
        let appended = "exclusionwriterliveappendneedle";
        fixture.append_selected(appended);
        let after_append = snapshot(&fixture.providers);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let logs = fs::read_to_string(&log_path).unwrap();
            assert!(
                watcher.0.try_wait().unwrap().is_none(),
                "watch exited: {logs}"
            );
            if fixture.hits(appended).len() == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watch did not ingest the positive control: {logs}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(fixture.rows().len(), 3);
        assert_eq!(snapshot(&fixture.providers), after_append);
        drop(watcher);
        fixture.purge_and_assert_no_reimport(2, &retained);
        assert!(fixture.hits(appended).is_empty());
        fixture.tracker.complete();
    }
}

/// Bead dndyv: an archive that exists but cannot be opened, and a path with
/// no archive at all, each used to print "No already archived data for that
/// agent was present" — telling the user there was nothing to purge while the
/// agent's rows could still be in the archive.
#[test]
fn sources_agents_exclude_distinguishes_unopenable_and_missing_archives() {
    let tracker =
        tracker_for("sources_agents_exclude_distinguishes_unopenable_and_missing_archives");
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    let exclude = |data_dir: &Path, agent: &str| {
        let output = tracker
            .cass_assert_command()
            .args(["sources", "agents", "exclude", agent])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("CASS_DATA_DIR", data_dir)
            .output()
            .expect("sources agents exclude command");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "the exclusion itself succeeds: {}\nstdout: {stdout}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };

    // An existing file that is not a SQLite database.
    let unreadable_dir = tmp.path().join("unreadable");
    fs::create_dir_all(&unreadable_dir).unwrap();
    let db_path = unreadable_dir.join("agent_search.db");
    let garbage = b"not a sqlite database\n".repeat(400);
    fs::write(&db_path, &garbage).unwrap();
    let stdout = exclude(&unreadable_dir, "openclaw");
    assert!(stdout.contains("could not be opened"), "{stdout}");
    assert!(stdout.contains("NOT purged"), "{stdout}");
    assert!(stdout.contains(&db_path.display().to_string()), "{stdout}");
    assert!(!stdout.contains("No already archived data"), "{stdout}");
    assert_eq!(
        fs::read(&db_path).unwrap(),
        garbage,
        "the archive is left as found"
    );

    // No archive at the resolved path.
    let empty_dir = tmp.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let stdout = exclude(&empty_dir, "codex");
    assert!(stdout.contains("No local archive exists at"), "{stdout}");
    assert!(!stdout.contains("No already archived data"), "{stdout}");
    assert!(!empty_dir.join("agent_search.db").exists());

    // Both exclusions were saved even though nothing was purged.
    let output = tracker
        .cass_assert_command()
        .args(["sources", "agents", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources agents list command");
    assert!(output.status.success(), "sources agents list failed");
    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    let disabled = json["disabled_agents"].as_array().expect("disabled_agents");
    for agent in ["openclaw", "codex"] {
        assert!(disabled.iter().any(|value| value == agent), "{json}");
    }

    tracker.complete();
}

/// Test: sources list --verbose shows additional details.
#[test]
fn sources_list_verbose() {
    let tracker = tracker_for("sources_list_verbose");

    let start = tracker.start("setup", Some("Create config with verbose-testable source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "workstation"
type = "ssh"
host = "dev@work.example.com"
paths = ["~/.claude/projects", "~/.codex/sessions"]
sync_schedule = "daily"
"#,
    );
    tracker.end(
        "setup",
        Some("Create config with verbose-testable source"),
        start,
    );

    let start = tracker.start(
        "run_sources_list_verbose",
        Some("Run sources list --verbose"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list", "--verbose"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list --verbose command");
    tracker.end(
        "run_sources_list_verbose",
        Some("Run sources list --verbose"),
        start,
    );

    let start = tracker.start(
        "verify_output",
        Some("Verify verbose output contains details"),
    );
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("workstation"), "Missing source name");
    assert!(
        stdout.contains("work.example.com") || stdout.contains("dev@work"),
        "Missing host info in verbose output"
    );
    tracker.end(
        "verify_output",
        Some("Verify verbose output contains details"),
        start,
    );

    tracker.complete();
}

/// Test: sources list --json outputs valid JSON.
#[test]
fn sources_list_json() {
    let tracker = tracker_for("sources_list_json");

    let start = tracker.start("setup", Some("Create config for JSON output test"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );
    tracker.end("setup", Some("Create config for JSON output test"), start);

    let start = tracker.start("run_sources_list_json", Some("Run sources list --json"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .output()
        .expect("sources list --json command");
    tracker.end(
        "run_sources_list_json",
        Some("Run sources list --json"),
        start,
    );

    let start = tracker.start("verify_json", Some("Verify JSON structure and content"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert!(
        json.get("sources").is_some(),
        "Expected 'sources' field in JSON"
    );
    let sources = json["sources"].as_array().expect("sources should be array");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["name"], "laptop");
    assert_eq!(sources[0]["sync_health"]["health"], "never_synced");
    assert_eq!(sources[0]["sync_health"]["action"], "skip");
    assert_eq!(sources[0]["sync_health"]["stale_value_score"], 100);
    assert_eq!(
        sources[0]["sync_health"]["staleness_ms"],
        serde_json::Value::Null
    );
    assert_eq!(sources[0]["sync_health"]["manual_override"], false);
    assert!(
        sources[0]["sync_health"]["reasons"]
            .as_array()
            .is_some_and(|reasons| !reasons.is_empty())
    );
    tracker.end(
        "verify_json",
        Some("Verify JSON structure and content"),
        start,
    );

    tracker.complete();
}

// =============================================================================
// sources add tests
// =============================================================================

/// Test: sources add with --no-test creates config without SSH connectivity.
#[test]
fn sources_add_no_test() {
    let tracker = tracker_for("sources_add_no_test");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start("run_sources_add", Some("Run sources add with --no-test"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@myserver.local",
            "--name",
            "myserver",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Run sources add with --no-test"),
        start,
    );

    let start = tracker.start(
        "verify_output",
        Some("Verify add success and config written"),
    );
    assert!(
        output.status.success(),
        "sources add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Added source 'myserver'"),
        "Expected success message, got: {stdout}"
    );
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("myserver"),
        "Source not in config file"
    );
    assert!(
        config_content.contains("user@myserver.local"),
        "Host not in config file"
    );
    tracker.end(
        "verify_output",
        Some("Verify add success and config written"),
        start,
    );

    tracker.complete();
}

/// Test: `sources add --json` prints only the saved source as JSON, and a
/// refused duplicate add prints a JSON error envelope with no stdout data
/// (GH #531 follow-up, coding_agent_session_search-kw97g).
#[test]
fn sources_add_json_reports_the_saved_source_and_refuses_duplicates_as_json() {
    let tracker =
        tracker_for("sources_add_json_reports_the_saved_source_and_refuses_duplicates_as_json");
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    let add = || {
        tracker
            .cass_assert_command()
            .args([
                "sources",
                "add",
                "user@myserver.local",
                "--name",
                "myserver",
                "--preset",
                "linux-defaults",
                "--path",
                "~/extra/sessions",
                "--no-test",
                "--json",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .output()
            .expect("sources add --json")
    };

    let output = add();
    assert!(
        output.status.success(),
        "sources add --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout must be exactly one JSON value ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(result["status"], "added");
    assert_eq!(result["source"]["name"], "myserver");
    assert_eq!(result["source"]["type"], "ssh");
    assert_eq!(result["source"]["host"], "user@myserver.local");
    assert_eq!(result["source"]["platform"], "linux");
    let paths: Vec<&str> = result["source"]["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(paths.contains(&"~/extra/sessions"), "paths: {paths:?}");
    assert!(paths.len() > 1, "preset paths must be merged: {paths:?}");
    assert_eq!(result["connectivity_tested"], false);
    assert_eq!(
        result["next_steps"][0],
        "cass sources sync --source myserver"
    );
    assert!(read_sources_config(&config_dir).contains("user@myserver.local"));

    let duplicate = add();
    assert_eq!(duplicate.status.code(), Some(10));
    assert!(
        duplicate.stdout.is_empty(),
        "a refused add must not print success data: {}",
        String::from_utf8_lossy(&duplicate.stdout)
    );
    let error: Value = serde_json::from_slice(&duplicate.stderr).unwrap_or_else(|err| {
        panic!(
            "stderr must be a JSON error envelope ({err}): {}",
            String::from_utf8_lossy(&duplicate.stderr)
        )
    });
    assert_eq!(error["error"]["kind"], "config");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("already exists")),
        "{error}"
    );
    assert_eq!(
        read_sources_config(&config_dir)
            .matches("user@myserver.local")
            .count(),
        1,
        "the refused add must leave the config unchanged"
    );

    tracker.complete();
}

/// Test: `sources schedule` sets a remote source's sync_schedule in
/// sources.toml, reports unchanged repeats, and refuses unknown names, local
/// sources and invalid values without touching the config (GH #531
/// follow-up, coding_agent_session_search-kw97g).
#[test]
fn sources_schedule_sets_a_remote_sync_schedule_and_refuses_bad_targets() {
    let tracker =
        tracker_for("sources_schedule_sets_a_remote_sync_schedule_and_refuses_bad_targets");
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["/home/user/.claude/projects"]

[[sources]]
name = "here"
type = "local"
paths = ["/tmp/sessions"]
"#,
    );
    let run = |args: &[&str]| {
        tracker
            .cass_assert_command()
            .args(args)
            .env("XDG_CONFIG_HOME", &config_dir)
            .output()
            .expect("cass sources schedule")
    };
    let schedule_of = |name: &str| -> String {
        let output = run(&["sources", "list", "--json"]);
        assert!(output.status.success());
        let list: Value = serde_json::from_slice(&output.stdout).unwrap();
        list["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|source| source["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from {list}"))["sync_schedule"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(schedule_of("laptop"), "manual");

    let set = run(&["sources", "schedule", "laptop", "daily", "--json"]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let result: Value = serde_json::from_slice(&set.stdout).unwrap();
    assert_eq!(result["status"], "updated");
    assert_eq!(result["source"], "laptop");
    assert_eq!(result["sync_schedule"], "daily");
    assert_eq!(result["previous_sync_schedule"], "manual");
    assert_eq!(schedule_of("laptop"), "daily");
    assert!(read_sources_config(&config_dir).contains("sync_schedule = \"daily\""));

    let again = run(&["sources", "schedule", "laptop", "daily", "--json"]);
    assert!(again.status.success());
    let result: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(result["status"], "unchanged");

    let hourly = run(&["sources", "schedule", "laptop", "hourly"]);
    assert!(hourly.status.success());
    assert!(String::from_utf8_lossy(&hourly.stdout).contains("daily -> hourly"));
    assert_eq!(schedule_of("laptop"), "hourly");

    let before = read_sources_config(&config_dir);
    let missing = run(&["sources", "schedule", "nosuch", "daily", "--json"]);
    assert_eq!(missing.status.code(), Some(13));
    assert!(missing.stdout.is_empty());
    let error: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "not-found");

    let local = run(&["sources", "schedule", "here", "daily", "--json"]);
    assert_eq!(local.status.code(), Some(10));
    let error: Value = serde_json::from_slice(&local.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "config");

    let invalid = run(&["sources", "schedule", "laptop", "weekly"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(
        read_sources_config(&config_dir),
        before,
        "refused schedules must leave sources.toml unchanged"
    );

    tracker.complete();
}

/// Test: sources add with explicit paths.
#[test]
fn sources_add_explicit_paths() {
    let tracker = tracker_for("sources_add_explicit_paths");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start(
        "run_sources_add",
        Some("Run sources add with explicit paths"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "admin@devbox",
            "--name",
            "devbox",
            "--path",
            "~/.claude/projects",
            "--path",
            "~/.codex/sessions",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Run sources add with explicit paths"),
        start,
    );

    let start = tracker.start("verify_config", Some("Verify paths in config file"));
    assert!(
        output.status.success(),
        "sources add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("devbox"),
        "Source name not in config"
    );
    assert!(
        config_content.contains(".claude/projects"),
        "Path 1 not in config"
    );
    assert!(
        config_content.contains(".codex/sessions"),
        "Path 2 not in config"
    );
    tracker.end("verify_config", Some("Verify paths in config file"), start);

    tracker.complete();
}

/// Test: sources add merges --preset paths with explicit --path entries (#358).
#[test]
fn sources_add_preset_merges_explicit_paths() {
    let tracker = tracker_for("sources_add_preset_merges_explicit_paths");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start(
        "run_sources_add",
        Some("Run sources add with --preset plus --path"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@studio.local",
            "--name",
            "studio",
            "--preset",
            "linux-defaults",
            "--path",
            "~/.local/share/opencode",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Run sources add with --preset plus --path"),
        start,
    );

    let start = tracker.start(
        "verify_config",
        Some("Verify preset and custom paths both present"),
    );
    assert!(
        output.status.success(),
        "sources add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains(".claude/projects"),
        "Preset path missing from config: {config_content}"
    );
    assert!(
        config_content.contains(".local/share/opencode"),
        "Explicit --path entry silently dropped when combined with --preset (#358): {config_content}"
    );
    tracker.end(
        "verify_config",
        Some("Verify preset and custom paths both present"),
        start,
    );

    tracker.complete();
}

/// Test: sources add fails without paths.
#[test]
fn sources_add_no_paths_error() {
    let tracker = tracker_for("sources_add_no_paths_error");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start("run_sources_add", Some("Run sources add without paths"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@server.local",
            "--name",
            "server",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Run sources add without paths"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify paths error reported"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No paths") || stderr.contains("path"),
        "Expected paths error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify paths error reported"), start);

    tracker.complete();
}

/// Test: sources add rejects duplicate source names.
#[test]
fn sources_add_duplicate_error() {
    let tracker = tracker_for("sources_add_duplicate_error");

    let start = tracker.start("setup", Some("Create config with existing source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );
    tracker.end("setup", Some("Create config with existing source"), start);

    let start = tracker.start(
        "run_sources_add_duplicate",
        Some("Add source with duplicate name"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "other@other.local",
            "--name",
            "laptop",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add_duplicate",
        Some("Add source with duplicate name"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify duplicate error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already exists") || stderr.contains("duplicate"),
        "Expected duplicate error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify duplicate error"), start);

    tracker.complete();
}

/// Test: sources add rejects the reserved local source name.
#[test]
fn sources_add_reserved_local_name_error() {
    let tracker = tracker_for("sources_add_reserved_local_name_error");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start(
        "run_sources_add_reserved_local",
        Some("Attempt to add source named local"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@other.local",
            "--name",
            "local",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add_reserved_local",
        Some("Attempt to add source named local"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify reserved local error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("reserved") || stderr.contains("built-in local source"),
        "Expected reserved-name error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify reserved local error"), start);

    tracker.complete();
}

/// Test: sources add rejects duplicate names that differ only by case.
#[test]
fn sources_add_duplicate_error_case_insensitive() {
    let tracker = tracker_for("sources_add_duplicate_error_case_insensitive");

    let start = tracker.start(
        "setup",
        Some("Create config with existing mixed-case source"),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "Laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );
    tracker.end(
        "setup",
        Some("Create config with existing mixed-case source"),
        start,
    );

    let start = tracker.start(
        "run_sources_add_duplicate",
        Some("Add source with duplicate name differing only by case"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "other@other.local",
            "--name",
            "laptop",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add_duplicate",
        Some("Add source with duplicate name differing only by case"),
        start,
    );

    let start = tracker.start(
        "verify_error",
        Some("Verify case-insensitive duplicate error"),
    );
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already exists") || stderr.contains("duplicate"),
        "Expected duplicate error, got: {stderr}"
    );
    tracker.end(
        "verify_error",
        Some("Verify case-insensitive duplicate error"),
        start,
    );

    tracker.complete();
}

/// Test: sources add with invalid URL format.
#[test]
fn sources_add_invalid_url() {
    let tracker = tracker_for("sources_add_invalid_url");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start(
        "run_sources_add_invalid",
        Some("Add source with invalid URL"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "laptop.local",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add_invalid",
        Some("Add source with invalid URL"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify invalid URL error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("username") || stderr.contains("Invalid"),
        "Expected invalid URL error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify invalid URL error"), start);

    tracker.complete();
}

/// Test: sources add auto-generates name from hostname.
#[test]
fn sources_add_auto_name() {
    let tracker = tracker_for("sources_add_auto_name");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start("run_sources_add", Some("Add source without explicit name"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@devlaptop.home.lan",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Add source without explicit name"),
        start,
    );

    let start = tracker.start("verify_auto_name", Some("Verify auto-generated name"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("name = \"devlaptop\""),
        "Auto-generated name not found in config: {config_content}"
    );
    tracker.end(
        "verify_auto_name",
        Some("Verify auto-generated name"),
        start,
    );

    tracker.complete();
}

/// Test: sources add auto-generated names do not collide with the built-in local source.
#[test]
fn sources_add_auto_name_disambiguates_reserved_local() {
    let tracker = tracker_for("sources_add_auto_name_disambiguates_reserved_local");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    tracker.end("setup", Some("Create temp config directory"), start);

    let start = tracker.start(
        "run_sources_add",
        Some("Add source without explicit name for reserved local hostname"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@local",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    tracker.end(
        "run_sources_add",
        Some("Add source without explicit name for reserved local hostname"),
        start,
    );

    let start = tracker.start(
        "verify_auto_name",
        Some("Verify reserved local auto-name was disambiguated"),
    );
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("name = \"local-ssh\""),
        "Reserved auto-generated name not rewritten in config: {config_content}"
    );
    assert!(
        config_content.contains("host = \"user@local\""),
        "Host not preserved in config: {config_content}"
    );
    tracker.end(
        "verify_auto_name",
        Some("Verify reserved local auto-name was disambiguated"),
        start,
    );

    tracker.complete();
}

// =============================================================================
// sources remove tests
// =============================================================================

/// Test: sources remove removes a configured source.
#[test]
fn sources_remove_basic() {
    let tracker = tracker_for("sources_remove_basic");

    let start = tracker.start("setup", Some("Create config with two sources"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources]]
name = "workstation"
type = "ssh"
host = "dev@work.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with two sources"), start);

    let start = tracker.start("run_sources_remove", Some("Remove laptop source"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "remove", "laptop", "-y"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources remove command");
    tracker.end("run_sources_remove", Some("Remove laptop source"), start);

    let start = tracker.start(
        "verify_removal",
        Some("Verify laptop removed and workstation kept"),
    );
    assert!(
        output.status.success(),
        "sources remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify config was updated
    let config_content = read_sources_config(&config_dir);
    assert!(
        !config_content.contains("name = \"laptop\""),
        "Removed source still in config"
    );
    assert!(
        config_content.contains("workstation"),
        "Other source incorrectly removed"
    );
    tracker.end(
        "verify_removal",
        Some("Verify laptop removed and workstation kept"),
        start,
    );

    tracker.complete();
}

/// Test: sources remove with nonexistent source.
#[test]
fn sources_remove_nonexistent() {
    let tracker = tracker_for("sources_remove_nonexistent");

    let start = tracker.start("setup", Some("Create config with one source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with one source"), start);

    let start = tracker.start("run_sources_remove", Some("Remove nonexistent source"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "remove", "nonexistent", "-y"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources remove command");
    tracker.end(
        "run_sources_remove",
        Some("Remove nonexistent source"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify not found error"));
    // Should fail gracefully
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found") || stderr.contains("does not exist"),
        "Expected not found error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify not found error"), start);

    tracker.complete();
}

/// Test: sources remove with --purge flag.
#[test]
fn sources_remove_with_purge() {
    let tracker = tracker_for("sources_remove_with_purge");

    let start = tracker.start(
        "setup",
        Some("Create config and data directory for purge test"),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    // Create source data directory
    let source_data = cass_data_dir(&data_dir).join("remotes").join("laptop");
    fs::create_dir_all(&source_data).unwrap();
    fs::write(source_data.join("session.jsonl"), "test data").unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config and data directory for purge test"),
        start,
    );

    let start = tracker.start(
        "run_sources_remove_purge",
        Some("Remove source with --purge"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "remove", "laptop", "--purge", "-y"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env_remove("CASS_DATA_DIR")
        .output()
        .expect("sources remove --purge command");
    tracker.end(
        "run_sources_remove_purge",
        Some("Remove source with --purge"),
        start,
    );

    let start = tracker.start("verify_removal", Some("Verify source removed from config"));
    assert!(
        output.status.success(),
        "sources remove --purge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify config was updated
    let config_content = read_sources_config(&config_dir);
    assert!(
        !config_content.contains("laptop"),
        "Removed source still in config"
    );
    assert!(
        !source_data.exists(),
        "Synced source data should have been purged"
    );
    tracker.end(
        "verify_removal",
        Some("Verify source removed from config"),
        start,
    );

    tracker.complete();
}

/// Test: sources remove with --purge resolves the stored source name for data cleanup.
#[test]
fn sources_remove_with_purge_case_insensitive_uses_stored_name() {
    let tracker = tracker_for("sources_remove_with_purge_case_insensitive_uses_stored_name");

    let start = tracker.start(
        "setup",
        Some("Create mixed-case config and matching data directory for purge test"),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    let source_data = cass_data_dir(&data_dir).join("remotes").join("Laptop");
    fs::create_dir_all(&source_data).unwrap();
    fs::write(source_data.join("session.jsonl"), "test data").unwrap();

    let sync_status_path = cass_data_dir(&data_dir).join("sync_status.json");
    fs::create_dir_all(sync_status_path.parent().unwrap()).unwrap();
    fs::write(
        &sync_status_path,
        r#"{
  "sources": {
    "Laptop": {
      "last_sync": 1234567890,
      "last_result": "success",
      "files_synced": 1,
      "bytes_transferred": 9,
      "duration_ms": 12
    }
  }
}"#,
    )
    .unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "Laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create mixed-case config and matching data directory for purge test"),
        start,
    );

    let start = tracker.start(
        "run_sources_remove_purge",
        Some("Remove mixed-case source with lowercase filter and --purge"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "remove", "laptop", "--purge", "-y"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env_remove("CASS_DATA_DIR")
        .output()
        .expect("sources remove --purge command");
    tracker.end(
        "run_sources_remove_purge",
        Some("Remove mixed-case source with lowercase filter and --purge"),
        start,
    );

    let start = tracker.start(
        "verify_removal",
        Some("Verify mixed-case source config and mirror data were removed"),
    );
    assert!(
        output.status.success(),
        "sources remove --purge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let config_content = read_sources_config(&config_dir);
    assert!(
        !config_content.contains("name = \"Laptop\""),
        "Removed source still in config"
    );
    assert!(
        !source_data.exists(),
        "Stored-name mirror directory should have been purged"
    );
    let sync_status_content = fs::read_to_string(&sync_status_path).expect("read sync status");
    assert!(
        !sync_status_content.contains("\"Laptop\""),
        "Removed source should have been pruned from sync status"
    );
    tracker.end(
        "verify_removal",
        Some("Verify mixed-case source config and mirror data were removed"),
        start,
    );

    tracker.complete();
}

/// Test: interactive remove prompt shows the canonical stored source name.
#[test]
fn sources_remove_prompt_uses_stored_name_case_insensitive() {
    let tracker = tracker_for("sources_remove_prompt_uses_stored_name_case_insensitive");

    let start = tracker.start("setup", Some("Create config with mixed-case source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "Laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with mixed-case source"), start);

    let start = tracker.start(
        "run_sources_remove_cancelled",
        Some("Run interactive remove with lowercase filter and cancel it"),
    );
    let mut cmd = tracker.cass_std_command();
    cmd.args(["sources", "remove", "laptop"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn sources remove command");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(b"n\n")
        .expect("write cancel confirmation");
    let output = child.wait_with_output().expect("wait for sources remove");
    tracker.end(
        "run_sources_remove_cancelled",
        Some("Run interactive remove with lowercase filter and cancel it"),
        start,
    );

    let start = tracker.start(
        "verify_prompt",
        Some("Verify prompt used the stored canonical source name"),
    );
    assert!(
        output.status.success(),
        "cancelled remove should exit successfully: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Remove source 'Laptop' from configuration?"),
        "Expected canonical stored name in prompt, got: {stdout}"
    );
    assert!(
        stdout.contains("Cancelled."),
        "Expected cancellation output: {stdout}"
    );
    tracker.end(
        "verify_prompt",
        Some("Verify prompt used the stored canonical source name"),
        start,
    );

    tracker.complete();
}

// =============================================================================
// sources doctor tests
// =============================================================================

/// Test: sources doctor with no sources configured.
#[test]
fn sources_doctor_no_sources() {
    let tracker = tracker_for("sources_doctor_no_sources");

    let start = tracker.start("setup", Some("Create empty config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    tracker.end("setup", Some("Create empty config directory"), start);

    let start = tracker.start(
        "run_sources_doctor",
        Some("Run sources doctor with no sources"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "doctor"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources doctor command");
    tracker.end(
        "run_sources_doctor",
        Some("Run sources doctor with no sources"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify no sources message"));
    // Should succeed but indicate no sources
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No") && stdout.contains("sources"),
        "Expected no sources message, got: {stdout}"
    );
    tracker.end("verify_output", Some("Verify no sources message"), start);

    tracker.complete();
}

/// Test: sources doctor --json outputs valid JSON.
#[test]
fn sources_doctor_json() {
    let tracker = tracker_for("sources_doctor_json");

    let start = tracker.start(
        "setup",
        Some("Create config with one source for doctor JSON"),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with one source for doctor JSON"),
        start,
    );

    let start = tracker.start("run_sources_doctor_json", Some("Run sources doctor --json"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "doctor", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources doctor --json command");
    tracker.end(
        "run_sources_doctor_json",
        Some("Run sources doctor --json"),
        start,
    );

    let start = tracker.start(
        "verify_json",
        Some("Verify JSON array with laptop diagnostics"),
    );
    // Should output valid JSON (even if connectivity fails). Bead uojcg.8.6:
    // the envelope is now the source-doctor health report (flattened: explicit
    // per-source state + safe next command + mutation_free) plus the detailed
    // raw checks under `diagnostics`.
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");

    assert!(
        json.is_object(),
        "Expected source-doctor health object, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(json["schema_version"], 1, "stable schema version");
    assert_eq!(json["mutation_free"], true, "diagnosis is read-only");

    let sources = json["sources"]
        .as_array()
        .expect("sources array in health report");
    assert_eq!(sources.len(), 1, "Expected one source in health report");
    assert_eq!(sources[0]["source_id"], "laptop");
    assert!(
        sources[0]["state"].is_string(),
        "each source carries an explicit doctor state"
    );
    assert_eq!(json["summary"]["total"], 1, "summary counts the source");

    let diagnostics = json["diagnostics"]
        .as_array()
        .expect("diagnostics array of raw checks");
    assert_eq!(
        diagnostics.len(),
        1,
        "raw checks retained under diagnostics"
    );
    assert_eq!(diagnostics[0]["source_id"], "laptop");
    tracker.end(
        "verify_json",
        Some("Verify JSON array with laptop diagnostics"),
        start,
    );

    tracker.complete();
}

/// Test: sources doctor --source filters to specific source.
#[test]
fn sources_doctor_single_source() {
    let tracker = tracker_for("sources_doctor_single_source");

    let start = tracker.start("setup", Some("Create config with two sources"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources]]
name = "workstation"
type = "ssh"
host = "dev@work.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with two sources"), start);

    let start = tracker.start(
        "run_sources_doctor_filtered",
        Some("Run doctor filtered to laptop"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "doctor", "--source", "laptop", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources doctor --source command");
    tracker.end(
        "run_sources_doctor_filtered",
        Some("Run doctor filtered to laptop"),
        start,
    );

    let start = tracker.start(
        "verify_filtered_output",
        Some("Verify only laptop in output"),
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");

    // Bead uojcg.8.6: filtered output contains only the laptop source, in the
    // health report's `sources` array (each entry keyed by `source_id`).
    let sources = json["sources"]
        .as_array()
        .expect("sources array in health report");
    assert_eq!(sources.len(), 1, "Should only have one source in output");
    assert_eq!(sources[0]["source_id"], "laptop");
    assert_eq!(json["summary"]["total"], 1);
    tracker.end(
        "verify_filtered_output",
        Some("Verify only laptop in output"),
        start,
    );

    tracker.complete();
}

/// Bead uojcg.8.6: `sources doctor --json` classifies an unreachable remote into
/// an explicit *unreached* state (never folded into healthy), offers a
/// preservation-safe (non-destructive) next command, reports the diagnosis as
/// mutation-free, and in fact does not rewrite the sources config.
#[test]
fn sources_doctor_health_unreachable_is_mutation_free_and_safe() {
    let tracker = tracker_for("sources_doctor_health_unreachable_is_mutation_free_and_safe");

    let start = tracker.start("setup", Some("Config with an unreachable remote"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    // `.invalid` is a reserved TLD (RFC 6761): DNS resolution always fails, so
    // the host is deterministically unreachable in any environment.
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "retired-laptop"
type = "ssh"
host = "user@retired-laptop.invalid"
paths = ["~/.claude/projects"]
"#,
    );

    let before = read_sources_config(&config_dir);
    tracker.end("setup", Some("Config with an unreachable remote"), start);

    let start = tracker.start("run", Some("Run sources doctor --json"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "doctor", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()
        .expect("sources doctor --json command");
    tracker.end("run", Some("Run sources doctor --json"), start);

    let start = tracker.start("verify", Some("Verify unreached classification + safety"));
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");

    assert_eq!(json["mutation_free"], true, "diagnosis must be read-only");

    let sources = json["sources"].as_array().expect("sources array");
    assert_eq!(sources.len(), 1, "one source diagnosed");
    let entry = &sources[0];
    assert_eq!(entry["source_id"], "retired-laptop");
    assert_eq!(
        entry["host_reached"], false,
        "an unreachable host must not be reported as reached"
    );
    let state = entry["state"].as_str().expect("explicit state string");
    assert!(
        matches!(state, "unreachable" | "timeout" | "auth_denied"),
        "unreachable host must classify as an unreached state, got {state}"
    );

    // Unreached is counted in its own bucket, never as healthy.
    assert_eq!(json["summary"]["unreached"], 1, "counted as unreached");
    assert_eq!(json["summary"]["healthy"], 0, "never folded into healthy");

    // The offered next command is preservation-safe (never destructive).
    let next = entry["safe_next_command"]
        .as_str()
        .expect("safe next command for an unreached host");
    let lower = next.to_ascii_lowercase();
    for needle in [
        "--delete",
        "rm -rf",
        "rm -r ",
        "prune",
        "shred",
        "--remove-source-files",
    ] {
        assert!(
            !lower.contains(needle),
            "safe next command must not be destructive: {next:?}"
        );
    }
    tracker.end(
        "verify",
        Some("Verify unreached classification + safety"),
        start,
    );

    // Mutation-free in fact: the config file is byte-identical after the run.
    let after = read_sources_config(&config_dir);
    assert_eq!(
        before, after,
        "sources doctor must not rewrite sources.toml"
    );

    tracker.complete();
}

/// Bead uojcg.8.7: `sources doctor --json` only runs the bounded remote
/// binary/platform probe against a host it actually reached. For an unreachable
/// host it must NOT claim a `cass_version` (the binary was never probed) and must
/// NOT classify the host as `cass_missing`/`old_cass` — the transport failure
/// dominates. The host's platform identity stays present regardless, and the
/// diagnosis remains mutation-free.
#[test]
fn sources_doctor_unreachable_omits_unprobed_remote_binary_8_7() {
    let tracker = tracker_for("sources_doctor_unreachable_omits_unprobed_remote_binary_8_7");

    let start = tracker.start("setup", Some("Config with an unreachable remote"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    // `.invalid` (RFC 6761) never resolves: the host is deterministically
    // unreachable, so the bounded cass/platform probe must be skipped entirely.
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "retired-laptop"
type = "ssh"
host = "user@retired-laptop.invalid"
paths = ["~/.claude/projects"]
"#,
    );

    let before = read_sources_config(&config_dir);
    tracker.end("setup", Some("Config with an unreachable remote"), start);

    let start = tracker.start("run", Some("Run sources doctor --json"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "doctor", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .output()
        .expect("sources doctor --json command");
    tracker.end("run", Some("Run sources doctor --json"), start);

    let start = tracker.start("verify", Some("Verify no remote-binary overclaim"));
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");

    assert_eq!(json["mutation_free"], true, "diagnosis must be read-only");

    // The transport failure dominates: never a binary-derived state.
    let entry = &json["sources"].as_array().expect("sources array")[0];
    let state = entry["state"].as_str().expect("explicit state string");
    assert!(
        matches!(state, "unreachable" | "timeout" | "auth_denied"),
        "an unreachable host must not be classified by an unprobed binary, got {state}"
    );

    // The diagnostics host_report must NOT carry a cass_version: an unreachable
    // host is never binary-probed, so claiming one would be an overclaim.
    let host_report = &json["diagnostics"].as_array().expect("diagnostics array")[0]["host_report"];
    assert!(
        host_report.get("cass_version").is_none(),
        "unreachable host must not report a probed cass_version: {host_report}"
    );
    // Host identity (platform) is always present, even for an unreachable host.
    assert!(
        host_report["platform"].is_object(),
        "platform identity must be present regardless of reachability"
    );
    tracker.end("verify", Some("Verify no remote-binary overclaim"), start);

    // Mutation-free in fact: the config is byte-identical after the run.
    assert_eq!(
        before,
        read_sources_config(&config_dir),
        "sources doctor must not rewrite sources.toml"
    );

    tracker.complete();
}

/// A deliberately slow external-probe fixture drives the real binary past a
/// one-millisecond fleet budget. Both robot and human surfaces must stop
/// honestly, identify every skipped source, preserve all evidence byte-for-byte,
/// and return a bounded partial diagnosis instead of hanging.
#[test]
fn sources_doctor_budget_exhaustion_is_bounded_explicit_and_mutation_free() {
    let tracker =
        tracker_for("sources_doctor_budget_exhaustion_is_bounded_explicit_and_mutation_free");

    let setup_start = tracker.start(
        "setup",
        Some("Create two-source fixture with a probe slower than the total budget"),
    );
    let tmp = tempfile::TempDir::new().expect("create source-doctor budget fixture");
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).expect("create config directory");
    fs::create_dir_all(&data_dir).expect("create data directory");
    let archive_path = data_dir.join("agent_search.db");
    let sync_status_path = data_dir.join("sync_status.json");
    let first_mirror_dir = data_dir.join("remotes").join("budget-first").join("mirror");
    let second_mirror_dir = data_dir
        .join("remotes")
        .join("budget-second")
        .join("mirror");
    fs::create_dir_all(&first_mirror_dir).expect("create first source mirror");
    fs::create_dir_all(&second_mirror_dir).expect("create second source mirror");
    fs::write(&archive_path, b"pre-existing archive evidence\n")
        .expect("write archive evidence sentinel");
    fs::write(
        &sync_status_path,
        serde_json::to_vec_pretty(&serde_json::json!({ "sources": {} }))
            .expect("serialize sync-status evidence"),
    )
    .expect("write sync-status evidence sentinel");
    let first_mirror_marker = first_mirror_dir.join("retained-first.jsonl");
    let second_mirror_marker = second_mirror_dir.join("retained-second.jsonl");
    fs::write(&first_mirror_marker, b"retained first mirror evidence\n")
        .expect("write first mirror evidence sentinel");
    fs::write(&second_mirror_marker, b"retained second mirror evidence\n")
        .expect("write second mirror evidence sentinel");
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "budget-first"
type = "ssh"
host = "fixture@budget.test"
paths = ["~/.claude/projects"]

[[sources]]
name = "budget-second"
type = "ssh"
host = "fixture@budget.test"
paths = ["~/.codex/sessions"]
"#,
    );
    let probe_path = tmp.path().join("source-doctor-budget-probe.json");
    fs::write(
        &probe_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "host": "fixture@budget.test",
            "os": "Linux",
            "cass_version": env!("CARGO_PKG_VERSION"),
            "remote_path": "nonempty",
            "delay_ms": 5,
        }))
        .expect("serialize source-doctor budget probe"),
    )
    .expect("write source-doctor budget probe");
    let config_path = config_dir.join("cass/sources.toml");
    let config_before = fs::read(&config_path).expect("read source config before diagnosis");
    let probe_before = fs::read(&probe_path).expect("read probe before diagnosis");
    let archive_before = fs::read(&archive_path).expect("read archive evidence before diagnosis");
    let sync_status_before =
        fs::read(&sync_status_path).expect("read sync-status evidence before diagnosis");
    let first_mirror_before =
        fs::read(&first_mirror_marker).expect("read first mirror evidence before diagnosis");
    let second_mirror_before =
        fs::read(&second_mirror_marker).expect("read second mirror evidence before diagnosis");
    let data_members_before =
        directory_membership(&data_dir).expect("list data directory before diagnosis");
    let first_mirror_members_before =
        directory_membership(&first_mirror_dir).expect("list first mirror before diagnosis");
    let second_mirror_members_before =
        directory_membership(&second_mirror_dir).expect("list second mirror before diagnosis");
    tracker.end(
        "setup",
        Some("Create two-source fixture with a probe slower than the total budget"),
        setup_start,
    );

    let robot_start = tracker.start(
        "robot_budget",
        Some("Run real sources doctor JSON surface with a one-millisecond budget"),
    );
    let wall_start = std::time::Instant::now();
    let mut robot_cmd = tracker.cass_std_command();
    robot_cmd
        .args([
            "sources",
            "doctor",
            "--json",
            "--budget-ms",
            "1",
            "--per-host-budget-ms",
            "20",
        ])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
        .env("CASS_FLEET_PER_HOST_BUDGET_MS", "60000")
        .env("CASS_FLEET_BUDGET_MS", "60000")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1");
    let robot_output = util::timeout::spawn_with_timeout_or_diag(
        robot_cmd,
        "sources_doctor_budget_robot",
        Some(&data_dir),
        std::time::Duration::from_secs(5),
    );
    let robot_wall = wall_start.elapsed();
    tracker.end(
        "robot_budget",
        Some("Run real sources doctor JSON surface with a one-millisecond budget"),
        robot_start,
    );
    assert_eq!(
        robot_output.status.code(),
        Some(1),
        "budget-exhausted diagnosis must be non-healthy; stdout={}; stderr={}",
        String::from_utf8_lossy(&robot_output.stdout),
        String::from_utf8_lossy(&robot_output.stderr)
    );
    assert!(
        robot_wall < std::time::Duration::from_secs(5),
        "source doctor exceeded the E2E hard bound: {robot_wall:?}"
    );
    assert!(
        robot_output.stdout.len() < 256 * 1024 && robot_output.stderr.len() < 256 * 1024,
        "bounded diagnosis emitted unbounded output: stdout={} stderr={}",
        robot_output.stdout.len(),
        robot_output.stderr.len()
    );

    let verify_robot_start = tracker.start(
        "verify_robot",
        Some("Verify partial JSON truthfully reports timeout and skipped work"),
    );
    let payload: Value =
        serde_json::from_slice(&robot_output.stdout).expect("budget output must be valid JSON");
    assert_eq!(payload["mutation_free"], true);
    assert_eq!(payload["budget"]["budget_ms"], 1);
    assert_eq!(payload["budget"]["timed_out"], true);
    assert!(
        payload["budget"]["elapsed_ms"]
            .as_u64()
            .is_some_and(|elapsed| elapsed < 1_000),
        "budget accounting must remain bounded: {}",
        payload["budget"]
    );
    assert_eq!(
        payload["budget"]["recommended_next_probe"],
        "cass sources list --json"
    );
    let skipped = payload["budget"]["skipped_sections"]
        .as_array()
        .expect("skipped source list");
    for source in ["budget-first", "budget-second"] {
        assert!(
            skipped
                .iter()
                .any(|entry| entry == &Value::String(format!("source:{source}"))),
            "budget output must name skipped source {source}: {payload}"
        );
    }
    let sources = payload["sources"].as_array().expect("health sources array");
    assert_eq!(sources.len(), 2);
    assert!(
        sources.iter().all(|source| {
            source["state"] == "timeout"
                && source["host_reached"] == false
                && source["connection_error"]
                    .as_str()
                    .is_some_and(|error| error.contains("timed out"))
        }),
        "every uncompleted source must be an explicit timeout: {payload}"
    );
    let diagnostics = payload["diagnostics"]
        .as_array()
        .expect("raw diagnostics array");
    assert_eq!(diagnostics.len(), 2);
    assert!(diagnostics.iter().all(|diagnostic| {
        diagnostic["host_report"]["status"] == "timed-out"
            && diagnostic["host_report"]["timed_out"] == true
    }));
    tracker.end(
        "verify_robot",
        Some("Verify partial JSON truthfully reports timeout and skipped work"),
        verify_robot_start,
    );

    let human_start = tracker.start(
        "human_budget",
        Some("Run human surface and verify parity with the robot timeout contract"),
    );
    let mut human_cmd = tracker.cass_std_command();
    human_cmd
        .args([
            "sources",
            "doctor",
            "--budget-ms",
            "1",
            "--per-host-budget-ms",
            "20",
        ])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
        .env("CASS_FLEET_PER_HOST_BUDGET_MS", "60000")
        .env("CASS_FLEET_BUDGET_MS", "60000")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1");
    let human_output = util::timeout::spawn_with_timeout_or_diag(
        human_cmd,
        "sources_doctor_budget_human",
        Some(&data_dir),
        std::time::Duration::from_secs(5),
    );
    tracker.end(
        "human_budget",
        Some("Run human surface and verify parity with the robot timeout contract"),
        human_start,
    );
    assert_eq!(human_output.status.code(), Some(1));
    let human = String::from_utf8(human_output.stdout).expect("human output is UTF-8");
    for expected in [
        "Checking source: budget-first",
        "Checking source: budget-second",
        "State codes: source=timeout host=timed-out",
        "Budget:",
        "skipped: source:budget-first, source:budget-second",
        "Next bounded probe: cass sources list --json",
    ] {
        assert!(
            human.contains(expected),
            "human timeout output missing {expected:?}: {human}"
        );
    }

    let mutation_start = tracker.start(
        "verify_mutation_free",
        Some("Prove config, probe, and data membership remained byte-identical"),
    );
    assert_eq!(
        fs::read(&config_path).expect("read source config after diagnosis"),
        config_before
    );
    assert_eq!(
        fs::read(&probe_path).expect("read probe after diagnosis"),
        probe_before
    );
    assert_eq!(
        fs::read(&archive_path).expect("read archive evidence after diagnosis"),
        archive_before
    );
    assert_eq!(
        fs::read(&sync_status_path).expect("read sync-status evidence after diagnosis"),
        sync_status_before
    );
    assert_eq!(
        fs::read(&first_mirror_marker).expect("read first mirror evidence after diagnosis"),
        first_mirror_before
    );
    assert_eq!(
        fs::read(&second_mirror_marker).expect("read second mirror evidence after diagnosis"),
        second_mirror_before
    );
    assert_eq!(
        directory_membership(&data_dir).expect("list data directory after diagnosis"),
        data_members_before
    );
    assert_eq!(
        directory_membership(&first_mirror_dir).expect("list first mirror after diagnosis"),
        first_mirror_members_before
    );
    assert_eq!(
        directory_membership(&second_mirror_dir).expect("list second mirror after diagnosis"),
        second_mirror_members_before
    );
    tracker.end(
        "verify_mutation_free",
        Some("Prove config, probe, and data membership remained byte-identical"),
        mutation_start,
    );
    tracker.complete();
}

/// The slow-probe seam is intentionally tiny and test-only. Reject an
/// excessive delay before any network operation, and preserve both the source
/// configuration and the fixture that caused the error.
#[test]
fn sources_doctor_rejects_unbounded_fixture_delay_before_network_or_mutation() {
    let tracker =
        tracker_for("sources_doctor_rejects_unbounded_fixture_delay_before_network_or_mutation");

    let tmp = tempfile::TempDir::new().expect("create invalid-delay fixture root");
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).expect("create config directory");
    fs::create_dir_all(&data_dir).expect("create data directory");
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "bounded-fixture"
type = "ssh"
host = "fixture@bounded.test"
paths = ["~/.claude/projects"]
"#,
    );
    let probe_path = tmp.path().join("invalid-delay.json");
    fs::write(
        &probe_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "host": "fixture@bounded.test",
            "os": "Linux",
            "cass_version": env!("CARGO_PKG_VERSION"),
            "remote_path": "nonempty",
            "delay_ms": 101,
        }))
        .expect("serialize invalid-delay probe"),
    )
    .expect("write invalid-delay probe");
    let config_path = config_dir.join("cass/sources.toml");
    let config_before = fs::read(&config_path).expect("read config before invalid probe");
    let probe_before = fs::read(&probe_path).expect("read invalid probe before command");
    let data_members_before =
        directory_membership(&data_dir).expect("list data before invalid probe");

    let start = tracker.start(
        "reject",
        Some("Run real binary and reject delay above the fixed fixture ceiling"),
    );
    let mut cmd = tracker.cass_std_command();
    cmd.args(["sources", "doctor", "--json"])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1");
    let output = util::timeout::spawn_with_timeout_or_diag(
        cmd,
        "sources_doctor_invalid_delay",
        Some(&data_dir),
        std::time::Duration::from_secs(5),
    );
    tracker.end(
        "reject",
        Some("Run real binary and reject delay above the fixed fixture ceiling"),
        start,
    );
    assert!(
        !output.status.success(),
        "invalid fixture delay must fail closed"
    );
    let rendered = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        rendered.contains("delay_ms") && rendered.contains("100"),
        "error must identify the bounded field and ceiling: {rendered}"
    );
    assert_eq!(
        fs::read(&config_path).expect("read config after invalid probe"),
        config_before
    );
    assert_eq!(
        fs::read(&probe_path).expect("read invalid probe after command"),
        probe_before
    );
    assert_eq!(
        directory_membership(&data_dir).expect("list data after invalid probe"),
        data_members_before
    );
    tracker.complete();
}

#[derive(Clone, Copy)]
enum ReachableDoctorSyncFixture {
    None,
    Failed,
    FutureSuccessful,
}

#[derive(Clone, Copy)]
struct ReachableDoctorScenario {
    expected_state: &'static str,
    cass_version: Option<&'static str>,
    remote_path: &'static str,
    local_mirror_nonempty: bool,
    sync: ReachableDoctorSyncFixture,
}

fn prove_reachable_source_doctor_scenario(
    command_env: &E2eCommandEnvironment,
    fixture_root: &Path,
    scenario: ReachableDoctorScenario,
) -> Result<(), String> {
    let case_root = fixture_root.join(scenario.expected_state);
    let config_dir = case_root.join("config");
    let data_dir = case_root.join("data");
    let mirror_dir = data_dir
        .join("remotes")
        .join("fixture-source")
        .join("mirror");
    fs::create_dir_all(&config_dir)
        .map_err(|err| format!("{}: create config dir: {err}", scenario.expected_state))?;
    fs::create_dir_all(&mirror_dir)
        .map_err(|err| format!("{}: create mirror dir: {err}", scenario.expected_state))?;
    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "fixture-source"
type = "ssh"
host = "fixture@reachable.test"
paths = ["~/.claude/projects"]
"#,
    );

    let mirror_marker = mirror_dir.join("retained-session.jsonl");
    if scenario.local_mirror_nonempty {
        fs::write(&mirror_marker, b"retained source evidence\n")
            .map_err(|err| format!("{}: write mirror marker: {err}", scenario.expected_state))?;
    }

    let db_path = data_dir.join("agent_search.db");
    if matches!(scenario.sync, ReachableDoctorSyncFixture::FutureSuccessful) {
        seed_archive_conversation(&db_path, "codex", "source-doctor-stale-index");
    }
    let db_before = read_optional_bytes(&db_path)
        .map_err(|err| format!("{}: read fixture DB: {err}", scenario.expected_state))?;

    let sync_status_path = data_dir.join("sync_status.json");
    match scenario.sync {
        ReachableDoctorSyncFixture::None => {}
        ReachableDoctorSyncFixture::Failed => {
            let payload = serde_json::json!({
                "sources": {
                    "fixture-source": {
                        "last_sync": 1,
                        "last_result": { "failed": "bounded fixture failure" },
                        "files_synced": 0,
                        "bytes_transferred": 0,
                        "duration_ms": 1
                    }
                }
            });
            fs::write(
                &sync_status_path,
                serde_json::to_vec_pretty(&payload)
                    .map_err(|err| format!("serialize failed-sync fixture: {err}"))?,
            )
            .map_err(|err| format!("{}: write sync status: {err}", scenario.expected_state))?;
        }
        ReachableDoctorSyncFixture::FutureSuccessful => {
            let payload = serde_json::json!({
                "sources": {
                    "fixture-source": {
                        "last_sync": i64::MAX,
                        "last_result": "success",
                        "files_synced": 1,
                        "bytes_transferred": 1,
                        "duration_ms": 1
                    }
                }
            });
            fs::write(
                &sync_status_path,
                serde_json::to_vec_pretty(&payload)
                    .map_err(|err| format!("serialize stale-index fixture: {err}"))?,
            )
            .map_err(|err| format!("{}: write sync status: {err}", scenario.expected_state))?;
        }
    }
    let sync_before = read_optional_bytes(&sync_status_path)
        .map_err(|err| format!("{}: read sync status: {err}", scenario.expected_state))?;

    let probe_path = case_root.join("source-doctor-probe.json");
    let probe_payload = serde_json::json!({
        "host": "fixture@reachable.test",
        "os": "Linux",
        "cass_version": scenario.cass_version,
        "remote_path": scenario.remote_path,
    });
    fs::write(
        &probe_path,
        serde_json::to_vec_pretty(&probe_payload)
            .map_err(|err| format!("serialize source-doctor probe: {err}"))?,
    )
    .map_err(|err| format!("{}: write probe: {err}", scenario.expected_state))?;

    let config_before = fs::read(config_dir.join("cass/sources.toml"))
        .map_err(|err| format!("{}: read config: {err}", scenario.expected_state))?;
    let probe_before = fs::read(&probe_path)
        .map_err(|err| format!("{}: read probe: {err}", scenario.expected_state))?;
    let mirror_before = read_optional_bytes(&mirror_marker)
        .map_err(|err| format!("{}: read mirror marker: {err}", scenario.expected_state))?;
    let data_members_before = directory_membership(&data_dir)
        .map_err(|err| format!("{}: list data dir: {err}", scenario.expected_state))?;
    let remotes_members_before = directory_membership(&data_dir.join("remotes"))
        .map_err(|err| format!("{}: list remotes dir: {err}", scenario.expected_state))?;
    let mirror_members_before = directory_membership(&mirror_dir)
        .map_err(|err| format!("{}: list mirror dir: {err}", scenario.expected_state))?;

    let mut cmd = command_env.cass_std_command();
    cmd.args(["sources", "doctor", "--json"])
        .current_dir(&case_root)
        .env("HOME", &case_root)
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1");
    let output = util::timeout::spawn_with_timeout_or_diag(
        cmd,
        scenario.expected_state,
        Some(&data_dir),
        std::time::Duration::from_secs(10),
    );
    let exit = output
        .status
        .code()
        .ok_or_else(|| format!("{}: cass terminated by signal", scenario.expected_state))?;
    if exit != 1 {
        return Err(format!(
            "{}: unhealthy native source state must exit 1, got exit={exit}, stdout={}, stderr={}",
            scenario.expected_state,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let payload: Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        format!(
            "{}: stdout was not JSON: {err}; stdout={}",
            scenario.expected_state,
            String::from_utf8_lossy(&output.stdout)
        )
    })?;
    let entry = payload
        .get("sources")
        .and_then(Value::as_array)
        .and_then(|sources| sources.first())
        .ok_or_else(|| format!("{}: missing sources[0]", scenario.expected_state))?;
    let state = entry.get("state").and_then(Value::as_str);
    if state != Some(scenario.expected_state) {
        return Err(format!(
            "{}: observed state {state:?}; payload={payload}",
            scenario.expected_state
        ));
    }
    if entry.get("host_reached").and_then(Value::as_bool) != Some(true)
        || payload.get("mutation_free").and_then(Value::as_bool) != Some(true)
        || payload
            .pointer("/summary/unhealthy")
            .and_then(Value::as_u64)
            != Some(1)
        || payload
            .pointer("/summary/unreached")
            .and_then(Value::as_u64)
            != Some(0)
    {
        return Err(format!(
            "{}: reachable/mutation-free summary contract failed: {payload}",
            scenario.expected_state
        ));
    }
    let local_storage = payload
        .pointer("/diagnostics/0/checks")
        .and_then(Value::as_array)
        .and_then(|checks| {
            checks
                .iter()
                .find(|check| check.get("name").and_then(Value::as_str) == Some("Local Storage"))
        })
        .ok_or_else(|| {
            format!(
                "{}: missing Local Storage diagnostic",
                scenario.expected_state
            )
        })?;
    if local_storage.get("status").and_then(Value::as_str) != Some("pass")
        || !local_storage
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| {
                message.contains("appears writable") && message.contains("no write attempted")
            })
    {
        return Err(format!(
            "{}: local storage diagnostic overclaimed its read-only probe: {local_storage}",
            scenario.expected_state
        ));
    }
    let safe_next = entry
        .get("safe_next_command")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{}: missing safe_next_command", scenario.expected_state))?;
    let safe_lower = safe_next.to_ascii_lowercase();
    if [
        "--delete",
        "rm -rf",
        "rm -r ",
        "shred",
        "--remove-source-files",
    ]
    .iter()
    .any(|needle| safe_lower.contains(needle))
    {
        return Err(format!(
            "{}: destructive safe_next_command {safe_next:?}",
            scenario.expected_state
        ));
    }

    let host_status = payload
        .pointer("/diagnostics/0/host_report/status")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{}: missing host status", scenario.expected_state))?;
    if matches!(scenario.expected_state, "cass_missing" | "old_cass") {
        let expected_host_status = if scenario.expected_state == "cass_missing" {
            "command-not-found"
        } else {
            "old-binary-skew"
        };
        let expected_root_cause = if scenario.expected_state == "cass_missing" {
            "unknown"
        } else {
            "old-binary-skew"
        };
        if host_status != expected_host_status
            || payload
                .pointer("/diagnostics/0/host_report/cass_version")
                .and_then(Value::as_str)
                != scenario.cass_version
            || payload
                .pointer("/diagnostics/0/host_report/likely_root_cause")
                .and_then(Value::as_str)
                != Some(expected_root_cause)
            || payload
                .pointer("/diagnostics/0/host_report/root_cause/family")
                .and_then(Value::as_str)
                != Some(expected_root_cause)
            || !payload
                .pointer("/diagnostics/0/host_report/recommended_action")
                .and_then(Value::as_str)
                .is_some_and(|action| !action.trim().is_empty())
        {
            return Err(format!(
                "{}: binary host report contradicts native source state: {payload}",
                scenario.expected_state
            ));
        }
    }

    let mut human_cmd = command_env.cass_std_command();
    human_cmd
        .args(["sources", "doctor"])
        .current_dir(&case_root)
        .env("HOME", &case_root)
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("CASS_DATA_DIR", &data_dir)
        .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("NO_COLOR", "1");
    let human_output = util::timeout::spawn_with_timeout_or_diag(
        human_cmd,
        &format!("{}_human", scenario.expected_state),
        Some(&data_dir),
        std::time::Duration::from_secs(10),
    );
    let human_exit = human_output.status.code().ok_or_else(|| {
        format!(
            "{} human: cass terminated by signal",
            scenario.expected_state
        )
    })?;
    if human_exit != 1 {
        return Err(format!(
            "{} human: unhealthy native source state must exit 1, got exit={human_exit}, stdout={}, stderr={}",
            scenario.expected_state,
            String::from_utf8_lossy(&human_output.stdout),
            String::from_utf8_lossy(&human_output.stderr)
        ));
    }
    let human = String::from_utf8(human_output.stdout)
        .map_err(|err| format!("{} human stdout not UTF-8: {err}", scenario.expected_state))?;
    let expected_codes = format!(
        "State codes: source={} host={host_status}",
        scenario.expected_state
    );
    if !human.contains(&expected_codes)
        || !human.contains(&format!("Next safe command: {safe_next}"))
        || !human.contains("Readiness: attention-required")
        || !human.contains("Host reached: yes")
        || !human.contains("Why: ")
    {
        return Err(format!(
            "{}: human/robot native-state parity failed; expected codes={expected_codes:?}, safe_next={safe_next:?}, stdout={human}",
            scenario.expected_state
        ));
    }

    let sync_after = read_optional_bytes(&sync_status_path)
        .map_err(|err| format!("{}: re-read sync status: {err}", scenario.expected_state))?;
    let db_after = read_optional_bytes(&db_path)
        .map_err(|err| format!("{}: re-read fixture DB: {err}", scenario.expected_state))?;
    let config_after = fs::read(config_dir.join("cass/sources.toml"))
        .map_err(|err| format!("{}: re-read config: {err}", scenario.expected_state))?;
    let probe_after = fs::read(&probe_path)
        .map_err(|err| format!("{}: re-read probe: {err}", scenario.expected_state))?;
    let mirror_after = read_optional_bytes(&mirror_marker)
        .map_err(|err| format!("{}: re-read mirror marker: {err}", scenario.expected_state))?;
    let data_members_after = directory_membership(&data_dir)
        .map_err(|err| format!("{}: re-list data dir: {err}", scenario.expected_state))?;
    let remotes_members_after = directory_membership(&data_dir.join("remotes"))
        .map_err(|err| format!("{}: re-list remotes dir: {err}", scenario.expected_state))?;
    let mirror_members_after = directory_membership(&mirror_dir)
        .map_err(|err| format!("{}: re-list mirror dir: {err}", scenario.expected_state))?;
    if !config_after.cmp(&config_before).is_eq()
        || !probe_after.cmp(&probe_before).is_eq()
        || !sync_after.cmp(&sync_before).is_eq()
        || !db_after.cmp(&db_before).is_eq()
        || !mirror_after.cmp(&mirror_before).is_eq()
        || !data_members_after.cmp(&data_members_before).is_eq()
        || !remotes_members_after.cmp(&remotes_members_before).is_eq()
        || !mirror_members_after.cmp(&mirror_members_before).is_eq()
    {
        return Err(format!(
            "{}: sources doctor mutated fixture evidence",
            scenario.expected_state
        ));
    }

    Ok(())
}

/// Bead hv29t: drive every reachable source-doctor failure state through the
/// real `cass` binary while injecting only the external SSH probe facts. The
/// live reducers still assess version skew, gather cass-owned local sync/index
/// evidence, apply preservation precedence, build the health report, and
/// serialize the robot envelope.
#[test]
fn sources_doctor_reachable_states_use_live_real_binary_reduction() -> Result<(), String> {
    let tracker = tracker_for("sources_doctor_reachable_states_use_live_real_binary_reduction");
    let command_env = tracker.command_environment();
    let scenarios = [
        ReachableDoctorScenario {
            expected_state: "cass_missing",
            cass_version: None,
            remote_path: "nonempty",
            local_mirror_nonempty: false,
            sync: ReachableDoctorSyncFixture::None,
        },
        ReachableDoctorScenario {
            expected_state: "old_cass",
            cass_version: Some("0.0.1"),
            remote_path: "nonempty",
            local_mirror_nonempty: false,
            sync: ReachableDoctorSyncFixture::None,
        },
        ReachableDoctorScenario {
            expected_state: "mirror_ahead",
            cass_version: Some(env!("CARGO_PKG_VERSION")),
            remote_path: "empty",
            local_mirror_nonempty: true,
            sync: ReachableDoctorSyncFixture::None,
        },
        ReachableDoctorScenario {
            expected_state: "mirror_behind",
            cass_version: Some(env!("CARGO_PKG_VERSION")),
            remote_path: "nonempty",
            local_mirror_nonempty: false,
            sync: ReachableDoctorSyncFixture::Failed,
        },
        ReachableDoctorScenario {
            expected_state: "stale_index",
            cass_version: Some(env!("CARGO_PKG_VERSION")),
            remote_path: "nonempty",
            local_mirror_nonempty: false,
            sync: ReachableDoctorSyncFixture::FutureSuccessful,
        },
        ReachableDoctorScenario {
            expected_state: "remote_pruned",
            cass_version: Some(env!("CARGO_PKG_VERSION")),
            remote_path: "missing",
            local_mirror_nonempty: true,
            sync: ReachableDoctorSyncFixture::Failed,
        },
        ReachableDoctorScenario {
            expected_state: "source_root_unreadable",
            cass_version: Some(env!("CARGO_PKG_VERSION")),
            remote_path: "missing",
            local_mirror_nonempty: false,
            sync: ReachableDoctorSyncFixture::None,
        },
    ];
    let tmp = tempfile::tempdir().map_err(|err| format!("create fixture root: {err}"))?;

    for scenario in scenarios {
        prove_reachable_source_doctor_scenario(&command_env, tmp.path(), scenario)?;
    }

    tracker.complete();
    Ok(())
}

// =============================================================================
// sources sync tests
// =============================================================================

/// Test: sources sync with no sources configured.
#[test]
fn sources_sync_no_sources() {
    let tracker = tracker_for("sources_sync_no_sources");

    let start = tracker.start("setup", Some("Create empty config and data directories"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    tracker.end(
        "setup",
        Some("Create empty config and data directories"),
        start,
    );

    let start = tracker.start("run_sources_sync", Some("Run sources sync with no sources"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "sync"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .output()
        .expect("sources sync command");
    tracker.end(
        "run_sources_sync",
        Some("Run sources sync with no sources"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify no sources message"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No") && stdout.contains("sources"),
        "Expected no sources message, got: {stdout}"
    );
    tracker.end("verify_output", Some("Verify no sources message"), start);

    tracker.complete();
}

/// Test: sources sync --dry-run shows what would be synced.
#[test]
fn sources_sync_dry_run() {
    let tracker = tracker_for("sources_sync_dry_run");

    let start = tracker.start("setup", Some("Create config with one source for dry-run"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with one source for dry-run"),
        start,
    );

    let start = tracker.start(
        "run_sources_sync_dry_run",
        Some("Run sources sync --dry-run"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "sync", "--dry-run"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .output()
        .expect("sources sync --dry-run command");
    tracker.end(
        "run_sources_sync_dry_run",
        Some("Run sources sync --dry-run"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify dry run mentions source"));
    // Dry run should indicate the source would be synced
    // Note: Will likely fail SSH connectivity, but should still report the source
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    assert!(
        combined.contains("laptop") || combined.contains("dry"),
        "Expected source name or dry run message, got: {combined}"
    );
    tracker.end(
        "verify_output",
        Some("Verify dry run mentions source"),
        start,
    );

    tracker.complete();
}

/// Test: sources sync --source filters to specific source.
#[test]
fn sources_sync_single_source() {
    let tracker = tracker_for("sources_sync_single_source");

    let start = tracker.start(
        "setup",
        Some("Create config with two sources for filtered sync"),
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources]]
name = "workstation"
type = "ssh"
host = "dev@work.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with two sources for filtered sync"),
        start,
    );

    let start = tracker.start(
        "run_sources_sync_filtered",
        Some("Run sync filtered to laptop"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "sync", "--source", "laptop", "--dry-run"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .output()
        .expect("sources sync --source command");
    tracker.end(
        "run_sources_sync_filtered",
        Some("Run sync filtered to laptop"),
        start,
    );

    let start = tracker.start(
        "verify_filtered_output",
        Some("Verify only laptop in output"),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    // Should only mention laptop, not workstation
    assert!(
        combined.contains("laptop"),
        "Expected laptop in output, got: {combined}"
    );
    // The source filter should work even if sync fails due to SSH
    tracker.end(
        "verify_filtered_output",
        Some("Verify only laptop in output"),
        start,
    );

    tracker.complete();
}

/// Test: sources sync --json outputs valid JSON.
#[test]
fn sources_sync_json() {
    let tracker = tracker_for("sources_sync_json");

    let start = tracker.start("setup", Some("Create config for sync JSON test"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config for sync JSON test"), start);

    let start = tracker.start(
        "run_sources_sync_json",
        Some("Run sources sync --json --dry-run"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "sync", "--json", "--dry-run"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .output()
        .expect("sources sync --json command");
    tracker.end(
        "run_sources_sync_json",
        Some("Run sources sync --json --dry-run"),
        start,
    );

    let start = tracker.start("verify_json", Some("Verify valid JSON output"));
    // Should output valid JSON even if sync fails
    if !output.stdout.is_empty() {
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("valid JSON output");

        // Should have a sources or results field
        assert!(
            json.get("sources").is_some() || json.get("results").is_some(),
            "Expected sources or results field in JSON output: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let sources = json["sources"].as_array().expect("sources should be array");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["source"], "laptop");
        assert_eq!(sources[0]["status"], "dry_run");
        assert_eq!(sources[0]["sync_decision"]["action"], "sync");
        assert_eq!(sources[0]["sync_decision"]["stale_value_score"], 100);
        assert_eq!(sources[0]["sync_decision"]["manual_override"], true);
        assert!(
            sources[0]["sync_decision"]["reasons"]
                .as_array()
                .is_some_and(|reasons| !reasons.is_empty())
        );
        let transport_decision = &sources[0]["transport_decision"];
        assert!(
            transport_decision["chosen_transport"].as_str().is_some(),
            "transport decision should name the chosen transport: {transport_decision}"
        );
        assert!(
            transport_decision["auth_source"].as_str().is_some(),
            "transport decision should name auth source: {transport_decision}"
        );
        assert!(
            transport_decision["fallback_rationale"].as_str().is_some(),
            "transport decision should explain fallback rationale: {transport_decision}"
        );
        let attempts = transport_decision["attempted_transports"]
            .as_array()
            .expect("transport attempts should be an array");
        let transports = attempts
            .iter()
            .filter_map(|attempt| attempt["transport"].as_str())
            .collect::<Vec<_>>();
        assert!(transports.contains(&"rsync"));
        assert!(transports.contains(&"wsl-rsync"));
        assert!(transports.contains(&"scp"));
        assert!(transports.contains(&"sftp"));
        assert!(
            attempts.iter().any(|attempt| attempt["status"] == "chosen"),
            "one transport attempt should be chosen: {attempts:?}"
        );
        assert!(
            attempts
                .iter()
                .all(|attempt| attempt["auth_source"].as_str().is_some()),
            "each transport attempt should record auth source: {attempts:?}"
        );
        let paths = sources[0]["paths"]
            .as_array()
            .expect("paths should be an array");
        assert!(
            paths
                .iter()
                .all(|path| path.get("failure_reason").is_some()),
            "each path should include failure_reason: {paths:?}"
        );

        let mut command = tracker.cass_assert_command();
        let env_output = command
            .args(["sources", "sync", "--dry-run"])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("XDG_DATA_HOME", &data_dir)
            .env("CASS_OUTPUT_FORMAT", "json")
            .output()
            .expect("sources sync env-json command");
        assert!(
            env_output.status.success(),
            "env-json sync failed: {}\nstderr: {}",
            env_output.status,
            String::from_utf8_lossy(&env_output.stderr)
        );
        let env_json: serde_json::Value =
            serde_json::from_slice(&env_output.stdout).expect("valid env JSON output");
        let env_sources = env_json["sources"]
            .as_array()
            .expect("env sources should be array");
        assert_eq!(env_sources.len(), 1);
        assert_eq!(env_sources[0]["sync_decision"]["manual_override"], true);
        assert!(
            env_sources[0]["transport_decision"]["chosen_transport"]
                .as_str()
                .is_some()
        );
    }
    tracker.end("verify_json", Some("Verify valid JSON output"), start);

    tracker.complete();
}

// =============================================================================
// Integration workflow tests
// =============================================================================

/// Test: Complete workflow - add, list, remove.
#[test]
fn sources_workflow_add_list_remove() {
    let tracker = tracker_for("sources_workflow_add_list_remove");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    tracker.end("setup", Some("Create temp config directory"), start);

    // 1. Add a source
    let start = tracker.start("add_source", Some("Add server source"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "add",
            "user@server.example",
            "--name",
            "server",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources add command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    tracker.end("add_source", Some("Add server source"), start);

    // 2. List sources - should show the added source
    let start = tracker.start(
        "list_sources",
        Some("List sources and verify server present"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("server"));
    tracker.end(
        "list_sources",
        Some("List sources and verify server present"),
        start,
    );

    // 3. Remove the source
    let start = tracker.start("remove_source", Some("Remove server source"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "remove", "server", "-y"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources remove command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    tracker.end("remove_source", Some("Remove server source"), start);

    // 4. List again - should be empty
    let start = tracker.start("verify_empty", Some("Verify source was removed"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("server"),
        "Source should be removed, got: {stdout}"
    );
    tracker.end("verify_empty", Some("Verify source was removed"), start);

    tracker.complete();
}

/// Test: Add multiple sources and list them.
#[test]
fn sources_multiple_add_list() {
    let tracker = tracker_for("sources_multiple_add_list");

    let start = tracker.start("setup", Some("Create temp config directory"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    tracker.end("setup", Some("Create temp config directory"), start);

    // Add first source
    let start = tracker.start("add_laptop", Some("Add laptop source"));
    tracker
        .cass_assert_command()
        .args([
            "sources",
            "add",
            "user@laptop.local",
            "--name",
            "laptop",
            "--preset",
            "macos-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end("add_laptop", Some("Add laptop source"), start);

    // Add second source
    let start = tracker.start("add_workstation", Some("Add workstation source"));
    tracker
        .cass_assert_command()
        .args([
            "sources",
            "add",
            "dev@workstation.office",
            "--name",
            "workstation",
            "--preset",
            "linux-defaults",
            "--no-test",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end("add_workstation", Some("Add workstation source"), start);

    // List all sources
    let start = tracker.start("verify_list", Some("List sources and verify both present"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "list", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources list command");

    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    let sources = json["sources"].as_array().expect("sources array");

    assert_eq!(sources.len(), 2);
    let names: Vec<&str> = sources.iter().filter_map(|s| s["name"].as_str()).collect();
    assert!(names.contains(&"laptop"));
    assert!(names.contains(&"workstation"));
    tracker.end(
        "verify_list",
        Some("List sources and verify both present"),
        start,
    );

    tracker.complete();
}

// =============================================================================
// sources mappings list tests
// =============================================================================

/// Test: sources mappings list with no mappings configured.
#[test]
fn mappings_list_empty() {
    let tracker = tracker_for("mappings_list_empty");

    let start = tracker.start("setup", Some("Create config with source but no mappings"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with source but no mappings"),
        start,
    );

    let start = tracker.start("run_mappings_list", Some("Run mappings list for laptop"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "laptop"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings list command");
    tracker.end(
        "run_mappings_list",
        Some("Run mappings list for laptop"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify empty mappings message"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No") || stdout.contains("0 mapping"),
        "Expected no mappings message, got: {stdout}"
    );
    tracker.end(
        "verify_output",
        Some("Verify empty mappings message"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings list with mappings configured.
#[test]
fn mappings_list_with_mappings() {
    let tracker = tracker_for("mappings_list_with_mappings");

    let start = tracker.start("setup", Some("Create config with source and path mapping"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user/projects"
to = "/Users/me/projects"
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with source and path mapping"),
        start,
    );

    let start = tracker.start("run_mappings_list", Some("Run mappings list for laptop"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "laptop"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings list command");
    tracker.end(
        "run_mappings_list",
        Some("Run mappings list for laptop"),
        start,
    );

    let start = tracker.start("verify_output", Some("Verify mapping paths in output"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("/home/user/projects") && stdout.contains("/Users/me/projects"),
        "Expected mapping paths in output, got: {stdout}"
    );
    tracker.end(
        "verify_output",
        Some("Verify mapping paths in output"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings list --json outputs valid JSON.
#[test]
fn mappings_list_json() {
    let tracker = tracker_for("mappings_list_json");

    let start = tracker.start("setup", Some("Create config with mapping for JSON test"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user/projects"
to = "/Users/me/projects"
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with mapping for JSON test"),
        start,
    );

    let start = tracker.start("run_mappings_list_json", Some("Run mappings list --json"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "laptop", "--json"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings list --json command");
    tracker.end(
        "run_mappings_list_json",
        Some("Run mappings list --json"),
        start,
    );

    let start = tracker.start("verify_json", Some("Verify JSON contains mappings field"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");

    assert!(
        json.get("mappings").is_some(),
        "Expected 'mappings' field in JSON"
    );
    tracker.end(
        "verify_json",
        Some("Verify JSON contains mappings field"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings list for nonexistent source.
#[test]
fn mappings_list_nonexistent_source() {
    let tracker = tracker_for("mappings_list_nonexistent_source");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    let start = tracker.start(
        "run_mappings_list",
        Some("List mappings for nonexistent source"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "nonexistent"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings list command");
    tracker.end(
        "run_mappings_list",
        Some("List mappings for nonexistent source"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify not found error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found") || stderr.contains("does not exist"),
        "Expected not found error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify not found error"), start);

    tracker.complete();
}

// =============================================================================
// sources mappings add tests
// =============================================================================

/// Test: sources mappings add basic mapping.
#[test]
fn mappings_add_basic() {
    let tracker = tracker_for("mappings_add_basic");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    let start = tracker.start("run_mappings_add", Some("Add basic path mapping"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "add",
            "laptop",
            "--from",
            "/remote/path",
            "--to",
            "/local/path",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings add command");
    tracker.end("run_mappings_add", Some("Add basic path mapping"), start);

    let start = tracker.start("verify_config", Some("Verify mapping in config file"));
    assert!(
        output.status.success(),
        "mappings add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify config was updated
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("/remote/path") && config_content.contains("/local/path"),
        "Mapping not in config: {config_content}"
    );
    tracker.end(
        "verify_config",
        Some("Verify mapping in config file"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings add with agent filter.
#[test]
fn mappings_add_with_agents() {
    let tracker = tracker_for("mappings_add_with_agents");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    let start = tracker.start("run_mappings_add", Some("Add mapping with agent filter"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "add",
            "laptop",
            "--from",
            "/opt/work",
            "--to",
            "/Volumes/Work",
            "--agents",
            "claude_code,codex",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings add command");
    tracker.end(
        "run_mappings_add",
        Some("Add mapping with agent filter"),
        start,
    );

    let start = tracker.start("verify_config", Some("Verify agent filter in config"));
    assert!(
        output.status.success(),
        "mappings add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("claude_code") || config_content.contains("agents"),
        "Agent filter not in config: {config_content}"
    );
    tracker.end(
        "verify_config",
        Some("Verify agent filter in config"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings add multiple mappings.
#[test]
fn mappings_add_multiple() {
    let tracker = tracker_for("mappings_add_multiple");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    // Add first mapping
    let start = tracker.start("add_first_mapping", Some("Add /home/user mapping"));
    tracker
        .cass_assert_command()
        .args([
            "sources",
            "mappings",
            "add",
            "laptop",
            "--from",
            "/home/user",
            "--to",
            "/Users/me",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end("add_first_mapping", Some("Add /home/user mapping"), start);

    // Add second mapping
    let start = tracker.start("add_second_mapping", Some("Add /opt/projects mapping"));
    tracker
        .cass_assert_command()
        .args([
            "sources",
            "mappings",
            "add",
            "laptop",
            "--from",
            "/opt/projects",
            "--to",
            "/Projects",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end(
        "add_second_mapping",
        Some("Add /opt/projects mapping"),
        start,
    );

    // Verify both mappings are in config
    let start = tracker.start("verify_config", Some("Verify both mappings in config"));
    let config_content = read_sources_config(&config_dir);
    assert!(
        config_content.contains("/home/user") && config_content.contains("/opt/projects"),
        "Both mappings not in config: {config_content}"
    );
    tracker.end(
        "verify_config",
        Some("Verify both mappings in config"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings add to nonexistent source.
#[test]
fn mappings_add_nonexistent_source() {
    let tracker = tracker_for("mappings_add_nonexistent_source");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    let start = tracker.start(
        "run_mappings_add",
        Some("Add mapping to nonexistent source"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "add",
            "nonexistent",
            "--from",
            "/from",
            "--to",
            "/to",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings add command");
    tracker.end(
        "run_mappings_add",
        Some("Add mapping to nonexistent source"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify not found error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found") || stderr.contains("does not exist"),
        "Expected not found error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify not found error"), start);

    tracker.complete();
}

// =============================================================================
// sources mappings remove tests
// =============================================================================

/// Test: sources mappings remove by index.
#[test]
fn mappings_remove_by_index() {
    let tracker = tracker_for("mappings_remove_by_index");

    let start = tracker.start("setup", Some("Create config with two path mappings"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user"
to = "/Users/me"

[[sources.path_mappings]]
from = "/opt/work"
to = "/Work"
"#,
    );

    tracker.end("setup", Some("Create config with two path mappings"), start);

    let start = tracker.start("run_mappings_remove", Some("Remove mapping at index 0"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "remove", "laptop", "0"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings remove command");
    tracker.end(
        "run_mappings_remove",
        Some("Remove mapping at index 0"),
        start,
    );

    let start = tracker.start(
        "verify_removal",
        Some("Verify first mapping removed, second kept"),
    );
    assert!(
        output.status.success(),
        "mappings remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // First mapping should be gone, second should remain
    let config_content = read_sources_config(&config_dir);
    assert!(
        !config_content.contains("/home/user"),
        "Removed mapping still in config"
    );
    assert!(
        config_content.contains("/opt/work"),
        "Other mapping incorrectly removed"
    );
    tracker.end(
        "verify_removal",
        Some("Verify first mapping removed, second kept"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings remove with invalid index.
#[test]
fn mappings_remove_invalid_index() {
    let tracker = tracker_for("mappings_remove_invalid_index");

    let start = tracker.start("setup", Some("Create config with one path mapping"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user"
to = "/Users/me"
"#,
    );

    tracker.end("setup", Some("Create config with one path mapping"), start);

    let start = tracker.start(
        "run_mappings_remove",
        Some("Remove mapping at invalid index 99"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "remove", "laptop", "99"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings remove command");
    tracker.end(
        "run_mappings_remove",
        Some("Remove mapping at invalid index 99"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify index out of range error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("index") || stderr.contains("out of") || stderr.contains("range"),
        "Expected index error, got: {stderr}"
    );
    tracker.end(
        "verify_error",
        Some("Verify index out of range error"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings remove from empty mappings list.
#[test]
fn mappings_remove_from_empty() {
    let tracker = tracker_for("mappings_remove_from_empty");

    let start = tracker.start("setup", Some("Create config with no mappings"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with no mappings"), start);

    let start = tracker.start(
        "run_mappings_remove",
        Some("Remove from empty mappings list"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "remove", "laptop", "0"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings remove command");
    tracker.end(
        "run_mappings_remove",
        Some("Remove from empty mappings list"),
        start,
    );

    let start = tracker.start("verify_error", Some("Verify empty mappings error"));
    assert!(
        !output.status.success(),
        "command should have failed but succeeded with: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no mapping") || stderr.contains("empty") || stderr.contains("index"),
        "Expected no mappings error, got: {stderr}"
    );
    tracker.end("verify_error", Some("Verify empty mappings error"), start);

    tracker.complete();
}

// =============================================================================
// sources mappings test tests
// =============================================================================

/// Test: sources mappings test with matching path.
#[test]
fn mappings_test_match() {
    let tracker = tracker_for("mappings_test_match");

    let start = tracker.start("setup", Some("Create config with path mapping"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user/projects"
to = "/Users/me/projects"
"#,
    );

    tracker.end("setup", Some("Create config with path mapping"), start);

    let start = tracker.start("run_mappings_test", Some("Test path that matches mapping"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "test",
            "laptop",
            "/home/user/projects/myapp/src/main.rs",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings test command");
    tracker.end(
        "run_mappings_test",
        Some("Test path that matches mapping"),
        start,
    );

    let start = tracker.start("verify_rewritten_path", Some("Verify path was rewritten"));
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("/Users/me/projects/myapp/src/main.rs"),
        "Expected rewritten path, got: {stdout}"
    );
    tracker.end(
        "verify_rewritten_path",
        Some("Verify path was rewritten"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings test with non-matching path.
#[test]
fn mappings_test_no_match() {
    let tracker = tracker_for("mappings_test_no_match");

    let start = tracker.start("setup", Some("Create config with path mapping"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user/projects"
to = "/Users/me/projects"
"#,
    );

    tracker.end("setup", Some("Create config with path mapping"), start);

    let start = tracker.start(
        "run_mappings_test",
        Some("Test path that does not match mapping"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "test",
            "laptop",
            "/opt/other/path/file.rs",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings test command");
    tracker.end(
        "run_mappings_test",
        Some("Test path that does not match mapping"),
        start,
    );

    let start = tracker.start(
        "verify_unchanged_path",
        Some("Verify path unchanged or no match"),
    );
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Path should be unchanged or indicate no match
    assert!(
        stdout.contains("/opt/other/path/file.rs") || stdout.contains("no match"),
        "Expected unchanged path or no match, got: {stdout}"
    );
    tracker.end(
        "verify_unchanged_path",
        Some("Verify path unchanged or no match"),
        start,
    );

    tracker.complete();
}

/// Test: sources mappings test with agent filter.
#[test]
fn mappings_test_with_agent() {
    let tracker = tracker_for("mappings_test_with_agent");

    let start = tracker.start("setup", Some("Create config with agent-filtered mapping"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/user"
to = "/Users/me"
agents = ["claude_code"]
"#,
    );

    tracker.end(
        "setup",
        Some("Create config with agent-filtered mapping"),
        start,
    );

    // Test with matching agent
    let start = tracker.start(
        "run_mappings_test",
        Some("Test mapping with matching agent"),
    );
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "test",
            "laptop",
            "/home/user/file.rs",
            "--agent",
            "claude_code",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("sources mappings test command");
    tracker.end(
        "run_mappings_test",
        Some("Test mapping with matching agent"),
        start,
    );

    let start = tracker.start(
        "verify_rewritten_path",
        Some("Verify path rewritten for matching agent"),
    );
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("/Users/me/file.rs"),
        "Expected rewritten path for matching agent, got: {stdout}"
    );
    tracker.end(
        "verify_rewritten_path",
        Some("Verify path rewritten for matching agent"),
        start,
    );

    tracker.complete();
}

// =============================================================================
// mappings workflow integration test
// =============================================================================

/// Test: Complete mappings workflow - add, list, test, remove.
#[test]
fn mappings_workflow_complete() {
    let tracker = tracker_for("mappings_workflow_complete");

    let start = tracker.start("setup", Some("Create config with laptop source"));
    let tmp = tempfile::TempDir::new().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    create_sources_config(
        &config_dir,
        r#"
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects"]
"#,
    );

    tracker.end("setup", Some("Create config with laptop source"), start);

    // 1. Add a mapping
    let start = tracker.start("add_mapping", Some("Add path mapping"));
    tracker
        .cass_assert_command()
        .args([
            "sources",
            "mappings",
            "add",
            "laptop",
            "--from",
            "/remote/path",
            "--to",
            "/local/path",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end("add_mapping", Some("Add path mapping"), start);

    // 2. List mappings - should show the added mapping
    let start = tracker.start("list_mappings", Some("List mappings and verify added"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "laptop"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("list command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("/remote/path"));
    tracker.end(
        "list_mappings",
        Some("List mappings and verify added"),
        start,
    );

    // 3. Test the mapping
    let start = tracker.start("test_mapping", Some("Test path rewriting"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args([
            "sources",
            "mappings",
            "test",
            "laptop",
            "/remote/path/subdir/file.rs",
        ])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("test command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("/local/path/subdir/file.rs"));
    tracker.end("test_mapping", Some("Test path rewriting"), start);

    // 4. Remove the mapping
    let start = tracker.start("remove_mapping", Some("Remove the mapping"));
    tracker
        .cass_assert_command()
        .args(["sources", "mappings", "remove", "laptop", "0"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .assert()
        .success();
    tracker.end("remove_mapping", Some("Remove the mapping"), start);

    // 5. List again - should be empty
    let start = tracker.start("verify_empty", Some("Verify mapping was removed"));
    let mut command = tracker.cass_assert_command();
    let output = command
        .args(["sources", "mappings", "list", "laptop"])
        .env("XDG_CONFIG_HOME", &config_dir)
        .output()
        .expect("list command");
    assert!(
        output.status.success(),
        "command failed: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // After removal, should show "No path mappings" message
    assert!(
        stdout.contains("No") || !stdout.contains("/remote/path"),
        "Mapping should be removed, got: {stdout}"
    );
    tracker.end("verify_empty", Some("Verify mapping was removed"), start);

    tracker.complete();
}

/// `cass sources doctor` reports problems in `sources.toml` itself that no
/// per-host probe can see (bead uojcg.8.5). With no sync transport on PATH an
/// ssh source cannot sync: that is an error and the doctor exits non-zero. A
/// `.sources.toml.tmp.*` left beside the config by an interrupted write is a
/// separate warning, reported only when the file exists.
#[test]
#[cfg(unix)]
fn sources_doctor_reports_config_problems_the_host_probes_cannot_see() {
    let tracker = tracker_for("sources_doctor_reports_config_problems_the_host_probes_cannot_see");
    let diagnose = |leftover_temp: bool| -> (Option<i32>, Value) {
        let tmp = tempfile::TempDir::new().expect("create fixture");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let empty_bin = tmp.path().join("bin");
        for dir in [&config_dir, &data_dir, &empty_bin] {
            fs::create_dir_all(dir).expect("create fixture directory");
        }
        create_sources_config(
            &config_dir,
            r#"
[[sources]]
name = "box"
type = "ssh"
host = "fixture@box.test"
paths = ["~/.claude/projects"]

[[sources.path_mappings]]
from = "/home/fixture/projects"
to = "/work/projects"
"#,
        );
        if leftover_temp {
            fs::write(config_dir.join("cass/.sources.toml.tmp.4242"), b"partial")
                .expect("write interrupted-write leftover");
        }
        let probe_path = tmp.path().join("probe.json");
        fs::write(
            &probe_path,
            serde_json::to_vec(&serde_json::json!({
                "host": "fixture@box.test",
                "os": "Linux",
                "cass_version": env!("CARGO_PKG_VERSION"),
                "remote_path": "nonempty",
                "delay_ms": 0,
            }))
            .expect("serialize probe"),
        )
        .expect("write probe");
        let mut cmd = tracker.cass_std_command();
        cmd.args(["sources", "doctor", "--json"])
            .current_dir(tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("CASS_DATA_DIR", &data_dir)
            .env("PATH", &empty_bin)
            .env("CASS_TEST_SOURCES_DOCTOR_PROBE", &probe_path)
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("NO_COLOR", "1");
        let output = util::timeout::spawn_with_timeout_or_diag(
            cmd,
            "sources_doctor_config_validation",
            Some(&data_dir),
            std::time::Duration::from_secs(30),
        );
        let json = serde_json::from_slice::<Value>(&output.stdout);
        assert!(
            json.is_ok(),
            "sources doctor --json stdout must be JSON; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.code(), json.expect("checked above"))
    };
    let kinds = |report: &Value| -> Vec<String> {
        report["config_validation"]["issues"]
            .as_array()
            .map(|issues| {
                issues
                    .iter()
                    .filter_map(|issue| issue["kind"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    let (code, report) = diagnose(false);
    assert_eq!(report["config_validation"]["source_count"], 1, "{report}");
    assert_eq!(report["config_validation"]["valid"], false, "{report}");
    assert_eq!(kinds(&report), ["missing_transport_tool"], "{report}");
    assert_eq!(code, Some(1), "an unusable configuration is not healthy");

    let (code, report) = diagnose(true);
    let found = kinds(&report);
    assert!(
        found.iter().any(|kind| kind == "missing_transport_tool")
            && found.iter().any(|kind| kind == "concurrent_setup_race"),
        "{report}"
    );
    assert_eq!(code, Some(1));
    tracker.complete();
}

/// GH #520, end to end: `sources sync` keeps only a configured path's
/// basename inside its safe-name container (`~/.factory/sessions` arrives as
/// `<container>/sessions`). Factory, Vibe, Prime, Gemini and Cursor recognise
/// a store by its parent chain, so they indexed nothing from such a mirror.
/// The real binary indexes a mirror laid out exactly that way: every agent
/// must index, each marker must be searchable, and a second index must not
/// add or rekey a conversation.
#[test]
fn gh520_remote_mirrors_index_structural_agents_end_to_end() {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::sources::sync::path_to_safe_dirname;
    use std::collections::BTreeSet;

    let tracker = tracker_for("gh520_remote_mirrors_index_structural_agents_end_to_end");
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    let home = root.join("home");
    let config = root.join("config");
    let data = root.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".env"), "").unwrap();

    let paths = [
        "~/.claude/projects",
        "~/.codex/sessions",
        "~/.pi/agent/sessions",
        "~/.factory/sessions",
        "~/.vibe/logs/session",
        "~/.prime/agent/sessions",
        "~/.gemini/tmp",
        "~/.config/Cursor/User",
    ];
    create_sources_config(
        &config,
        &format!(
            "[[sources]]\nname = \"laptop\"\ntype = \"ssh\"\nhost = \"operator@laptop\"\npaths = {}\n",
            serde_json::to_string(&paths).unwrap()
        ),
    );

    // The layout every sync method produces: <container>/<basename>/...
    let mirror = data.join("remotes/laptop/mirror");
    let container = |path: &str| mirror.join(path_to_safe_dirname(path));
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let copy_tree = |from: &Path, to: &Path| {
        for entry in walkdir::WalkDir::new(from) {
            let entry = entry.unwrap();
            let target = to.join(entry.path().strip_prefix(from).unwrap());
            if entry.file_type().is_dir() {
                fs::create_dir_all(&target).unwrap();
            } else {
                fs::copy(entry.path(), &target).unwrap();
            }
        }
    };
    let write = |path: std::path::PathBuf, lines: &[String]| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, lines.join("\n") + "\n").unwrap();
    };
    copy_tree(
        &fixtures.join("claude_code_real/projects"),
        &container("~/.claude/projects").join("projects"),
    );
    copy_tree(
        &fixtures.join("codex_real/sessions"),
        &container("~/.codex/sessions").join("sessions"),
    );
    copy_tree(
        &fixtures.join("pi_agent/sessions"),
        &container("~/.pi/agent/sessions").join("sessions"),
    );
    write(
        container("~/.factory/sessions").join("sessions/-home-operator-proj/fac-520.jsonl"),
        &[
            r#"{"type":"session_start","id":"fac-520","title":"Factory mirror","owner":"operator","cwd":"/home/operator/proj"}"#.into(),
            r#"{"type":"message","timestamp":"2026-10-01T10:00:00Z","message":{"role":"user","content":"factorymirrorprobe question"}}"#.into(),
            r#"{"type":"message","timestamp":"2026-10-01T10:00:05Z","message":{"role":"assistant","content":"factory answer"}}"#.into(),
        ],
    );
    write(
        container("~/.vibe/logs/session").join("session/vibe-520/messages.jsonl"),
        &[
            r#"{"role":"user","content":"vibemirrorprobe question","timestamp":"2026-10-01T10:00:00.000Z"}"#.into(),
            r#"{"role":"assistant","content":"vibe answer","timestamp":"2026-10-01T10:00:05.000Z"}"#.into(),
        ],
    );
    write(
        container("~/.prime/agent/sessions")
            .join("sessions/2026-10-01T10-00-00-000Z_0192aa11-0000-7000-8000-000000000520.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"0192aa11-0000-7000-8000-000000000520","timestamp":"2026-10-01T10:00:00.000Z","cwd":"/home/operator/proj"}"#.into(),
            r#"{"type":"message","id":"aaaa0001","parentId":null,"timestamp":"2026-10-01T10:00:01.000Z","message":{"role":"user","content":"primemirrorprobe question"}}"#.into(),
            r#"{"type":"message","id":"aaaa0002","parentId":"aaaa0001","timestamp":"2026-10-01T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"prime answer"}]}}"#.into(),
        ],
    );
    write(
        container("~/.gemini/tmp").join("tmp/hash520/chats/session-520.json"),
        &[serde_json::json!({
            "sessionId": "gemini-520",
            "projectHash": "hash520",
            "startTime": "2026-10-01T10:00:00Z",
            "lastUpdated": "2026-10-01T10:05:00Z",
            "messages": [
                {"type": "user", "content": "geminimirrorprobe question", "timestamp": "2026-10-01T10:00:00Z"},
                {"type": "model", "content": "gemini answer", "timestamp": "2026-10-01T10:01:00Z"}
            ]
        })
        .to_string()],
    );
    {
        let db_path = container("~/.config/Cursor/User").join("User/globalStorage/state.vscdb");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn =
            coding_agent_search::franken_sync::Connection::open(db_path.to_string_lossy().as_ref())
                .unwrap();
        conn.execute("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            coding_agent_search::franken_sync::params![
                "composerData:cursor-520",
                r#"{"text":"cursormirrorprobe question"}"#
            ],
        )
        .unwrap();
    }

    let command = || {
        let mut command = tracker.cass_std_command();
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", root.join("xdg"))
            .env("CASS_DATA_DIR", &data)
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728")
            .current_dir(&home);
        tracker.command_environment().apply_to_std(&mut command);
        command
    };
    let run = |args: &[&str]| {
        let output = command().args(args).output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let index = |args: &[&str]| {
        let (code, stdout, stderr) = run(args);
        assert_eq!(code, Some(0), "{args:?}\nstdout={stdout}\nstderr={stderr}");
    };
    let rows = || -> BTreeSet<(String, Option<String>)> {
        let storage = FrankenStorage::open_readonly(&data.join("agent_search.db")).unwrap();
        storage
            .raw()
            .query(
                "SELECT a.slug, c.external_id FROM conversations c \
                 JOIN agents a ON a.id = c.agent_id WHERE c.source_id = 'laptop'",
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get_typed::<String>(0).unwrap(),
                    row.get_typed::<Option<String>>(1).unwrap(),
                )
            })
            .collect()
    };
    let conversation_count = || -> i64 {
        let storage = FrankenStorage::open_readonly(&data.join("agent_search.db")).unwrap();
        storage
            .raw()
            .query_row_map(
                "SELECT COUNT(*) FROM conversations WHERE source_id = 'laptop'",
                &[],
                |row| row.get_typed(0),
            )
            .unwrap()
    };
    let hits = |marker: &str| -> usize {
        let (code, stdout, stderr) = run(&[
            "search",
            marker,
            "--robot",
            "--mode",
            "lexical",
            "--no-daemon",
        ]);
        assert_eq!(code, Some(0), "search {marker}\nstderr={stderr}");
        let payload: Value = serde_json::from_str(&stdout).unwrap();
        payload["hits"].as_array().unwrap().len()
    };

    index(&["index", "--full", "--json"]);
    let first = rows();
    eprintln!("gh520 indexed: {first:?}");
    let slugs: BTreeSet<String> = first.iter().map(|(slug, _)| slug.clone()).collect();
    for slug in [
        "claude_code",
        "codex",
        "pi_agent",
        "factory",
        "vibe",
        "prime_agent",
        "gemini",
        "cursor",
    ] {
        assert!(slugs.contains(slug), "{slug} missing: {first:?}");
    }
    for marker in [
        "factorymirrorprobe",
        "vibemirrorprobe",
        "primemirrorprobe",
        "geminimirrorprobe",
        "cursormirrorprobe",
    ] {
        assert!(hits(marker) > 0, "{marker} not searchable");
    }
    assert_eq!(conversation_count(), i64::try_from(first.len()).unwrap());

    // Each conversation belongs to the agent whose store its file was synced
    // from. Before mx520 the Claude connector also claimed the Factory, Pi,
    // Prime and Gemini files, and Pi claimed the Prime file.
    let expected_agent: std::collections::BTreeMap<String, &str> = [
        ("~/.claude/projects", "claude_code"),
        ("~/.codex/sessions", "codex"),
        ("~/.pi/agent/sessions", "pi_agent"),
        ("~/.factory/sessions", "factory"),
        ("~/.vibe/logs/session", "vibe"),
        ("~/.prime/agent/sessions", "prime_agent"),
        ("~/.gemini/tmp", "gemini"),
        ("~/.config/Cursor/User", "cursor"),
    ]
    .into_iter()
    .map(|(path, agent)| (path_to_safe_dirname(path), agent))
    .collect();
    let attributions: Vec<(String, String)> = {
        let storage = FrankenStorage::open_readonly(&data.join("agent_search.db")).unwrap();
        storage
            .raw()
            .query(
                "SELECT a.slug, c.source_path FROM conversations c \
                 JOIN agents a ON a.id = c.agent_id WHERE c.source_id = 'laptop'",
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get_typed::<String>(0).unwrap(),
                    row.get_typed::<String>(1).unwrap(),
                )
            })
            .collect()
    };
    let misattributed: Vec<&(String, String)> = attributions
        .iter()
        .filter(|(agent, source_path)| {
            let container = Path::new(source_path)
                .strip_prefix(&mirror)
                .ok()
                .and_then(|relative| relative.components().next())
                .map(|component| component.as_os_str().to_string_lossy().into_owned());
            container.and_then(|container| expected_agent.get(&container).copied())
                != Some(agent.as_str())
        })
        .collect();
    assert!(
        misattributed.is_empty(),
        "conversations attributed to the wrong agent: {misattributed:?}"
    );

    // A second, incremental index re-reads the remote roots: it must find the
    // same conversations under the same identities, with no duplicate rows.
    index(&["index", "--json"]);
    assert_eq!(
        rows(),
        first,
        "a second index changed remote conversation identity"
    );
    assert_eq!(conversation_count(), i64::try_from(first.len()).unwrap());
    tracker.complete();
}

#[test]
fn sources_reingest_recovers_wrapped_cline_and_cursor_database() {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::sources::sync::path_to_safe_dirname;

    let tracker = tracker_for("sources_reingest_recovers_wrapped_cline_and_cursor_database");
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    let data = root.path().join("data");
    fs::create_dir_all(&home).unwrap();

    let cline = "~/Library/Application Support/Cursor/User/globalStorage/saoudrizwan.claude-dev";
    let cursor = "~/Library/Application Support/Cursor/User/globalStorage/state.vscdb";
    create_sources_config(
        &config,
        &format!(
            "[[sources]]\nname = 'laptop'\ntype = 'ssh'\nhost = 'laptop.invalid'\npaths = [{cline:?}, {cursor:?}]\n"
        ),
    );
    let mirror = data.join("remotes/laptop/mirror");
    let task = mirror
        .join(path_to_safe_dirname(cline))
        .join("saoudrizwan.claude-dev/tasks/1785542400000");
    fs::create_dir_all(&task).unwrap();
    fs::write(
        task.join("ui_messages.json"),
        r#"[{"type":"say","say":"text","ts":1785542400000,"text":"clinefidelityneedle"}]"#,
    )
    .unwrap();

    let db = mirror
        .join(path_to_safe_dirname(cursor))
        .join("state.vscdb");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/cursor/headers_only_workspace_project_dir.json"
    ))
    .unwrap();
    {
        let conn =
            coding_agent_search::franken_sync::Connection::open(db.to_string_lossy().into_owned())
                .unwrap();
        conn.execute("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        let rows = std::iter::once((&fixture["composer_key"], &fixture["composer_data"])).chain(
            fixture["bubble_rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (&row["key"], &row["value"])),
        );
        for (key, value) in rows {
            conn.execute_compat(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                coding_agent_search::franken_sync::params![
                    key.as_str().unwrap(),
                    serde_json::to_string(value).unwrap(),
                ],
            )
            .unwrap();
        }
    }

    for _ in 0..2 {
        let mut cmd = tracker.cass_std_command();
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("CASS_DATA_DIR", &data)
            .env("CASS_RAW_MIRROR", "0")
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728")
            .current_dir(&home);
        tracker.command_environment().apply_to_std(&mut cmd);
        let output = cmd
            .args([
                "sources",
                "reingest",
                "--from-mirror",
                "--source",
                "laptop",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let db = data.join("agent_search.db");
    let connection = coding_agent_search::franken_sync::compat::open_with_flags(
        db.to_str().unwrap(),
        coding_agent_search::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let records: Vec<(String, String, i64)> = connection
        .query_map_collect(
            "SELECT a.slug,c.source_id,count(*) FROM conversations c JOIN agents a ON a.id=c.agent_id GROUP BY 1,2 ORDER BY 1",
            &[],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .unwrap();
    assert_eq!(
        records,
        [
            ("cline".into(), "laptop".into(), 1),
            ("cursor".into(), "laptop".into(), 1)
        ]
    );
    tracker.complete();
}
