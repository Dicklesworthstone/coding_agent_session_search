//! GH #592: Two OMP (Oh My Pi) sessions carrying the same session ID under
//! different project folders (append, fork, diverge, and subagent sidecars)
//! must index cleanly as distinct conversations instead of deferring forever
//! with exit 9, while in-place mutation of either copy still fails closed.
#![cfg(unix)]

use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::storage::sqlite::SqliteStorage;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SID: &str = "01990000-0000-7000-8000-00000000c0de";
const SUB1: &str = "01990000-0000-7000-8000-0000000000a1";
const SUB2: &str = "01990000-0000-7000-8000-0000000000a2";
const TS_PREFIX: &str = "2026-11-01T10-00-00-000Z";

fn cass(home: &Path, streaming: &str) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CASS_DATA_DIR", home.join("data"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_STREAMING_INDEX", streaming)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .timeout(Duration::from_secs(240))
        .args(["--color", "never"]);
    command
}

fn age_hours(path: &Path, hours: u64) {
    fs::File::open(path)
        .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(hours * 3_600)))
        .expect("set mtime");
}

fn write_omp_transcript(path: &Path, sid: &str, cwd: &str, count: usize, tag: &str, append: bool) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let (mut prev, start) = if append {
        let existing = fs::read_to_string(path).expect("read existing");
        let lines: Vec<&str> = existing.lines().collect();
        let last: Value = serde_json::from_str(lines.last().expect("last line")).expect("json");
        let last_id = last["id"].as_str().expect("id").to_owned();
        let msg_count = lines
            .iter()
            .filter(|line| line.contains("\"type\":\"message\""))
            .count();
        (last_id, msg_count)
    } else {
        let model_id = format!("{tag}-model");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": sid,
            "timestamp": "2026-11-01T10:00:00.000Z",
            "cwd": cwd,
        });
        let model = json!({
            "type": "model_change",
            "id": model_id,
            "parentId": Value::Null,
            "timestamp": "2026-11-01T10:00:00.000Z",
            "model": "synthetic/model",
        });
        fs::write(path, format!("{header}\n{model}\n")).expect("write header");
        (model_id, 0)
    };

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open append");
    for i in start..(start + count) {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let mut msg = json!({
            "role": role,
            "content": [{"type": "text", "text": format!("{tag} turn {i:03} marker_{tag}_{i:03}")}],
            "timestamp": 1_764_000_000_000_i64 + (i as i64) * 1_000,
        });
        if role == "assistant" {
            msg["api"] = json!("synthetic");
            msg["provider"] = json!("synthetic");
            msg["model"] = json!("synthetic/model");
            msg["stopReason"] = json!("stop");
        }
        let cur = format!("{tag}-{i:04}");
        let rec = json!({
            "type": "message",
            "id": cur,
            "parentId": prev,
            "timestamp": format!("2026-11-01T10:{:02}:{:02}.000Z", (i + 1) / 60, (i + 1) % 60),
            "message": msg,
        });
        writeln!(file, "{rec}").expect("write message");
        prev = cur;
    }
}

fn run_index_ok(home: &Path, streaming: &str) -> Value {
    let output = cass(home, streaming)
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("run cass index");
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("parse json");
    assert_eq!(report["success"], true, "{report}");
    report
}

