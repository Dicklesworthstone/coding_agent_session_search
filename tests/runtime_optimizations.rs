//! `cass health --json` reports what the vector search does, and names the
//! switches that ask for something it does not do.
//!
//! These tests spawn fresh cass processes, because the variables are read once
//! per process.

use assert_cmd::Command;
use serial_test::serial;
use std::path::PathBuf;

fn fresh_data_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("cass-yvv7r-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("tempdir create");
    dir
}

/// Run `cass health --json` with the given env vars (key/value pairs).
/// `data_dir` is set automatically; the caller passes additional CASS_*
/// vars under test.
fn cass_health_with_env(data_dir: &PathBuf, env_pairs: &[(&str, &str)]) -> serde_json::Value {
    let mut cmd = Command::cargo_bin("cass").expect("cass binary built");
    cmd.arg("health").arg("--json");
    for name in [
        "CASS_SIMD_DOT",
        "CASS_PARALLEL_SEARCH",
        "CASS_F16_PRECONVERT",
        "FRANKENSEARCH_PARALLEL_SEARCH",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("CASS_DATA_DIR", data_dir);
    for (k, v) in env_pairs {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("cass health --json runs");
    // health may exit 1 if the data dir is fresh; we still get JSON on stdout.
    let stdout = String::from_utf8(output.stdout).expect("cass health --json produces UTF-8");
    eprintln!(
        "[runtime_optimizations_test] data_dir={:?} env={env_pairs:?} exit={} stdout_len={}",
        data_dir,
        output.status.code().unwrap_or(-1),
        stdout.len()
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("cass health --json must emit valid JSON; err={e}; stdout was: {stdout}")
    })
}

fn switches(simd_dot: bool, parallel: bool, preconvert: bool, source: &str) -> serde_json::Value {
    serde_json::json!({
        "simd_dot": simd_dot,
        "parallel_search": parallel,
        "preconvert_f16": preconvert,
        "config_source": source,
    })
}

/// The warnings that name a switch. A fresh directory may add others.
fn switch_warnings(health: &serde_json::Value) -> Vec<&str> {
    health["warnings"]
        .as_array()
        .expect("health must list its warnings")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter(|warning| warning.starts_with("CASS_"))
        .collect()
}

#[test]
#[serial]
fn health_reports_the_search_as_it_is_without_any_switch() {
    let health = cass_health_with_env(&fresh_data_dir("default"), &[]);
    assert_eq!(
        health["runtime_optimizations"],
        switches(true, true, false, "default")
    );
    assert!(switch_warnings(&health).is_empty());
}

#[test]
#[serial]
fn cass_parallel_search_turns_parallel_scans_off_and_wins_over_the_engine_variable() {
    let dir = fresh_data_dir("parallel");
    for (env, parallel) in [
        (vec![("CASS_PARALLEL_SEARCH", "0")], false),
        (vec![("FRANKENSEARCH_PARALLEL_SEARCH", "0")], false),
        (
            vec![
                ("CASS_PARALLEL_SEARCH", "on"),
                ("FRANKENSEARCH_PARALLEL_SEARCH", "0"),
            ],
            true,
        ),
        (
            vec![
                ("CASS_PARALLEL_SEARCH", "No"),
                ("FRANKENSEARCH_PARALLEL_SEARCH", "1"),
            ],
            false,
        ),
    ] {
        let health = cass_health_with_env(&dir, &env);
        assert_eq!(
            health["runtime_optimizations"],
            switches(true, parallel, false, "env"),
            "{env:?}"
        );
        assert!(switch_warnings(&health).is_empty(), "{env:?}");
    }
}

/// These two were reported as switched although nothing had changed.
#[test]
#[serial]
fn switches_without_effect_are_reported_as_such() {
    let dir = fresh_data_dir("no-effect");
    let health = cass_health_with_env(
        &dir,
        &[("CASS_SIMD_DOT", "off"), ("CASS_F16_PRECONVERT", "1")],
    );
    assert_eq!(
        health["runtime_optimizations"],
        switches(true, true, false, "default")
    );
    let warnings = switch_warnings(&health);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("CASS_SIMD_DOT has no effect"));
    assert!(warnings[1].starts_with("CASS_F16_PRECONVERT has no effect"));

    // Asking for what happens anyway needs no warning.
    let health = cass_health_with_env(
        &dir,
        &[("CASS_SIMD_DOT", "1"), ("CASS_F16_PRECONVERT", "0")],
    );
    assert!(switch_warnings(&health).is_empty());
}

#[test]
#[serial]
fn an_unknown_value_is_ignored_and_named() {
    let health = cass_health_with_env(
        &fresh_data_dir("unknown"),
        &[("CASS_PARALLEL_SEARCH", "banana")],
    );
    assert_eq!(
        health["runtime_optimizations"],
        switches(true, true, false, "default")
    );
    let warnings = switch_warnings(&health);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("CASS_PARALLEL_SEARCH has an unknown value"));
}
