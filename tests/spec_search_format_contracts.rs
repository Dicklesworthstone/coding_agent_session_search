//! INV-cass-11: `cass search --robot-format jsonl|compact`
//! emits output that satisfies the format's canonical line/JSON contract.
//!
//! Agents consume these streaming formats by splitting on newlines and parsing
//! each line. The contract that matters, independent of the volatile `_meta`
//! payload, is:
//!
//!   - `jsonl`:   every non-empty stdout line is independently valid JSON.
//!   - `compact`: stdout is exactly one line of valid JSON.
//!
//! Both invariants are corpus-independent, verified against the checked-in
//! search-demo fixture with a deliberately non-matching query for a
//! deterministic 0-hit envelope. They do NOT freeze the `_meta` content,
//! which is heavily host/time-dependent (host parallelism, loadavg, elapsed_ms,
//! age_seconds, paths, timestamps) and inappropriate to lock at the line-shape
//! level. The existing `golden_robot_json` harness owns content goldens via
//! `scrub_robot_json`.

use std::error::Error;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use clap::Parser;
use coding_agent_search::{Cli, Commands, search::query::SearchMode};
use tempfile::TempDir;
use walkdir::WalkDir;

mod util;

type TestResult = Result<(), Box<dyn Error>>;

fn test_error(message: impl Into<String>) -> Box<dyn Error> {
    std::io::Error::other(message.into()).into()
}

fn ensure(condition: bool, message: impl Into<String>) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(test_error(message))
    }
}

fn safe_fixture_destination(dst_root: &Path, rel: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let mut dst = dst_root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => dst.push(part),
            _ => return Err(test_error("fixture path escaped source root")),
        }
    }
    Ok(dst)
}

/// Copy the checked-in search-demo fixture into a fresh temp data-dir so the
/// test reads from an isolated, byte-identical copy of the canonical DB +
/// lexical index (mirrors `tests/golden_robot_json::isolated_search_demo_data`).
fn copy_search_demo_fixture(test_home: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("search_demo_data");
    let dst_root = test_home.join("search_demo_data");
    for entry in WalkDir::new(&src) {
        let entry = entry?;
        // Machine-local frankensqlite namespace lock sidecars (created by
        // any local run that opens the fixture DB) must not reach the
        // clone: their foreign lock state fails the copied DB's open.
        if entry
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.ends_with("-fsqlite-ns-gate") || name.ends_with("-fsqlite-ns-use")
            })
        {
            continue;
        }
        let rel = entry.path().strip_prefix(&src)?;
        let dst = safe_fixture_destination(&dst_root, rel)?;
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dst)?;
        } else {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &dst)?;
        }
    }
    // The lexical checkpoint intentionally binds a generation to its source
    // database. This isolated copy is byte-identical except for location, so
    // rewrite only that copied locator; otherwise the production robot
    // no-repair guard correctly refuses the mismatch before search begins.
    let copied_db_path = dst_root.join("agent_search.db");
    for entry in WalkDir::new(dst_root.join("index")) {
        let entry = entry?;
        if entry.file_type().is_file()
            && entry.file_name() == std::ffi::OsStr::new(".lexical-rebuild-state.json")
        {
            let mut checkpoint: serde_json::Value =
                serde_json::from_slice(&fs::read(entry.path())?)?;
            checkpoint["db"]["db_path"] =
                serde_json::Value::String(copied_db_path.display().to_string());
            fs::write(entry.path(), serde_json::to_vec_pretty(&checkpoint)?)?;
        }
    }
    Ok(dst_root)
}