fn search_hits(home: &Path, streaming: &str, token: &str) -> usize {
    let output = cass(home, streaming)
        .args(["search", token, "--json", "--limit", "10"])
        .output()
        .expect("run cass search");
    assert!(
        output.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("parse search json");
    parsed["hits"].as_array().map_or(0, Vec::len)
}

fn db_conversations(home: &Path) -> Vec<(String, String, i64)> {
    let storage =
        SqliteStorage::open_readonly(&home.join("data/agent_search.db")).expect("open db");
    let rows: Vec<(String, String, i64)> = storage
        .raw()
        .query_map_collect(
            "SELECT COALESCE(c.external_id, ''), c.source_path, COUNT(m.id)
             FROM conversations c
             LEFT JOIN messages m ON m.conversation_id = c.id
             GROUP BY c.id
             ORDER BY c.source_path",
            &[],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .expect("query conversations");
    rows
}

fn populate_arm(home: &Path, arm: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let sessions = home.join(".omp/agent/sessions");
    let proj_a = sessions.join("--tmp-proj-a--");
    let proj_b = sessions.join("--tmp-proj-b--");
    let main_a = proj_a.join(format!("{TS_PREFIX}_{SID}.jsonl"));
    let sub1_a = proj_a.join(format!("{TS_PREFIX}_{SID}/0-Worker.jsonl"));
    let main_b = proj_b.join(format!("{TS_PREFIX}_{SID}.jsonl"));
    let sub1_b = proj_b.join(format!("{TS_PREFIX}_{SID}/0-Worker.jsonl"));
    let sub2_b = proj_b.join(format!("{TS_PREFIX}_{SID}/1-Worker.jsonl"));

    write_omp_transcript(&main_a, SID, "/tmp/proj-a", 12, "proja_main", false);
    write_omp_transcript(&sub1_a, SUB1, "/tmp/proj-a", 4, "proja_sub1", false);
    age_hours(&main_a, 2);
    age_hours(&sub1_a, 2);

    match arm {
        "append" => {
            fs::create_dir_all(sub1_b.parent().unwrap()).unwrap();
            fs::copy(&main_a, &main_b).unwrap();
            write_omp_transcript(&main_b, SID, "/tmp/proj-b", 6, "projb_append", true);
            fs::copy(&sub1_a, &sub1_b).unwrap();
        }
        "fork" => {
            fs::create_dir_all(sub1_b.parent().unwrap()).unwrap();
            let a_lines: Vec<String> = fs::read_to_string(&main_a)
                .unwrap()
                .lines()
                .take(8) // header + model_change + 6 shared messages
                .map(str::to_owned)
                .collect();
            fs::write(&main_b, format!("{}\n", a_lines.join("\n"))).unwrap();
            write_omp_transcript(&main_b, SID, "/tmp/proj-b", 8, "projb_fork", true);

            let sub_lines: Vec<String> = fs::read_to_string(&sub1_a)
                .unwrap()
                .lines()
                .take(4) // header + model_change + 2 shared messages
                .map(str::to_owned)
                .collect();
            fs::write(&sub1_b, format!("{}\n", sub_lines.join("\n"))).unwrap();
            write_omp_transcript(&sub1_b, SUB1, "/tmp/proj-b", 4, "projb_subfork", true);
        }
        "diverge" => {
            fs::create_dir_all(sub1_b.parent().unwrap()).unwrap();
            write_omp_transcript(&main_b, SID, "/tmp/proj-b", 14, "projb_diverge", false);
            fs::copy(&sub1_a, &sub1_b).unwrap();
        }
        _ => unreachable!(),
    }
    write_omp_transcript(&sub2_b, SUB2, "/tmp/proj-b", 4, "projb_sub2", false);
    age_hours(&main_b, 1);
    age_hours(&sub1_b, 1);
    age_hours(&sub2_b, 1);
    (main_a, sub1_a, main_b, sub1_b, sub2_b)
}

#[test]
fn gh592_omp_duplicate_session_id_across_project_folders_converges_for_all_arms() {
    for streaming in ["1", "0"] {
        for (arm, expected_b_main, expected_b_sub1, unique_b_token) in [
            ("append", 18_i64, 4_i64, "marker_projb_append_012"),
            ("fork", 14_i64, 6_i64, "marker_projb_fork_006"),
            ("diverge", 14_i64, 4_i64, "marker_projb_diverge_000"),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let home = temp.path();

            // Run 1: only project A exists.
            let sessions = home.join(".omp/agent/sessions");
            let proj_a = sessions.join("--tmp-proj-a--");
            let main_a = proj_a.join(format!("{TS_PREFIX}_{SID}.jsonl"));
            let sub1_a = proj_a.join(format!("{TS_PREFIX}_{SID}/0-Worker.jsonl"));
            write_omp_transcript(&main_a, SID, "/tmp/proj-a", 12, "proja_main", false);
            write_omp_transcript(&sub1_a, SUB1, "/tmp/proj-a", 4, "proja_sub1", false);
            age_hours(&main_a, 2);
            age_hours(&sub1_a, 2);
            run_index_ok(home, streaming);

            // Now introduce project B with the exact same SID & SUB1.
            let (_main_a, _sub1_a, main_b, sub1_b, sub2_b) = populate_arm(home, arm);

            // Runs 2, 3, 4 must all exit 0 and converge cleanly.
            run_index_ok(home, streaming);
            let run3 = run_index_ok(home, streaming);
            let run4 = run_index_ok(home, streaming);
            for report in [&run3, &run4] {
                assert_eq!(
                    report["indexing_stats"]["scan_had_errors"], false,
                    "{report}"
                );
            }

            // Only the fork arm changes the copied sidecar. An exact copy adds
            // no conversation of its own.
            let copied_sidecar_differs = arm == "fork";
            let rows = db_conversations(home);
            assert_eq!(
                rows.len(),
                4 + usize::from(copied_sidecar_differs),
                "arm={arm} streaming={streaming} rows={rows:?}"
            );

            let by_path: std::collections::BTreeMap<String, (String, i64)> = rows
                .into_iter()
                .map(|(ext, path, count)| (path, (ext, count)))
                .collect();
            assert_eq!(
                by_path[&main_a.display().to_string()],
                (SID.to_string(), 12)
            );
            assert_eq!(
                by_path[&sub1_a.display().to_string()],
                (SUB1.to_string(), 4)
            );
            let (copy_id, copy_messages) = &by_path[&main_b.display().to_string()];
            assert_eq!(*copy_messages, expected_b_main);
            assert_ne!(copy_id, SID, "the copy needs an ID of its own");
            if arm == "append" {
                assert_eq!(*copy_id, format!("{SID}@--tmp-proj-b--"));
            }
            let sidecar = by_path.get(&sub1_b.display().to_string());
            assert_eq!(sidecar.is_some(), copied_sidecar_differs, "{by_path:?}");
            if let Some((sidecar_id, sidecar_messages)) = sidecar {
                assert_eq!(*sidecar_messages, expected_b_sub1);
                assert_ne!(sidecar_id, SUB1);
            }
            assert_eq!(
                by_path[&sub2_b.display().to_string()],
                (SUB2.to_string(), 4)
            );

            // Both project A and project B content must be searchable.
            assert!(
                search_hits(home, streaming, "marker_proja_main_000") >= 1,
                "arm={arm} project A content missing"
            );
            assert!(
                search_hits(home, streaming, unique_b_token) >= 1,
                "arm={arm} project B content missing"
            );
            assert!(
                search_hits(home, streaming, "marker_projb_sub2_000") >= 1,
                "arm={arm} project B sidecar 1 missing"
            );
            if arm == "fork" {
                assert!(
                    search_hits(home, streaming, "marker_projb_subfork_002") >= 1,
                    "arm={arm} diverging sidecar 0 missing"
                );
            }
        }
    }
}

/// A renamed project folder must not store its sessions a second time, whether
/// or not the session goes on afterwards. An exact mirror adds nothing either.
#[test]
fn gh592_omp_renamed_folder_or_mirror_keeps_one_conversation() {
    for streaming in ["1", "0"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path();
        let sessions = home.join(".omp/agent/sessions");
        let name = format!("{TS_PREFIX}_{SID}.jsonl");
        let original = sessions.join("--tmp-proj-a--").join(&name);
        write_omp_transcript(&original, SID, "/tmp/proj-a", 12, "proja_main", false);
        age_hours(&original, 2);
        run_index_ok(home, streaming);

        let mirror = sessions.join("--tmp-mirror--").join(&name);
        fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        fs::copy(&original, &mirror).unwrap();
        age_hours(&mirror, 2);
        run_index_ok(home, streaming);
        let rows = db_conversations(home);
        assert_eq!(rows.len(), 1, "streaming={streaming} mirror: {rows:?}");

        // Both files move, so no file is left where the session was indexed.
        fs::rename(sessions.join("--tmp-mirror--"), home.join("set-aside")).unwrap();
        fs::rename(
            sessions.join("--tmp-proj-a--"),
            sessions.join("--tmp-renamed--"),
        )
        .unwrap();
        run_index_ok(home, streaming);
        let renamed = sessions.join("--tmp-renamed--").join(&name);
        write_omp_transcript(&renamed, SID, "/tmp/proj-a", 2, "renamed_tail", true);
        age_hours(&renamed, 1);
        run_index_ok(home, streaming);
        run_index_ok(home, streaming);
        let rows = db_conversations(home);
        assert_eq!(rows.len(), 1, "streaming={streaming} renamed: {rows:?}");
        assert_eq!((rows[0].0.as_str(), rows[0].2), (SID, 14));
        assert_eq!(search_hits(home, streaming, "marker_renamed_tail_013"), 1);
    }
}

/// A session copied into a second folder and continued in both keeps two
/// conversations, and the copy keeps the ID it got first.
#[test]
fn gh592_omp_copy_continued_in_both_folders_keeps_its_first_id() {
    for streaming in ["1", "0"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path();
        let sessions = home.join(".omp/agent/sessions");
        let name = format!("{TS_PREFIX}_{SID}.jsonl");
        let original = sessions.join("--tmp-proj-a--").join(&name);
        let copy = sessions.join("--tmp-proj-b--").join(&name);
        write_omp_transcript(&original, SID, "/tmp/proj-a", 12, "shared", false);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(&original, &copy).unwrap();
        age_hours(&original, 2);
        run_index_ok(home, streaming);

        let scoped = format!("{SID}@--tmp-proj-b--");
        let mut expected = (12, 12);
        for (path, tag, added) in [
            (&copy, "copy_first", 2),
            (&original, "original_tail", 3),
            (&copy, "copy_second", 2),
        ] {
            write_omp_transcript(path, SID, "/tmp/proj-a", added, tag, true);
            age_hours(path, 1);
            if path == &copy {
                expected.1 += added as i64;
            } else {
                expected.0 += added as i64;
            }
            run_index_ok(home, streaming);
            assert_eq!(
                db_conversations(home),
                [
                    (SID.to_string(), original.display().to_string(), expected.0),
                    (scoped.clone(), copy.display().to_string(), expected.1),
                ],
                "streaming={streaming} after {tag}"
            );
        }
        assert_eq!(expected, (15, 16));
        assert_eq!(search_hits(home, streaming, "marker_original_tail_014"), 1);
        assert_eq!(search_hits(home, streaming, "marker_copy_second_015"), 1);
    }
}

#[test]
fn gh592_omp_both_folders_present_on_initial_index_and_followup_append_and_tamper_guard() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();

    // Both project A and project B exist from the very first run (fork arm).
    let (main_a, _sub1_a, main_b, _sub1_b, _sub2_b) = populate_arm(home, "fork");

    run_index_ok(home, "1");
    run_index_ok(home, "1");
    assert_eq!(db_conversations(home).len(), 5);
    assert!(search_hits(home, "1", "marker_proja_main_000") >= 1);
    assert!(search_hits(home, "1", "marker_projb_fork_006") >= 1);

    // Follow-up append to project B appends cleanly to project B's own row.
    write_omp_transcript(&main_b, SID, "/tmp/proj-b", 2, "projb_followup", true);
    age_hours(&main_b, 1);
    run_index_ok(home, "1");
    assert!(search_hits(home, "1", "marker_projb_followup_014") >= 1);
    assert_eq!(db_conversations(home).len(), 5);

    // Negative control: genuine in-place rewrite of project B (or project A)
    // must STILL fail closed with exit code 9 and preserve canonical history.
    let tampered = fs::read_to_string(&main_b)
        .unwrap()
        .replace("marker_projb_fork_006", "tampered_projb_fork_006");
    fs::write(&main_b, tampered).unwrap();
    age_hours(&main_b, 1);

    let output = cass(home, "1")
        .args(["index", "--json", "--no-progress-events"])
        .output()
        .expect("run tampered index");
    assert_eq!(
        output.status.code(),
        Some(9),
        "in-place tamper of disambiguated project B copy must still fail closed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("parse tampered json");
    assert_eq!(report["success"], false, "{report}");
    assert_eq!(search_hits(home, "1", "tampered_projb_fork_006"), 0);
    assert!(search_hits(home, "1", "marker_projb_fork_006") >= 1);
    assert!(search_hits(home, "1", "marker_proja_main_000") >= 1);
    assert!(main_a.exists());
}

/// GH #593: omp can give the sub-agent transcripts of two parent sessions in
/// one project folder the same ID. Both are kept, whichever is read first, and
/// every run succeeds. An exact copy in that folder is not stored again, and an
/// edit of a transcript is still refused.
#[test]
fn gh593_omp_subagents_of_two_parents_with_one_id_are_both_kept() {
    for (streaming, longer_first) in [("1", true), ("0", false), ("1", false), ("0", true)] {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path();
        let project = home.join(".omp/agent/sessions/--tmp-proj-a--");
        let later = "2026-11-01T12-00-00-000Z";
        let parents = [
            project.join(format!("{TS_PREFIX}_{SID}.jsonl")),
            project.join(format!("{later}_{SUB2}.jsonl")),
        ];
        write_omp_transcript(&parents[0], SID, "/tmp/proj-a", 2, "parent_one", false);
        write_omp_transcript(&parents[1], SUB2, "/tmp/proj-a", 2, "parent_two", false);
        let first = project.join(format!("{TS_PREFIX}_{SID}/0-Task.jsonl"));
        let second = project.join(format!("{later}_{SUB2}/0-Task.jsonl"));
        let (long, short) = if longer_first {
            (&first, &second)
        } else {
            (&second, &first)
        };
        write_omp_transcript(long, SUB1, "/tmp/proj-a", 14, "long_task", false);
        write_omp_transcript(short, SUB1, "/tmp/proj-a", 6, "short_task", false);
        for path in parents.iter().chain([&first, &second]) {
            age_hours(path, 2);
        }
        let case = format!("streaming={streaming} longer_first={longer_first}");
        run_index_ok(home, streaming);
        run_index_ok(home, streaming);
        let tasks = |home: &Path| {
            let mut counts: Vec<i64> = db_conversations(home)
                .into_iter()
                .filter(|(_, path, _)| path.ends_with("0-Task.jsonl"))
                .map(|(_, _, count)| count)
                .collect();
            counts.sort_unstable();
            counts
        };
        assert_eq!(tasks(home), [6, 14], "{case}");
        assert_eq!(db_conversations(home).len(), 4, "{case}");
        // A search word of zeros only matches every message, so each transcript's
        // second and last messages stand for it.
        for marker in [
            "marker_long_task_001",
            "marker_long_task_013",
            "marker_short_task_001",
            "marker_short_task_005",
        ] {
            assert_eq!(search_hits(home, streaming, marker), 1, "{case} {marker}");
        }

        // An exact copy of a transcript under a third parent folder.
        let copy = project.join("2026-11-01T14-00-00-000Z_copy/0-Task.jsonl");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(short, &copy).unwrap();
        age_hours(&copy, 1);
        run_index_ok(home, streaming);
        assert_eq!(tasks(home), [6, 14], "{case} copy");
        assert_eq!(
            search_hits(home, streaming, "marker_short_task_005"),
            1,
            "{case}"
        );

        // An edit is still a conflict and leaves the archive as it was.
        let edited = fs::read_to_string(long)
            .unwrap()
            .replace("marker_long_task_003", "edited_long_task_003");
        fs::write(long, edited).unwrap();
        age_hours(long, 1);
        let output = cass(home, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .output()
            .expect("run index after the edit");
        assert_eq!(output.status.code(), Some(9), "{case}");
        assert_eq!(
            search_hits(home, streaming, "edited_long_task_003"),
            0,
            "{case}"
        );
        assert_eq!(
            search_hits(home, streaming, "marker_long_task_003"),
            1,
            "{case}"
        );
    }
}
