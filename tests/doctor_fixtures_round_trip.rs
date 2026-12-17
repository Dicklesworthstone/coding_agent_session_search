//! Exercise recovery from a saved doctor journal in separate cass processes.
//! These fixtures start after the original mutation. They do not establish
//! that doctor can diagnose or fix the underlying provider failure.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};
use util::e2e_log::PhaseTracker;

mod util;

const RUN: &str = "2026-10-30T00-00-00Z__123abc";

#[test]
fn fixture_layout_one_subdir_per_fm() -> Result<()> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/doctor_fixtures");
    let mut count = 0;
    for entry in fs::read_dir(fixtures)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = entry.file_name();
            let id = name.to_str().context("invalid fixture name")?;
            ensure!(id.starts_with("fm-"), "invalid fixture ID {id}");
            let spec = fs::read_to_string(entry.path().join("README.md"))?;
            ensure!(spec.contains(id), "missing fixture contract for {id}");
            count += 1;
        }
    }
    ensure!(count >= 27, "missing doctor fixture directories");
    Ok(())
}

#[test]
fn fixture_readme_exists_with_round_trip_contract() -> Result<()> {
    let readme = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/doctor_fixtures/README.md");
    let body = fs::read_to_string(readme)?;
    ensure!(body.contains("Round-trip contract"));
    ensure!(body.contains("byte-identical"));
    ensure!(body.contains("cass doctor undo"));
    Ok(())
}

fn exercise_undo(
    case: &str,
    file: &str,
    original: &[u8],
    backup: Option<&[u8]>,
    after: Option<&[u8]>,
    current: Option<&[u8]>,
    refusal: Option<(i32, &str)>,
) -> Result<()> {
    let tracker = PhaseTracker::new("doctor_fixtures_round_trip", case);
    let home = tempfile::tempdir()?;
    let data = home.path().join("cass-data");
    let run = data.join("doctor/runs").join(RUN);
    let backups = run.join("backups");
    fs::create_dir_all(&backups)?;
    let target = data.join(file);
    let saved = backups.join(file);
    if let Some(bytes) = backup {
        fs::write(&saved, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&saved, fs::Permissions::from_mode(0o400))?;
        }
    }
    if let Some(bytes) = current {
        ensure!(bytes != original);
        fs::write(&target, bytes)?;
    }
    let digest = |bytes: &[u8]| blake3::hash(bytes).to_hex().to_string();
    let record = json!({
        "kind": "mutation", "fm_id": case, "run_id": RUN, "path": target,
        "op": if after.is_some() { "write" } else { "quarantine" },
        "before_blake3": digest(original), "after_blake3": after.map(digest),
        "started_at_ms": 1, "ended_at_ms": 2
    });
    let journal = run.join("actions.jsonl");
    let mut log = fs::File::create_new(&journal)?;
    writeln!(log, "{record}")?;
    log.sync_all()?;
    drop(log);
    let recorded = fs::read(&journal)?;
    let env = tracker
        .command_environment()
        .with_home(home.path())
        .with_codex_home(home.path().join(".codex"));
    let invoke = |flag: &str, expected: i32| -> Result<Value> {
        let started = Instant::now();
        let out = env
            .cass_assert_command()
            .current_dir(home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .args(["doctor", flag, RUN, "--data-dir"])
            .arg(&data)
            .arg("--json")
            .timeout(Duration::from_secs(30))
            .output()?;
        let bytes = if out.stdout.is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
        let response: Value = serde_json::from_slice(bytes)?;
        eprintln!(
            "{}",
            json!({"fixture":case,"command":flag,"run_id":RUN,"exit":out.status.code(),
                "elapsed_ms":started.elapsed().as_millis(),"expected_exit":expected,
                "preimage":digest(original),"error_kind":response.pointer("/error/kind"),
                "steps":response.pointer("/undo_receipt/steps_succeeded")})
        );
        ensure!(out.status.code() == Some(expected), "{case} {flag} exit");
        ensure!(fs::read(&journal)? == recorded, "original journal changed");
        if let Some(bytes) = backup {
            ensure!(fs::read(&saved)? == bytes);
        } else {
            ensure!(!saved.try_exists()?);
        }
        Ok(response)
    };
    let check_current = || -> Result<()> {
        if let Some(bytes) = current {
            ensure!(fs::read(&target)? == bytes);
        } else {
            ensure!(!target.try_exists()?);
        }
        Ok(())
    };
    let diff = invoke("--diff", 0)?;
    ensure!(diff["target_run"]["run_id"] == RUN);
    ensure!(diff["summary"]["total_mutations"] == 1);
    ensure!(fs::read_dir(data.join("doctor/runs"))?.count() == 1);
    check_current()?;
    if let Some((code, kind)) = refusal {
        let error = invoke("--undo", code)?;
        ensure!(error["error"]["kind"] == kind);
        check_current()?;
    } else {
        let report = invoke("--undo", 0)?;
        let receipt = report.get("undo_receipt").context("missing undo receipt")?;
        ensure!(receipt["original_run_id"] == RUN);
        ensure!(receipt["steps_total"] == 1 && receipt["steps_succeeded"] == 1);
        ensure!(receipt["steps_failed"] == 0 && receipt["steps_skipped"] == 0);
        ensure!(fs::read(&target)? == original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(target.metadata()?.permissions().mode() & 0o777 == 0o400);
        }
        if after.is_none() {
            let again = invoke("--undo", 0)?;
            ensure!(
                again
                    .pointer("/undo_receipt/steps/0/action_taken")
                    .and_then(Value::as_str)
                    == Some("noop-already-idempotent-restored")
            );
            ensure!(fs::read(&target)? == original);
        }
    }
    tracker.complete();
    Ok(())
}

#[test]
fn fixture_round_trip_for_pass1_foundation() -> Result<()> {
    let original = b"original_setting=true\n";
    let after = b"replaced_setting=false\n";
    exercise_undo(
        "fm-pass1-foundation",
        "config.toml",
        original,
        Some(original),
        Some(after),
        Some(after),
        None,
    )
}

#[test]
fn quarantined_tui_state_is_restored_once() -> Result<()> {
    let original = br#"{"version":2,"saved_views":[{"name":"#;
    exercise_undo(
        "fm-tui-state-json-corrupt",
        "tui_state.json",
        original,
        Some(original),
        None,
        None,
        None,
    )
}

#[test]
fn stale_wal_restore_refuses_a_new_generation_or_unverified_backup() -> Result<()> {
    let original = b"orphaned WAL header";
    let run = |backup: Option<&[u8]>, current: Option<&[u8]>, refusal| {
        exercise_undo(
            "fm-storage-stale-wal-shm",
            "agent_search.db-wal",
            original,
            backup,
            None,
            current,
            refusal,
        )
    };
    run(Some(original), None, None)?;
    run(
        Some(original),
        Some(b"new WAL generation"),
        Some((4, "refused-unsafe")),
    )?;
    run(Some(b"changed backup"), None, Some((3, "repair-failure")))?;
    run(None, None, Some((13, "not-found")))
}