/// Run `cass search <args>` against the seeded fixture and return stdout.
fn run_search(data_dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .args(["--color=never", "search"])
        .args(args)
        .args(["--data-dir", data_dir.to_str().ok_or("non-utf8 path")?])
        .output()?;
    if !output.status.success() {
        return Err(test_error(format!(
            "cass search exited with {:?}; stderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Keep the human deadline probes independent of the operator's output format,
/// search defaults and test hooks. An explicit data directory and strict reads
/// keep all timed work on the admitted fixture.
fn human_read_only_search_command(data_dir: &Path, config_root: &Path) -> Command {
    let mut command = Command::new(util::cass_bin());
    command
        .current_dir(config_root)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("XDG_CONFIG_HOME", config_root)
        .env("RUST_LOG", "off")
        .args([
            "--color=never",
            "search",
            "hello",
            "--no-maintenance",
            "--no-daemon",
            "--limit",
            "1",
            "--data-dir",
        ])
        .arg(data_dir);
    for variable in [
        "CASS_OUTPUT_FORMAT",
        "TOON_DEFAULT_FORMAT",
        "CASS_DB_PATH",
        "CASS_SEARCH_TIMEOUT_MS",
        "CASS_SEARCH_TIMEOUT",
        "CASS_SEARCH_BUDGET_MS",
        "CASS_SEARCH_MODE",
        "CASS_SEMANTIC_EMBEDDER",
        "CASS_QUILL_QUERY_FUEL_BUDGET",
        "CASS_TEST_SEARCH_SLOW_MS",
        "CASS_TEST_SEARCH_SETUP_SLOW_MS",
        "CASS_TEST_SEARCH_SEMANTIC_SETUP_SLOW_MS",
        "CASS_TEST_SEARCH_DIRECT_SEMANTIC_SETUP_SLOW_MS",
        "CASS_TEST_SEARCH_RERANK_SLOW_MS",
        "CASS_TEST_SEARCH_META_SLOW_MS",
        "CASS_TEST_SEARCH_TRUST_SLOW_MS",
        "CASS_TEST_SEMANTIC_DISPATCH_BUDGET_PHASE",
    ] {
        command.env_remove(variable);
    }
    command
}

/// Calibrate against the same real archive before injecting a slow operation.
/// This keeps the query-stage cases from accidentally timing out in setup on a
/// slow debug host, while still distinguishing a deadline from a completed stall.
fn human_search_deadline_budget(
    data_dir: &Path,
    config_root: &Path,
) -> Result<(u64, u64), Box<dyn Error>> {
    let started = Instant::now();
    let output = human_read_only_search_command(data_dir, config_root)
        .args(["--mode", "lexical", "--display", "lines"])
        .timeout(Duration::from_secs(90))
        .output()?;
    let baseline_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    ensure(
        output.status.success() && !output.stdout.is_empty(),
        format!(
            "human search deadline fixture must produce real hits before timing: status={}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    let budget_ms = baseline_ms.saturating_mul(3).max(2_000);
    Ok((budget_ms, budget_ms.saturating_mul(3)))
}

#[test]
fn human_search_deadlines_bound_setup_and_query_for_every_timeout_source() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    util::prepare_copied_search_fixture(&data_dir)?;
    let (budget_ms, stall_ms) = human_search_deadline_budget(&data_dir, tmp.path())?;

    for delay in ["CASS_TEST_SEARCH_SETUP_SLOW_MS", "CASS_TEST_SEARCH_SLOW_MS"] {
        for (source, display) in [
            ("flag", None),
            ("env", Some("table")),
            ("alias", Some("lines")),
            ("config", Some("markdown")),
        ] {
            let config_root = tmp.path().join(format!("{delay}-{source}"));
            fs::create_dir_all(&config_root)?;
            let mut command = human_read_only_search_command(&data_dir, &config_root);
            command
                .args(["--mode", "lexical"])
                .env(delay, stall_ms.to_string())
                .timeout(Duration::from_millis(stall_ms.saturating_mul(2)));
            if let Some(display) = display {
                command.args(["--display", display]);
            }
            match source {
                "flag" => {
                    command.args(["--timeout", &budget_ms.to_string()]);
                }
                "env" => {
                    command.env("CASS_SEARCH_TIMEOUT_MS", budget_ms.to_string());
                }
                "alias" => {
                    command.env("CASS_SEARCH_TIMEOUT", budget_ms.to_string());
                }
                "config" => {
                    fs::create_dir_all(config_root.join("cass"))?;
                    fs::write(
                        config_root.join("cass/cass.toml"),
                        format!("[search]\ntimeout_ms = {budget_ms}\n"),
                    )?;
                }
                _ => unreachable!("fixed timeout sources"),
            }
            let started = Instant::now();
            let output = command.output()?;
            let wall_time = started.elapsed();
            let stderr = String::from_utf8_lossy(&output.stderr);
            ensure(
                output.status.code() == Some(10),
                format!(
                    "{source} deadline during {delay} must return timeout, not successful results: status={}; stderr={stderr}",
                    output.status
                ),
            )?;
            ensure(
                output.stdout.is_empty(),
                format!("{source} deadline during {delay} emitted incomplete human results"),
            )?;
            ensure(
                stderr.contains("timed out")
                    && stderr.contains("Hint:")
                    && !stderr.contains("No results found"),
                format!("{source} deadline during {delay} lost timeout guidance: {stderr}"),
            )?;
            ensure(
                wall_time < Duration::from_millis(budget_ms.saturating_mul(2)),
                format!(
                    "{source} {budget_ms}ms deadline waited for the {stall_ms}ms {delay} stall: {wall_time:?}"
                ),
            )?;
        }
    }
    Ok(())
}

#[test]
fn human_search_explicit_zero_timeout_overrides_a_positive_default() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    util::prepare_copied_search_fixture(&data_dir)?;
    let started = Instant::now();
    let output = human_read_only_search_command(&data_dir, tmp.path())
        .env("CASS_SEARCH_TIMEOUT_MS", "1")
        .env("CASS_TEST_SEARCH_SLOW_MS", "150")
        .args(["--timeout", "0", "--mode", "lexical", "--display", "lines"])
        .timeout(Duration::from_secs(90))
        .output()?;
    ensure(
        output.status.success() && !output.stdout.is_empty(),
        format!(
            "--timeout 0 must disable the positive default and return hits: status={}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    ensure(
        started.elapsed() >= Duration::from_millis(150),
        "zero-timeout positive control did not execute the slow search",
    )
}

#[test]
fn robot_search_binds_query_identity_and_never_credits_missing_rerankers() -> TestResult {
    use coding_agent_search::search::{embedder::Embedder, hash_embedder::HashEmbedder};
    use serde_json::Value;

    let tmp = TempDir::new()?;
    let data = tmp.path().join("archive");
    let root = tmp.path().join(".factory/sessions/-tmp-example");
    fs::create_dir_all(&root)?;
    fs::write(
        root.join("example.jsonl"),
        concat!(
            r#"{"type":"session_start","id":"example","title":"Example","owner":"test","cwd":"/tmp/example"}"#,
            "\n",
            r#"{"type":"message","timestamp":"2026-01-01T00:00:00Z","message":{"role":"assistant","content":"hello orchard"}}"#,
            "\n"
        ),
    )?;
    let index = Command::new(util::cass_bin())
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("XDG_CONFIG_HOME", tmp.path())
        .env_remove("CASS_DB_PATH")
        .args([
            "index",
            "--full",
            "--semantic",
            "--embedder",
            "hash",
            "--json",
            "--data-dir",
        ])
        .arg(&data)
        .output()?;
    ensure(index.status.success(), "failed to index hash control")?;
    let expected = HashEmbedder::default().identity()?.fingerprint();
    for mode in ["semantic", "hybrid"] {
        let result = human_read_only_search_command(&data, tmp.path())
            .args(["--json", "--robot-meta", "--mode", mode, "--model", "hash"])
            .output()?;
        ensure(result.status.success(), "hash control search failed")?;
        let payload: Value = serde_json::from_slice(&result.stdout)?;
        let effective = payload
            .pointer("/_meta/effective")
            .ok_or_else(|| test_error("missing semantic search interpretation"))?;
        ensure(
            payload.get("count").and_then(Value::as_u64) == Some(1)
                && payload
                    .pointer("/_meta/search_mode")
                    .and_then(Value::as_str)
                    == Some(mode)
                && effective.get("embedder_id").and_then(Value::as_str) == Some("fnv1a-384")
                && effective
                    .get("embedding_fingerprint")
                    .and_then(Value::as_str)
                    == Some(expected.as_str())
                && effective.get("rerank_requested").and_then(Value::as_bool) == Some(false)
                && effective.get("reranker_id").is_none(),
            "robot metadata did not identify the admitted hash embedder",
        )?;
    }
    let result = human_read_only_search_command(&data, tmp.path())
        .args([
            "--json",
            "--robot-meta",
            "--mode",
            "lexical",
            "--rerank",
            "--reranker",
            "ms-marco-MiniLM-L-6-v2",
        ])
        .output()?;
    ensure(result.status.success(), "lexical evidence was discarded")?;
    let payload: Value = serde_json::from_slice(&result.stdout)?;
    let effective = payload
        .pointer("/_meta/effective")
        .ok_or_else(|| test_error("missing lexical search interpretation"))?;
    ensure(
        payload.get("count").and_then(Value::as_u64) == Some(1)
            && effective.get("rerank_requested").and_then(Value::as_bool) == Some(true)
            && effective.get("reranker_id").is_none()
            && effective.get("embedder_id").is_none()
            && effective.get("embedding_fingerprint").is_none(),
        "unavailable model or unrelated installed tier credited for a lexical search",
    )?;
    let result = human_read_only_search_command(&data, tmp.path())
        .args(["--json", "--rerank", "--reranker", "private-unknown-name"])
        .output()?;
    ensure(
        result.status.code() == Some(2)
            && result.stdout.is_empty()
            && !String::from_utf8_lossy(&result.stderr).contains("private-unknown-name"),
        "unknown reranker must fail without substitution or echoing the raw value",
    )?;
    let error: Value = serde_json::from_slice(&result.stderr)?;
    ensure(
        error.pointer("/error/code").and_then(Value::as_u64) == Some(2),
        "missing reranker usage error",
    )
}

#[test]
fn timed_out_search_reranking_keeps_hits_and_sessions_fail_closed() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    util::prepare_copied_search_fixture(&data_dir)?;
    let baseline_started = Instant::now();
    let baseline = human_read_only_search_command(&data_dir, tmp.path())
        .args(["--mode", "lexical", "--json"])
        .timeout(Duration::from_secs(90))
        .output()?;
    let baseline_ms = u64::try_from(baseline_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    ensure(
        baseline.status.success(),
        format!(
            "reranking deadline baseline failed: status={}; stderr={}",
            baseline.status,
            String::from_utf8_lossy(&baseline.stderr)
        ),
    )?;
    let baseline: serde_json::Value = serde_json::from_slice(&baseline.stdout)?;
    ensure(
        baseline["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty()),
        "reranking deadline fixture must produce real evidence before timing",
    )?;
    let budget_ms = baseline_ms.saturating_mul(3).max(2_000);
    let stall_ms = budget_ms.saturating_mul(3);

    for format in ["json", "sessions"] {
        let started = Instant::now();
        let output = human_read_only_search_command(&data_dir, tmp.path())
            .env("CASS_TEST_SEARCH_RERANK_SLOW_MS", stall_ms.to_string())
            .args([
                "--mode",
                "lexical",
                "--robot-format",
                format,
                "--rerank",
                "--timeout",
                &budget_ms.to_string(),
            ])
            .timeout(Duration::from_millis(stall_ms.saturating_mul(2)))
            .output()?;
        let wall_time = started.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure(
            wall_time < Duration::from_millis(budget_ms.saturating_mul(2)),
            format!(
                "{format} reranking escaped its {budget_ms}ms deadline: {wall_time:?}; stderr={stderr}"
            ),
        )?;
        let payload: serde_json::Value = if format == "json" {
            ensure(
                output.status.success(),
                format!(
                    "optional reranking timeout must retain robot evidence: status={}; stderr={stderr}",
                    output.status
                ),
            )?;
            serde_json::from_slice(&output.stdout)?
        } else {
            ensure(
                output.status.code() == Some(10) && output.stdout.is_empty(),
                format!(
                    "partial reranking must not emit a successful sessions pipeline: status={}; stderr={stderr}",
                    output.status
                ),
            )?;
            serde_json::from_slice(&output.stderr)?
        };
        let budget = &payload["budget"];
        let skipped = budget["skipped_sections"]
            .as_array()
            .ok_or_else(|| test_error("reranking timeout omitted skipped_sections"))?;
        ensure(
            budget["timed_out"] == true && budget["budget_ms"] == budget_ms,
            format!("{format} reranking timeout lost its original budget: {payload}"),
        )?;
        ensure(
            skipped.iter().any(|section| section == "reranking")
                && !skipped.iter().any(|section| section == "search"),
            format!("{format} must time out in reranking after completing search: {payload}"),
        )?;
        if format == "json" {
            ensure(
                payload["hits"] == baseline["hits"],
                format!(
                    "reranking timeout changed completed hit identities, content or scores: {payload}"
                ),
            )?;
        }
    }
    Ok(())
}

#[test]
fn human_search_reranking_obeys_deadline_and_zero_timeout_override() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    util::prepare_copied_search_fixture(&data_dir)?;
    let (budget_ms, stall_ms) = human_search_deadline_budget(&data_dir, tmp.path())?;
    let started = Instant::now();
    let output = human_read_only_search_command(&data_dir, tmp.path())
        .env("CASS_TEST_SEARCH_RERANK_SLOW_MS", stall_ms.to_string())
        .args([
            "--mode",
            "lexical",
            "--rerank",
            "--display",
            "lines",
            "--timeout",
            &budget_ms.to_string(),
        ])
        .timeout(Duration::from_millis(stall_ms.saturating_mul(2)))
        .output()?;
    let wall_time = started.elapsed();
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure(
        output.status.code() == Some(10) && output.stdout.is_empty(),
        format!(
            "human reranking timeout must fail without incomplete output: status={}; stderr={stderr}",
            output.status
        ),
    )?;
    ensure(
        stderr.contains("during reranking") && stderr.contains("Hint:"),
        format!("human reranking timeout lost its phase or retry guidance: {stderr}"),
    )?;
    ensure(
        wall_time < Duration::from_millis(budget_ms.saturating_mul(2)),
        format!("human reranking waited for the {stall_ms}ms stall: {wall_time:?}"),
    )?;

    let started = Instant::now();
    let unbounded = human_read_only_search_command(&data_dir, tmp.path())
        .env("CASS_SEARCH_TIMEOUT_MS", "1")
        .env("CASS_TEST_SEARCH_RERANK_SLOW_MS", "150")
        .args([
            "--mode",
            "lexical",
            "--rerank",
            "--display",
            "lines",
            "--timeout",
            "0",
        ])
        .timeout(Duration::from_secs(90))
        .output()?;
    ensure(
        unbounded.status.success() && !unbounded.stdout.is_empty(),
        format!(
            "--timeout 0 must allow optional reranking and keep results: status={}; stderr={}",
            unbounded.status,
            String::from_utf8_lossy(&unbounded.stderr)
        ),
    )?;
    ensure(
        started.elapsed() >= Duration::from_millis(150),
        "zero-timeout control did not execute the slow reranker stage",
    )
}

#[test]
fn lexical_fuel_exhaustion_has_the_same_remedy_in_human_and_json_search() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    util::prepare_copied_search_fixture(&data_dir)?;
    human_search_deadline_budget(&data_dir, tmp.path())?;

    for (label, args) in [
        ("default", Vec::<&str>::new()),
        ("lexical", vec!["--mode", "lexical"]),
        ("lines", vec!["--mode", "lexical", "--display", "lines"]),
        ("hybrid fallback", vec!["--mode", "hybrid"]),
    ] {
        let output = human_read_only_search_command(&data_dir, tmp.path())
            .env("CASS_QUILL_QUERY_FUEL_BUDGET", "1")
            .args(args)
            .timeout(Duration::from_secs(90))
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure(
            output.status.code() == Some(9) && output.stdout.is_empty(),
            format!(
                "{label} fuel exhaustion must fail without hits: status={}; stderr={stderr}",
                output.status
            ),
        )?;
        for required in ["Hint:", "CASS_QUILL_QUERY_FUEL_BUDGET", "cass index"] {
            ensure(
                stderr.contains(required),
                format!("{label} fuel exhaustion omitted {required}: {stderr}"),
            )?;
        }
    }

    let output = human_read_only_search_command(&data_dir, tmp.path())
        .env("CASS_QUILL_QUERY_FUEL_BUDGET", "1")
        .args(["--mode", "lexical", "--json"])
        .timeout(Duration::from_secs(90))
        .output()?;
    ensure(
        output.status.code() == Some(9) && output.stdout.is_empty(),
        format!(
            "JSON fuel exhaustion must keep its error contract: status={}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    let error: serde_json::Value = serde_json::from_slice(&output.stderr)?;
    ensure(
        error["error"]["kind"] == "search" && error["error"]["retryable"] == true,
        format!("JSON fuel exhaustion changed its error kind or retryability: {error}"),
    )?;
    let hint = error["error"]["hint"]
        .as_str()
        .ok_or_else(|| test_error("JSON fuel exhaustion omitted its hint"))?;
    ensure(
        hint.contains("CASS_QUILL_QUERY_FUEL_BUDGET") && hint.contains("cass index"),
        format!("JSON fuel exhaustion lost its remedy: {hint}"),
    )
}

/// Split stdout into non-empty trimmed lines (the unit consumers parse).
fn output_lines(stdout: &str) -> Vec<&str> {
    stdout.lines().filter(|l| !l.trim().is_empty()).collect()
}

fn parse_each_line_as_json(lines: &[&str]) -> Result<(), Box<dyn Error>> {
    if let Some((i, line)) = lines
        .iter()
        .enumerate()
        .find(|(_, line)| serde_json::from_str::<serde_json::Value>(line).is_err())
    {
        let snippet: String = line.chars().take(120).collect();
        return Err(test_error(format!(
            "jsonl line {i} failed to parse as independent JSON: {snippet}..."
        )));
    }
    Ok(())
}

/// A deliberately non-matching query yields a deterministic 0-hit envelope:
/// the only fully corpus-independent shape we can rely on for a structural
/// contract test (we do NOT know the fixture's exact term inventory).
const NO_MATCH_QUERY: &str = "zzznomatchquery_xyz_unique_token_99";

#[test]
fn jsonl_every_line_is_independent_valid_json_with_robot_meta() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let stdout = run_search(
        &data_dir,
        &[NO_MATCH_QUERY, "--robot-format", "jsonl", "--robot-meta"],
    )?;
    let lines = output_lines(&stdout);
    ensure(
        !lines.is_empty(),
        "jsonl with --robot-meta must emit at least one envelope line",
    )?;
    parse_each_line_as_json(&lines)?;
    Ok(())
}

#[test]
fn jsonl_every_line_is_independent_valid_json_without_robot_meta() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let stdout = run_search(&data_dir, &[NO_MATCH_QUERY, "--robot-format", "jsonl"])?;
    let lines = output_lines(&stdout);
    parse_each_line_as_json(&lines)?;
    Ok(())
}

/// 2l1b0.58: README promises `--robot-format jsonl` is hits only unless
/// `--robot-meta` is given. Every search has a budget and the header was
/// gated on `budget_ms > 0`, so a `{budget, _meta}` line always led the
/// output and a line-per-hit consumer counted it as a hit.
#[test]
fn jsonl_without_robot_meta_is_hits_only() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let stdout = run_search(&data_dir, &["hello", "--robot-format", "jsonl"])?;
    let lines = output_lines(&stdout);
    ensure(!lines.is_empty(), "the demo fixture must match `hello`")?;
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line)?;
        ensure(
            value.get("_meta").is_none() && value.get("budget").is_none(),
            format!("jsonl without --robot-meta printed a header line: {line}"),
        )?;
        ensure(
            value.get("source_path").is_some(),
            format!("every jsonl line must be a hit: {line}"),
        )?;
    }

    // Positive control: asking for metadata still leads with the header.
    let with_meta = run_search(
        &data_dir,
        &["hello", "--robot-format", "jsonl", "--robot-meta"],
    )?;
    let first_line = output_lines(&with_meta)
        .first()
        .copied()
        .ok_or_else(|| test_error("jsonl --robot-meta printed nothing"))?;
    let first: serde_json::Value = serde_json::from_str(first_line)?;
    ensure(
        first.get("_meta").is_some(),
        format!("--robot-meta must lead with the _meta header: {first_line}"),
    )
}

#[test]
fn compact_format_is_exactly_one_line_of_valid_json() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let stdout = run_search(&data_dir, &[NO_MATCH_QUERY, "--robot-format", "compact"])?;
    let lines = output_lines(&stdout);
    ensure(
        lines.len() == 1,
        format!(
            "compact format must be exactly one line; got {} non-empty lines",
            lines.len()
        ),
    )?;
    parse_each_line_as_json(&lines)?;
    Ok(())
}

#[test]
fn json_format_parses_as_a_single_json_document() -> TestResult {
    // The default `--robot` (pretty JSON) output is one document across
    // possibly-many pretty-printed lines. Concatenated stdout must parse as a
    // single JSON value; this is the contract distinct from jsonl/compact.
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let stdout = run_search(&data_dir, &[NO_MATCH_QUERY, "--robot"])?;
    let payload = serde_json::from_str::<serde_json::Value>(stdout.trim()).map_err(|err| {
        test_error(format!(
            "pretty --robot output is not a single JSON doc: {err}"
        ))
    })?;
    ensure(
        payload["budget"]["timed_out"] == false,
        "ordinary robot search unexpectedly exhausted its budget",
    )?;
    ensure(
        payload["budget"]["skipped_sections"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "ordinary robot search unexpectedly shed work",
    )?;
    Ok(())
}

#[test]
fn completed_no_match_search_does_not_claim_a_timeout_on_stderr() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .args([
            "--color=never",
            "search",
            NO_MATCH_QUERY,
            "--robot",
            "--mode",
            "lexical",
            "--timeout",
            "60000",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(output.status.success(), "no-match search failed")?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    ensure(
        payload["budget"]["timed_out"] == false,
        format!(
            "a completed search must report budget.timed_out=false: budget={}",
            payload["budget"]
        ),
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure(
        !stderr.contains("budget.timed_out=true"),
        format!("a genuine no-match must not carry the timeout note: {stderr}"),
    )?;
    Ok(())
}

#[test]
fn timed_out_search_returns_before_slow_operation_and_names_shed_sections() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let started = Instant::now();
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_SLOW_MS", "2000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--robot-meta",
            "--mode",
            "lexical",
            "--rerank",
            "--explain",
            "--aggregate",
            "agent",
            "--timeout",
            "120",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    let wall_time = started.elapsed();
    ensure(
        output.status.success(),
        format!(
            "timed-out search failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let budget = &payload["budget"];
    let skipped = budget["skipped_sections"]
        .as_array()
        .ok_or_else(|| test_error("search budget skipped_sections is not an array"))?;

    ensure(
        budget["timed_out"] == true,
        format!("search timeout was not reported: {budget}"),
    )?;
    ensure(
        payload["hits"].as_array().is_some(),
        "search timeout did not return a valid partial hits array",
    )?;
    // GH #422 follow-on: an exit-0 empty result must not look like a clean
    // no-match on the diagnostics stream.
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure(
        stderr.contains("budget.timed_out=true") && stderr.contains("not a no-match result"),
        format!("timed-out search must say so on stderr: {stderr}"),
    )?;
    for section in [
        "search",
        "reranking",
        "explanation",
        "aggregations",
        "state_meta",
    ] {
        ensure(
            skipped.iter().any(|value| value == section),
            format!("search timeout omitted skipped section {section}: {budget}"),
        )?;
    }
    let recommendation = budget["recommended_next_probe"]
        .as_str()
        .ok_or_else(|| test_error("search timeout omitted its bounded retry"))?;
    let retry_args = shell_words::split(recommendation)?;
    ensure(
        retry_args.first().is_some_and(|arg| arg == "cass"),
        "search retry named a different executable",
    )?;
    // A dataset-scoped retry puts the global --db before the subcommand.
    // Parse its real CLI contract instead of requiring the literal prefix
    // "cass search", which rejects correctly preserved database selection.
    let retry = Cli::try_parse_from(retry_args)?;
    ensure(
        retry.db == Some(data_dir.join("agent_search.db")),
        "search retry changed the database",
    )?;
    let Some(Commands::Search {
        query,
        data_dir: retry_data,
        timeout: Some(retry_timeout),
        mode: Some(SearchMode::Lexical),
        json: true,
        robot_meta: true,
        rerank: true,
        explain: true,
        aggregate: Some(aggregate),
        ..
    }) = retry.command
    else {
        return Err(test_error(
            "search retry lost requested mode or output flags",
        ));
    };
    ensure(
        query == "hello" && retry_data.as_ref() == Some(&data_dir) && aggregate == ["agent"],
        "search retry changed the query, dataset, or aggregation",
    )?;
    ensure(
        retry_timeout > 120 && retry_timeout <= 300_000,
        "search retry did not preserve a larger bounded timeout",
    )?;
    ensure(
        payload.get("aggregations").is_none() && payload.get("explanation").is_none(),
        "search timeout serialized work that its budget says was skipped",
    )?;
    ensure(
        wall_time < Duration::from_millis(1_500),
        format!(
            "120ms search deadline waited for the 2000ms operation delay: wall_time={wall_time:?}"
        ),
    )?;
    Ok(())
}

#[test]
fn timed_out_search_setup_returns_partial_before_asset_validation_finishes() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let started = Instant::now();
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_SETUP_SLOW_MS", "2000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--mode",
            "lexical",
            "--timeout",
            "120",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(
        output.status.success(),
        format!(
            "timed-out search setup failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    ensure(
        started.elapsed() < Duration::from_millis(1_500),
        "search setup escaped the configured hard deadline",
    )?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let skipped = payload["budget"]["skipped_sections"]
        .as_array()
        .ok_or_else(|| test_error("search setup skipped_sections is not an array"))?;
    ensure(payload["budget"]["timed_out"] == true, payload.to_string())?;
    for section in ["search_setup", "search"] {
        ensure(
            skipped.iter().any(|value| value == section),
            format!("search setup timeout omitted {section}: {payload}"),
        )?;
    }
    ensure(
        payload["hits"].as_array().is_some_and(Vec::is_empty),
        "timed-out search setup fabricated hits",
    )?;
    Ok(())
}

#[test]
fn timed_out_search_meta_preserves_completed_hits_and_names_metadata_gaps() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let started = Instant::now();
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_META_SLOW_MS", "6000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--robot-meta",
            "--mode",
            "lexical",
            "--timeout",
            "3000",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(
        output.status.success(),
        format!(
            "timed-out search metadata failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    ensure(
        started.elapsed() < Duration::from_millis(4_200),
        "search metadata escaped the configured hard deadline",
    )?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let skipped = payload["budget"]["skipped_sections"]
        .as_array()
        .ok_or_else(|| test_error("search metadata skipped_sections is not an array"))?;
    ensure(
        payload["budget"]["timed_out"] == true,
        format!("search metadata timeout omitted timed_out=true: {payload}"),
    )?;
    for section in ["state_meta", "search_completeness"] {
        ensure(
            skipped.iter().any(|value| value == section),
            format!("search metadata timeout omitted {section}: {payload}"),
        )?;
    }
    ensure(
        payload["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty()),
        "advisory metadata timeout discarded completed search evidence",
    )?;
    Ok(())
}

#[test]
fn timed_out_search_trust_projection_is_shed_without_discarding_hits() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let started = Instant::now();
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_TRUST_SLOW_MS", "6000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--robot-meta",
            "--mode",
            "lexical",
            "--timeout",
            "3000",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(
        output.status.success(),
        format!(
            "timed-out trust projection failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    ensure(
        started.elapsed() < Duration::from_millis(4_200),
        "trust projection escaped the configured hard deadline",
    )?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    ensure(
        payload["budget"]["timed_out"] == true,
        format!("trust timeout omitted timed_out=true: {payload}"),
    )?;
    ensure(
        payload["budget"]["skipped_sections"]
            .as_array()
            .is_some_and(|sections| sections.iter().any(|value| value == "trust_correlation")),
        format!("trust timeout was not named: {payload}"),
    )?;
    ensure(
        payload["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty()),
        "advisory trust timeout discarded completed search evidence",
    )?;
    Ok(())
}

#[test]
fn timed_out_sessions_format_fails_closed_with_empty_stdout() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_SLOW_MS", "2000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot-format",
            "sessions",
            "--mode",
            "lexical",
            "--timeout",
            "120",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(
        !output.status.success(),
        "partial sessions stream must fail closed",
    )?;
    ensure(
        output.stdout.is_empty(),
        "partial sessions stream corrupted stdout pipeline input",
    )?;
    let diagnostic: serde_json::Value = serde_json::from_slice(&output.stderr)?;
    ensure(
        diagnostic["budget"]["timed_out"] == true,
        format!("sessions timeout diagnostic omitted its budget: {diagnostic}"),
    )?;
    ensure(
        diagnostic["budget"]["skipped_sections"]
            .as_array()
            .is_some_and(|sections| sections.iter().any(|value| value == "search")),
        format!("sessions timeout diagnostic omitted search: {diagnostic}"),
    )?;
    Ok(())
}

#[test]
fn robot_search_refresh_is_deferred_to_explicit_index_command() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--mode",
            "lexical",
            "--refresh",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    ensure(
        output.status.success(),
        format!(
            "robot refresh deferral failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let skipped = payload["budget"]["skipped_sections"]
        .as_array()
        .ok_or_else(|| test_error("robot refresh skipped_sections is not an array"))?;
    ensure(
        matches!(payload["budget"]["timed_out"].as_bool(), Some(false)),
        format!("deferred refresh was misreported as a timeout: {payload}"),
    )?;
    ensure(
        matches!(
            skipped.as_slice(),
            [section] if section.as_str().is_some_and(|value| value.eq("refresh"))
        ),
        format!("robot search did not isolate deferred refresh work: {payload}"),
    )?;
    let retry = payload["budget"]["recommended_next_probe"]
        .as_str()
        .ok_or_else(|| test_error("robot refresh omitted explicit index recommendation"))?;
    ensure(
        retry.contains("index") && retry.contains("--json") && retry.contains("--data-dir"),
        format!("robot refresh recommendation is not dataset-scoped: {retry}"),
    )?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn blocking_sessions_file_search_returns_bounded_partial_without_broadening_scope() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let sessions_fifo = tmp.path().join("sessions.fifo");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&sessions_fifo)
        .status()?;
    ensure(
        mkfifo.success(),
        format!("mkfifo failed with status {mkfifo:?}"),
    )?;

    let started = Instant::now();
    let output = Command::cargo_bin("cass")?
        .timeout(Duration::from_secs(3))
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--mode",
            "lexical",
            "--timeout",
            "120",
            "--sessions-from",
        ])
        .arg(&sessions_fifo)
        .args(["--data-dir"])
        .arg(&data_dir)
        .output()?;
    let wall_time = started.elapsed();
    ensure(
        output.status.success(),
        format!(
            "FIFO-scoped search failed: status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    ensure(
        wall_time < Duration::from_millis(1_500),
        format!("FIFO-scoped search exceeded its hard wall: {wall_time:?}"),
    )?;

    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let budget = &payload["budget"];
    let skipped = budget["skipped_sections"]
        .as_array()
        .ok_or_else(|| test_error("search FIFO skipped_sections is not an array"))?;
    ensure(
        budget["timed_out"] == true,
        format!("search FIFO timeout was not reported: {budget}"),
    )?;
    for section in ["sessions_from", "search"] {
        ensure(
            skipped.iter().any(|value| value == section),
            format!("search FIFO timeout omitted {section}: {budget}"),
        )?;
    }
    ensure(
        payload["hits"].as_array().is_some_and(Vec::is_empty),
        format!("search FIFO timeout broadened into archive hits: {payload}"),
    )?;
    let recommendation = budget["recommended_next_probe"]
        .as_str()
        .ok_or_else(|| test_error("search FIFO timeout omitted its file-scope retry"))?;
    ensure(
        recommendation.contains("--sessions-from")
            && recommendation.contains(&sessions_fifo.display().to_string()),
        format!("search FIFO retry lost its session file scope: {recommendation}"),
    )?;
    Ok(())
}

/// 2l1b0.68: a budgeted (robot) search configures semantics once, on its
/// bounded worker. The direct setup path used to run again afterwards: the
/// cost was paid twice, outside the budget, and that path could spawn the
/// daemon the worker declined to spawn. The test hook delays only the direct
/// path. A robot hybrid search must not pay the delay, and a human-mode
/// search (no budget) still runs the direct path, which proves the hook is
/// live. The 60 s budget (`--timeout` is milliseconds) is healthy after the
/// worker, so before the fix the budget check admitted the direct path and the
/// robot search took the full 30 s delay (negative control); a small budget
/// would have shed that path for an unrelated reason.
#[test]
fn robot_search_configures_semantics_once_on_its_bounded_worker() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let data = data_dir.to_str().ok_or("non-utf8 path")?;
    let run = |robot: bool, delay_ms: &str| -> Result<(bool, Duration, String), Box<dyn Error>> {
        let mut cmd = Command::cargo_bin("cass")?;
        cmd.env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_TEST_SEARCH_DIRECT_SEMANTIC_SETUP_SLOW_MS", delay_ms)
            .args([
                "--color=never",
                "search",
                "hello",
                "--mode",
                "hybrid",
                "--timeout",
                "60000",
                "--data-dir",
                data,
            ]);
        if robot {
            cmd.args(["--robot", "--robot-meta"]);
        }
        let started = Instant::now();
        let output = cmd.output()?;
        let elapsed = started.elapsed();
        eprintln!(
            "{{\"step\":\"search\",\"robot\":{robot},\"direct_delay_ms\":{delay_ms},\"exit\":{:?},\"elapsed_ms\":{}}}",
            output.status.code(),
            elapsed.as_millis()
        );
        Ok((
            output.status.success(),
            elapsed,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    };

    let (ok, elapsed, stderr) = run(true, "30000")?;
    ensure(ok, format!("robot hybrid search failed: {stderr}"))?;
    ensure(
        elapsed < Duration::from_secs(20),
        format!("a robot search repeated the semantic setup outside its budget: {elapsed:?}"),
    )?;

    let (ok, elapsed, stderr) = run(false, "3000")?;
    ensure(ok, format!("human hybrid search failed: {stderr}"))?;
    ensure(
        elapsed >= Duration::from_millis(3000),
        format!("a human search must still configure semantics on the direct path: {elapsed:?}"),
    )?;
    Ok(())
}

/// Explicit `--mode semantic` under an exhausted robot budget fails closed with
/// the typed retryable timeout (exit 10, ds7uy.4.1) instead of returning a
/// lexical result or an empty success (bead vy4ic chose this contract over the
/// generic exit-0 timeout envelope, which still applies to other searches).
#[test]
fn explicit_semantic_timeout_never_substitutes_lexical_hits() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;
    let output = Command::cargo_bin("cass")?
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_TEST_SEARCH_SEMANTIC_SETUP_SLOW_MS", "2000")
        .args([
            "--color=never",
            "search",
            "hello",
            "--robot",
            "--robot-meta",
            "--mode",
            "semantic",
            "--timeout",
            "120",
            "--data-dir",
            data_dir.to_str().ok_or("non-utf8 path")?,
        ])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure(
        output.status.code() == Some(10),
        format!(
            "explicit semantic timeout must exit 10: status={:?}; stderr={stderr}",
            output.status
        ),
    )?;
    // No result document at all, so no lexical hits can reach a consumer.
    ensure(
        output.stdout.is_empty(),
        format!(
            "explicit semantic timeout must not print a result: {}",
            String::from_utf8_lossy(&output.stdout)
        ),
    )?;
    let last_line = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or("explicit semantic timeout must emit a JSON error")?;
    let payload: serde_json::Value = serde_json::from_str(last_line.trim())?;
    let error = &payload["error"];
    ensure(
        error["kind"] == "timeout" && error["code"] == 10 && error["retryable"] == true,
        format!("expected a retryable timeout error: {payload}"),
    )?;
    ensure(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("semantic_budget checkpoint=")),
        format!("the error must name the budget checkpoint that refused semantic: {payload}"),
    )?;
    Ok(())
}

#[test]
fn timeout_budget_contract_is_present_in_compact_jsonl_and_toon() -> TestResult {
    let tmp = TempDir::new()?;
    let data_dir = copy_search_demo_fixture(tmp.path())?;

    for format in ["compact", "jsonl", "toon"] {
        let output = Command::cargo_bin("cass")?
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("CASS_TEST_SEARCH_SLOW_MS", "2000")
            .args([
                "--color=never",
                "search",
                "hello",
                "--robot-format",
                format,
                "--mode",
                "lexical",
                "--timeout",
                "120",
                "--data-dir",
                data_dir.to_str().ok_or("non-utf8 path")?,
            ])
            .output()?;
        ensure(
            output.status.success(),
            format!(
                "{format} timeout failed: status={:?}; stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ),
        )?;
        let stdout = String::from_utf8(output.stdout)?;
        if format == "toon" {
            ensure(
                stdout.contains("budget")
                    && stdout.contains("timed_out")
                    && stdout.contains("skipped_sections")
                    && stdout.contains("search")
                    && stdout.contains("--robot-format toon")
                    && !stdout.contains("&&"),
                format!("TOON timeout omitted the budget contract:\n{stdout}"),
            )?;
        } else {
            let document = if format == "jsonl" {
                stdout
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .ok_or_else(|| test_error("JSONL timeout emitted no header"))?
            } else {
                stdout.trim()
            };
            let payload: serde_json::Value = serde_json::from_str(document)?;
            ensure(
                payload["budget"]["timed_out"] == true,
                format!("{format} timeout omitted budget.timed_out"),
            )?;
            ensure(
                payload["budget"]["skipped_sections"]
                    .as_array()
                    .is_some_and(|sections| sections.iter().any(|section| section == "search")),
                format!("{format} timeout omitted the skipped search section"),
            )?;
            let retry = payload["budget"]["recommended_next_probe"]
                .as_str()
                .ok_or_else(|| test_error(format!("{format} timeout omitted retry command")))?;
            ensure(
                retry.contains(&format!("--robot-format {format}")) && !retry.contains("&&"),
                format!("{format} retry did not preserve its encoding: {retry}"),
            )?;
        }
    }
    Ok(())
}
