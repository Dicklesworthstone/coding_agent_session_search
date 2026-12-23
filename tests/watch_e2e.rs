use std::path::Path;
use std::time::Duration;

use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::storage::sqlite::SqliteStorage;
use serde_json::Value;
use tempfile::TempDir;

mod util;
use util::cass_bin;

mod deferred_watch_sources {
    use super::*;
    use std::fs;
    use std::process::Child;
    use std::time::Instant;

    struct WatchChild(Child);

    impl Drop for WatchChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn cass(home: &Path, data: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::new(cass_bin());
        cmd.env_clear()
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("PATH", "")
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .current_dir(home)
            .arg("--data-dir")
            .arg(data);
        if let Ok(system_root) = dotenvy::var("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        cmd
    }

    fn indexed_watch_home() -> TempDir {
        let home = TempDir::new().expect("isolated watch home");
        let data = home.path().join("cass-data");
        let sessions = home.path().join(".codex/sessions");
        fs::create_dir_all(&sessions).expect("sessions directory");
        let baseline = sessions.join("rollout-baseline.jsonl");
        write_codex_session(&baseline, "baselinewatch", "baseline-watch");
        fs::File::options()
            .write(true)
            .open(&baseline)
            .expect("open baseline session for timestamp update")
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            )
            .expect("age baseline session");
        assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["index", "--full", "--json"])
            .timeout(Duration::from_secs(120))
            .assert()
            .success();
        home
    }

    fn start_watch(home: &Path, data: &Path, streaming: bool) -> (WatchChild, std::path::PathBuf) {
        start_watch_with_env(home, data, streaming, &[])
    }

    fn start_watch_with_env(
        home: &Path,
        data: &Path,
        streaming: bool,
        environment: &[(&str, &str)],
    ) -> (WatchChild, std::path::PathBuf) {
        start_watch_with_interval(home, data, streaming, Some("1"), environment)
    }

    fn start_watch_with_interval(
        home: &Path,
        data: &Path,
        streaming: bool,
        interval: Option<&str>,
        environment: &[(&str, &str)],
    ) -> (WatchChild, std::path::PathBuf) {
        // Retain each process's evidence across restarts. In particular a
        // successor must not truncate the stall event that explains why its
        // predecessor exited. Files avoid a full stderr/stdout pipe stalling
        // the watcher itself while the test waits for an indexing event.
        let (log, log_path) = tempfile::Builder::new()
            .prefix("watch-")
            .suffix(".stderr.log")
            .tempfile_in(home)
            .expect("watch log")
            .keep()
            .expect("retain watch log");
        let stdout =
            fs::File::create(log_path.with_extension("stdout.jsonl")).expect("watch JSON output");
        let mut command = cass(home, data);
        command
            // JSON mode suppresses the INFO readiness signal unless requested.
            .arg("--verbose")
            .args(["index", "--watch", "--json", "--no-progress-events"])
            .args(
                interval
                    .iter()
                    .flat_map(|seconds| ["--watch-interval", *seconds]),
            )
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "8")
            .env("CASS_STREAMING_INDEX", if streaming { "1" } else { "0" })
            .env("RUST_LOG", "info")
            .envs(environment.iter().copied());
        let mut child = WatchChild(
            command
                .stdout(stdout)
                .stderr(log)
                .spawn()
                .expect("start watch"),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let logs = fs::read_to_string(&log_path).expect("read watch log");
            if logs.contains("watch mode: minimum interval between scan cycles") {
                break;
            }
            assert!(
                child.0.try_wait().expect("watch status").is_none(),
                "watch exited: {logs}"
            );
            assert!(Instant::now() < deadline, "watch did not start: {logs}");
            std::thread::sleep(Duration::from_millis(100));
        }
        (child, log_path)
    }

    fn search(home: &Path, data: &Path, query: &str) -> Value {
        let output = assert_cmd::Command::from_std(cass(home, data))
            .args([
                "search",
                query,
                "--mode",
                "lexical",
                "--json",
                "--no-maintenance",
                "--timeout",
                "3000",
            ])
            .timeout(Duration::from_secs(5))
            .output()
            .expect("read-only search");
        assert!(
            output.status.success(),
            "search failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout).expect("search JSON");
        assert_ne!(
            result.pointer("/budget/timed_out").and_then(Value::as_bool),
            Some(true),
            "a timed-out search cannot prove absence: {result}"
        );
        assert!(result["hits"].is_array(), "search hit array: {result}");
        result
    }

    #[cfg(unix)]
    fn wait_for_hit(child: &mut WatchChild, home: &Path, data: &Path, log: &Path, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let logs = fs::read_to_string(log).expect("read resident watcher log");
            assert!(
                child.0.try_wait().expect("watch process status").is_none(),
                "resident watcher exited before indexing {needle}: {logs}"
            );
            let result = search(home, data, needle);
            let count = content_hit_count(&result, needle);
            assert!(count <= 1, "duplicate canonical search hit: {result}");
            if count == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "lost watch update {needle}: {logs}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_opencode_watch_publishes_historical_commits_from_an_open_wal() -> anyhow::Result<()> {
        use coding_agent_search::franken_sync::{Connection, params};

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let store = home.path().join(".local/share/opencode");
        fs::create_dir_all(&store)?;
        let database = store.join("opencode.db");
        let writer = Connection::open(database.to_string_lossy().as_ref())?;
        writer.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, slug TEXT, directory TEXT,
                                   title TEXT, version TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                                   time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                                time_created INTEGER, time_updated INTEGER, data TEXT);
             PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
        )?;
        let (mut child, log) = start_watch(home.path(), &data, true);
        let main_before = (fs::read(&database)?, fs::metadata(&database)?.modified()?);
        // Wait for each publication before issuing the next transaction.
        // A startup census alone cannot account for the second marker.
        for marker in ["firstliveopencodewal", "secondliveopencodewal"] {
            writer.execute_batch("BEGIN;")?;
            writer.execute_compat(
                "INSERT INTO session VALUES (?1, 'prj', 'slug', '/work', 'history', 'v1', 1234, 1234)",
                params![marker],
            )?;
            writer.execute_compat(
                r#"INSERT INTO message VALUES (?1, ?1, 1234, 1234, '{"role":"user"}')"#,
                params![marker],
            )?;
            let part = serde_json::json!({"type": "text", "text": marker}).to_string();
            writer.execute_compat(
                "INSERT INTO part VALUES (?1, ?1, ?1, 1234, 1234, ?2)",
                params![marker, part],
            )?;
            writer.execute_batch("COMMIT;")?;
            assert!(fs::metadata(store.join("opencode.db-wal"))?.len() > 32);
            assert_eq!(
                (fs::read(&database)?, fs::metadata(&database)?.modified()?),
                main_before
            );
            wait_for_hit(&mut child, home.path(), &data, &log, marker);
        }
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "firstliveopencodewal"),
                "firstliveopencodewal"
            ),
            1
        );
        Ok(())
    }

    #[cfg(unix)]
    fn append_user(path: &Path, needle: &str) {
        use std::io::Write;

        let message = serde_json::json!({
            "timestamp": "2025-09-30T15:43:00.000Z",
            "type": "response_item",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": needle}]
            }
        });
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open source for an actual append");
        writeln!(file, "{message}").expect("append complete source event");
    }

    #[cfg(unix)]
    fn append_claude_user(path: &Path, needle: &str, session_id: &str) {
        use std::io::Write;

        let message = serde_json::json!({
            "type": "user", "cwd": "/workspace", "sessionId": session_id,
            "message": {"role": "user", "content": needle},
            "timestamp": "2025-11-12T18:32:00.000Z"
        });
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open Claude source for append");
        writeln!(file, "{message}").expect("append complete Claude source event");
    }

    #[cfg(unix)]
    fn snapshot_mirror(data: &Path) -> Vec<(std::path::PathBuf, Vec<u8>, std::time::SystemTime)> {
        let root = data.join("raw-mirror/v1");
        let mut paths = vec![root.join(".usage-generation")];
        let mut directories = vec![root.join("manifests"), root.join("blobs")];
        // Only a whole-file capture leaves a source cache. The verified prefix
        // of a Codex or Claude Code session is proved by its own receipt.
        directories.extend(Some(root.join("capture-cache")).filter(|cache| cache.exists()));
        for directory in directories {
            for entry in walkdir::WalkDir::new(directory) {
                let entry = entry.expect("enumerate preserved mirror files");
                if entry.file_type().is_file() {
                    paths.push(entry.into_path());
                }
            }
        }
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).expect("read preserved mirror file");
                let modified = fs::metadata(&path)
                    .expect("preserved mirror metadata")
                    .modified()
                    .expect("preserved mirror modification time");
                (path, bytes, modified)
            })
            .collect()
    }

    #[cfg(unix)]
    fn assert_openclaw_watch_preserves_historical_activity(state_override: bool) {
        use coding_agent_search::franken_sync::compat::ParamValue;
        use coding_agent_search::franken_sync::{Connection, FrankenError};
        use std::time::{SystemTime, UNIX_EPOCH};

        const OLD: i64 = 1_780_000_000_000;
        const SEED: &str = "History title\nopenclawwatchseedclock";
        const EARLIER: &str = "Earlier title\nopenclawwatcholdhistoryclock";
        const APPEND: &str = "openclawwatchhistoricalappendclock";
        const WAL_APPEND: &str = "openclawwatchwalhistoryclock";
        const FRESH: &str = "Fresh title\nopenclawwatchfreshclock";
        const LATE_SEED: &str = "Late title\nopenclawwatchlateagentseed";
        const LATE_APPEND: &str = "openclawwatchlateagentwal";

        fn insert(writer: &Connection, session: &str, seq: i64, at: i64, content: &str) {
            let event = serde_json::json!({
                "type": "message", "message": {"role": "user", "content": content}
            })
            .to_string();
            writer
                .execute_compat(
                    "INSERT INTO transcript_events VALUES (?1, ?2, ?3, ?4)",
                    &[
                        ParamValue::from(session),
                        ParamValue::from(seq),
                        ParamValue::from(event.as_str()),
                        ParamValue::from(at),
                    ],
                )
                .expect("commit provider transcript event");
        }

        fn provider_bundle(database: &Path) -> Vec<Option<(Vec<u8>, SystemTime)>> {
            ["", "-wal", "-shm"]
                .into_iter()
                .map(|suffix| {
                    let mut name = database.as_os_str().to_os_string();
                    name.push(suffix);
                    let path = std::path::PathBuf::from(name);
                    match fs::read(&path) {
                        Ok(bytes) => {
                            Some((bytes, fs::metadata(&path).unwrap().modified().unwrap()))
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => panic!("cannot snapshot {}: {error}", path.display()),
                    }
                })
                .collect()
        }

        fn canonical_rows(data: &Path) -> Vec<(i64, String, String, i64, i64, String, i64)> {
            let storage = SqliteStorage::open_readonly(&data.join("agent_search.db"))
                .expect("inspect canonical history");
            storage
                .raw()
                .query_map_collect(
                    "SELECT c.id, c.external_id, c.source_path, m.id, m.idx, m.content, m.created_at \
                     FROM conversations c JOIN messages m ON m.conversation_id = c.id \
                     ORDER BY c.id, m.idx",
                    &[],
                    |row| {
                        Ok((
                            row.get_typed(0)?,
                            row.get_typed(1)?,
                            row.get_typed(2)?,
                            row.get_typed(3)?,
                            row.get_typed(4)?,
                            row.get_typed(5)?,
                            row.get_typed(6)?,
                        ))
                    },
                )
                .expect("read canonical message identities")
        }

        fn wait_for_database_polling(child: &mut WatchChild, log: &Path, database: &Path) {
            let expected = format!(
                "polling {} for database commits",
                database.parent().unwrap().display()
            );
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let logs = fs::read_to_string(log).expect("read database poll enrollment");
                assert!(
                    child
                        .0
                        .try_wait()
                        .expect("watch status during enrollment")
                        .is_none(),
                    "watcher exited before database poll enrollment: {logs}"
                );
                if logs.contains(&expected) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "database never enrolled in polling: {expected}: {logs}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let home = TempDir::new().expect("isolated OpenClaw watch home");
        let canonical_home = fs::canonicalize(home.path()).expect("canonical fixture home");
        let data = canonical_home.as_path().join("cass-data");
        let state_dir = canonical_home.as_path().join(".openclaw");
        let database = state_dir.join("agents/openclaw/agent/openclaw-agent.sqlite");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        let seed_writer = Connection::open(database.to_string_lossy().into_owned()).unwrap();
        seed_writer.execute("PRAGMA journal_mode = DELETE").unwrap();
        seed_writer
            .execute(
                "CREATE TABLE transcript_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, \
                 event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq))",
            )
            .unwrap();
        insert(&seed_writer, "historical", 1, OLD + 1_000, SEED);
        insert(&seed_writer, "earlier", 1, OLD - 90_000, EARLIER);
        seed_writer.close().unwrap();
        assert_cmd::Command::from_std(cass(canonical_home.as_path(), &data))
            .env("CASS_RAW_MIRROR_MIN_FREE_BYTES", "0")
            .args(["index", "--full", "--json", "--no-progress-events"])
            .timeout(Duration::from_secs(120))
            .assert()
            .success();
        let initial = canonical_rows(&data);
        assert_eq!(initial.len(), 2);
        let writer = Connection::open(database.to_string_lossy().into_owned()).unwrap();
        writer.execute("PRAGMA journal_mode = WAL").unwrap();
        writer.execute("PRAGMA wal_autocheckpoint = 0").unwrap();

        let override_path = state_dir.to_string_lossy().into_owned();
        let mut environment = vec![("CASS_RAW_MIRROR_MIN_FREE_BYTES", "0")];
        if state_override {
            environment.push(("OPENCLAW_STATE_DIR", override_path.as_str()));
        }
        let (mut child, log) =
            start_watch_with_env(canonical_home.as_path(), &data, true, &environment);
        // Linux native events can hide missing broad-root polling. Require the
        // actual fallback enrollment on every platform before committing.
        wait_for_database_polling(&mut child, &log, &database);
        let before_commit = provider_bundle(&database);
        let fresh_at = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        assert!(OLD + 3_000 < fresh_at - 10_000);
        insert(&writer, "historical", 2, OLD + 2_000, APPEND);
        insert(&writer, "fresh-control", 1, fresh_at, FRESH);
        // An ordinary watcher read can briefly own a WAL reader mark.
        // Retry only busy checkpoint outcomes, never the committed inserts.
        let checkpoint_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                child
                    .0
                    .try_wait()
                    .expect("watcher status during checkpoint")
                    .is_none(),
                "watcher exited before provider checkpoint completed"
            );
            let checkpoint: Result<Vec<(i64, i64, i64)>, FrankenError> =
                writer.query_map_collect("PRAGMA wal_checkpoint(TRUNCATE)", &[], |row| {
                    Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?))
                });
            match &checkpoint {
                Ok(rows) if rows.as_slice() == [(0, 0, 0)] => break,
                Ok(rows) if matches!(rows.as_slice(), [(1, _, _)]) => {}
                Err(FrankenError::Busy) => {}
                _ => panic!("unexpected provider checkpoint outcome: {checkpoint:?}"),
            }
            assert!(
                Instant::now() < checkpoint_deadline,
                "provider checkpoint remained busy: {checkpoint:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Keep main-DB mtime behind the published watch watermark. A later
        // WAL-only notification must not depend on that older main-file mtime.
        let database_at = u64::try_from(fresh_at - 10_000).unwrap();
        fs::File::options()
            .write(true)
            .open(&database)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(database_at))
            .unwrap();
        let checkpointed = provider_bundle(&database);
        assert_ne!(checkpointed[0], before_commit[0]);
        wait_for_hit(
            &mut child,
            canonical_home.as_path(),
            &data,
            &log,
            "openclawwatchfreshclock",
        );
        wait_for_hit(&mut child, canonical_home.as_path(), &data, &log, APPEND);
        assert_eq!(provider_bundle(&database), checkpointed);

        let watermark_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state: Value = match fs::read(data.join("watch_state.json")) {
                Ok(bytes) => serde_json::from_slice(&bytes).expect("watch-state JSON"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
                Err(error) => panic!("cannot read watch state: {error}"),
            };
            if state["m"]["ow"]
                .as_i64()
                .is_some_and(|value| value >= fresh_at)
            {
                break;
            }
            assert!(
                Instant::now() < watermark_deadline,
                "watch watermark: {state}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        insert(&writer, "historical", 3, OLD + 3_000, WAL_APPEND);
        let wal_committed = provider_bundle(&database);
        assert_eq!(wal_committed[0], checkpointed[0], "main DB must not change");
        assert_ne!(wal_committed[1], checkpointed[1]);
        assert!(wal_committed[1].as_ref().unwrap().0.len() > 32);
        wait_for_hit(
            &mut child,
            canonical_home.as_path(),
            &data,
            &log,
            WAL_APPEND,
        );
        assert_eq!(provider_bundle(&database), wal_committed);

        let late_provider = if state_override {
            // Install a complete new agent store under the already-watched
            // broad root. Preparing it outside that root avoids exposing a
            // half-created schema to an unrelated native notification.
            let staged_agent = canonical_home.join("late-agent-staging");
            let staged_database = staged_agent.join("agent/openclaw-agent.sqlite");
            fs::create_dir_all(staged_database.parent().unwrap()).unwrap();
            let late_seed_writer =
                Connection::open(staged_database.to_string_lossy().into_owned()).unwrap();
            late_seed_writer
                .execute("PRAGMA journal_mode = DELETE")
                .unwrap();
            late_seed_writer
                .execute(
                    "CREATE TABLE transcript_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, \
                     event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq))",
                )
                .unwrap();
            insert(&late_seed_writer, "historical", 1, OLD - 60_000, LATE_SEED);
            // Persist WAL mode before any watcher can contend with the change.
            late_seed_writer
                .execute("PRAGMA journal_mode = WAL")
                .unwrap();
            late_seed_writer.close().unwrap();
            let late_agent = state_dir.join("agents/late");
            fs::rename(&staged_agent, &late_agent).unwrap();
            let late_database = late_agent.join("agent/openclaw-agent.sqlite");
            let late_writer =
                Connection::open(late_database.to_string_lossy().into_owned()).unwrap();
            late_writer
                .execute("PRAGMA wal_autocheckpoint = 0")
                .unwrap();
            let late_seeded = provider_bundle(&late_database);

            wait_for_database_polling(&mut child, &log, &late_database);
            wait_for_hit(
                &mut child,
                canonical_home.as_path(),
                &data,
                &log,
                "openclawwatchlateagentseed",
            );
            assert_eq!(provider_bundle(&late_database), late_seeded);
            fs::File::options()
                .write(true)
                .open(&late_database)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_millis(database_at))
                .unwrap();
            let late_before = provider_bundle(&late_database);
            insert(&late_writer, "historical", 2, OLD - 59_000, LATE_APPEND);
            let late_committed = provider_bundle(&late_database);
            assert_eq!(
                late_committed[0], late_before[0],
                "late commit must remain WAL-only"
            );
            assert_ne!(late_committed[1], late_before[1]);
            assert!(late_committed[1].as_ref().unwrap().0.len() > 32);
            wait_for_hit(
                &mut child,
                canonical_home.as_path(),
                &data,
                &log,
                LATE_APPEND,
            );
            assert_eq!(provider_bundle(&late_database), late_committed);
            for needle in ["openclawwatchlateagentseed", LATE_APPEND] {
                assert_eq!(
                    content_hit_count(&search(canonical_home.as_path(), &data, needle), needle),
                    1,
                    "newly discovered agent history must remain searchable: {needle}"
                );
            }
            Some((late_writer, late_database, late_committed))
        } else {
            None
        };
        assert_eq!(provider_bundle(&database), wal_committed);

        for needle in [
            "openclawwatchseedclock",
            "openclawwatcholdhistoryclock",
            "openclawwatchfreshclock",
            APPEND,
            WAL_APPEND,
        ] {
            assert_eq!(
                content_hit_count(&search(canonical_home.as_path(), &data, needle), needle),
                1,
                "each historical or new message must remain searchable once: {needle}"
            );
        }
        child
            .0
            .kill()
            .expect("stop watcher before canonical inspection");
        child.0.wait().expect("reap watcher");

        let after = canonical_rows(&data);
        assert_eq!(
            after.len(),
            if state_override { 7 } else { 5 },
            "no hidden or duplicate canonical messages"
        );
        assert!(initial.iter().all(|row| after.contains(row)));
        assert_eq!(
            after
                .iter()
                .map(|row| row.0)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            if state_override { 4 } else { 3 }
        );
        let canonical_source = fs::canonicalize(&database).unwrap();
        let canonical_late_source = late_provider
            .as_ref()
            .map(|(_, database, _)| fs::canonicalize(database).unwrap());
        assert!(after.iter().all(|row| {
            let source = fs::canonicalize(&row.2).unwrap();
            if row.1 == "late/historical" {
                canonical_late_source.as_ref() == Some(&source)
            } else {
                source == canonical_source
            }
        }));
        let historical: Vec<_> = after
            .iter()
            .filter(|row| row.1 == "historical")
            .map(|row| (row.4, row.5.as_str(), row.6))
            .collect();
        assert_eq!(
            historical,
            [
                (0, SEED, OLD + 1_000),
                (1, APPEND, OLD + 2_000),
                (2, WAL_APPEND, OLD + 3_000)
            ]
        );
        if state_override {
            let late_history: Vec<_> = after
                .iter()
                .filter(|row| row.1 == "late/historical")
                .map(|row| (row.4, row.5.as_str(), row.6))
                .collect();
            assert_eq!(
                late_history,
                [(0, LATE_SEED, OLD - 60_000), (1, LATE_APPEND, OLD - 59_000)]
            );
        }
        let watch_state = fs::read(data.join("watch_state.json")).unwrap();
        for _ in 0..2 {
            assert_cmd::Command::from_std(cass(canonical_home.as_path(), &data))
                .env("CASS_RAW_MIRROR_MIN_FREE_BYTES", "0")
                .args(["index", "--watch-once"])
                .arg(&database)
                .args(["--json", "--no-progress-events"])
                .timeout(Duration::from_secs(120))
                .assert()
                .success();
            assert_eq!(
                canonical_rows(&data),
                after,
                "unchanged refresh is idempotent"
            );
            assert_eq!(
                fs::read(data.join("watch_state.json")).unwrap(),
                watch_state
            );
            assert_eq!(provider_bundle(&database), wal_committed);
            if let Some((_, late_database, late_snapshot)) = &late_provider {
                assert_eq!(provider_bundle(late_database), *late_snapshot);
            }
        }
        writer.close_without_checkpoint().unwrap();
        if let Some((late_writer, _, _)) = late_provider {
            late_writer.close_without_checkpoint().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn watch_openclaw_native_commits_with_historical_activity_are_searchable() {
        assert_openclaw_watch_preserves_historical_activity(false);
    }

    // The state override supplies a broad agents root; both its initial store
    // and a later-created agent must enroll in held-open WAL polling.
    #[cfg(unix)]
    #[test]
    fn watch_openclaw_state_override_preserves_historical_activity() {
        assert_openclaw_watch_preserves_historical_activity(true);
    }

    /// On the default settings, a message appended to a live session becomes
    /// searchable soon while its writer keeps the file open. The second append
    /// comes right after the scan that found the first one, so it waits for a
    /// whole pause. That used to be 30 seconds however little a scan cost.
    #[cfg(unix)]
    #[test]
    fn watch_default_pause_makes_successive_appends_searchable_soon() {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let claude = home.path().join(".claude/projects/-test/live.jsonl");
        fs::create_dir_all(claude.parent().unwrap()).unwrap();
        write_claude_session_with_id(&claude, "defaultclaudehistory", "default-claude");
        let codex = home
            .path()
            .join(".codex/sessions/rollout-default-live.jsonl");
        write_codex_session(&codex, "defaultcodexhistory", "default-codex");
        let _writers = [&claude, &codex].map(|path| {
            fs::OpenOptions::new()
                .append(true)
                .open(path)
                .expect("hold the live session open")
        });
        let (mut watcher, log) = start_watch_with_interval(
            home.path(),
            &data,
            true,
            None,
            &[("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "120")],
        );
        let mut waited = Vec::new();
        for round in ["first", "second"] {
            let needles = [
                format!("defaultclaude{round}needle"),
                format!("defaultcodex{round}needle"),
            ];
            append_claude_user(&claude, &needles[0], "default-claude");
            append_user(&codex, &needles[1]);
            let appended = Instant::now();
            for needle in &needles {
                wait_for_hit(&mut watcher, home.path(), &data, &log, needle);
            }
            waited.push(appended.elapsed());
        }
        // Where a scan waits for a busy disk, a longer pause follows it. So the
        // limit is the pause this watcher chose, which must fit its scan.
        let log = fs::read_to_string(&log).expect("read watch log");
        let field = |line: &str, name: &str| -> u64 {
            let value = line.split_once(name).expect("field of the pause").1;
            let digits = value.split(' ').next().unwrap_or_default();
            digits.parse().expect("milliseconds")
        };
        let mut longest = 0;
        for line in log
            .lines()
            .filter(|line| line.contains("pausing before the next scan"))
        {
            let (scan, pause) = (field(line, "scan_ms="), field(line, "pause_ms="));
            let expected = (20 * scan).clamp(3_000, 30_000);
            assert!(pause.abs_diff(expected) <= 20, "{line}");
            longest = longest.max(pause);
        }
        assert!(longest > 0, "no pause was logged: {log}");
        assert!(
            waited[1] < Duration::from_millis(longest) + Duration::from_secs(10),
            "appends became searchable after {waited:?}, with pauses up to {longest} ms"
        );
    }

    /// A live session that is cut back in place and then goes on differently
    /// is never stored twice, and the watcher keeps serving other sessions.
    #[cfg(unix)]
    #[test]
    fn watch_stores_a_truncated_live_session_once() {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let claude = home.path().join(".claude/projects/-test/live.jsonl");
        fs::create_dir_all(claude.parent().unwrap()).unwrap();
        write_claude_session_with_id(&claude, "truncatekeptneedle", "truncate-claude");
        let codex = home
            .path()
            .join(".codex/sessions/rollout-truncate-live.jsonl");
        write_codex_session(&codex, "truncatebystander", "truncate-codex");
        let writer = fs::OpenOptions::new()
            .append(true)
            .open(&claude)
            .expect("hold the live session open");
        let kept = fs::metadata(&claude).unwrap().len();
        let (mut watcher, log) = start_watch(home.path(), &data, true);
        append_claude_user(&claude, "truncatedroppedneedle", "truncate-claude");
        for needle in ["truncatekeptneedle", "truncatedroppedneedle"] {
            wait_for_hit(&mut watcher, home.path(), &data, &log, needle);
        }

        writer.set_len(kept).expect("cut the live session back");
        append_claude_user(&claude, "truncatereplacedneedle", "truncate-claude");
        for round in ["one", "two", "three"] {
            // Another session's message proves that a scan ran after the cut.
            let needle = format!("truncatescan{round}needle");
            append_user(&codex, &needle);
            wait_for_hit(&mut watcher, home.path(), &data, &log, &needle);
            for (needle, at_least) in [
                ("truncatekeptneedle", 1),
                ("truncatedroppedneedle", 0),
                ("truncatereplacedneedle", 0),
            ] {
                let result = search(home.path(), &data, needle);
                let hits = content_hit_count(&result, needle);
                assert!(
                    (at_least..=1).contains(&hits),
                    "{needle} after scan {round}: {result}"
                );
            }
        }
    }

    fn assert_deferred_source_retried(skipped_at_startup: bool, streaming: bool) {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        // Droid (Factory) sessions are still deferred whole. Codex and Claude
        // Code sessions are read up to their last complete record while they
        // are written; the held-writer test below covers that (GH #563).
        let deferred = home.path().join(".factory/sessions/-test/deferred.jsonl");
        fs::create_dir_all(deferred.parent().unwrap()).unwrap();
        if skipped_at_startup {
            write_factory_session(&deferred, "deferredwatchneedle", "deferred-watch");
        }
        let (mut child, log_path) = start_watch(home.path(), &data, streaming);
        if !skipped_at_startup {
            // Exactly one source write after the actual watcher is installed.
            // Neither this source nor its directory is touched again.
            write_factory_session(&deferred, "deferredwatchneedle", "deferred-watch");
        }
        let before = fs::read(&deferred).expect("deferred source bytes");
        let modified = fs::metadata(&deferred)
            .expect("source metadata")
            .modified()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut observed_early_absence = false;
        loop {
            let logs = fs::read_to_string(&log_path).expect("read watch log");
            let skips = logs
                .lines()
                .filter(|line| {
                    line.contains("deferred.jsonl")
                        && line
                            .contains("skipping session source that appears to be actively written")
                })
                .count();
            assert!(
                child.0.try_wait().expect("watch status").is_none(),
                "watch exited: {logs}"
            );
            if skips > 0 {
                let result = search(home.path(), &data, "deferredwatchneedle");
                let hits = content_hit_count(&result, "deferredwatchneedle");
                if modified.elapsed().expect("source age") < Duration::from_secs(8) {
                    assert_eq!(hits, 0, "recently modified source was indexed: {result}");
                    observed_early_absence = true;
                } else {
                    assert!(
                        observed_early_absence,
                        "missed the recent-write window before checking absence: {logs}"
                    );
                }
                // Discovery and post-parse filtering can both log a refusal in
                // one scan. Actual search absence above is the safety oracle.
                if skips >= 2 && hits == 1 {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "a source skipped {skips} times never became searchable without a second event: {logs}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(fs::read(&deferred).expect("source after retry"), before);
        assert_eq!(
            fs::metadata(&deferred).unwrap().modified().unwrap(),
            modified
        );
    }

    #[test]
    fn watch_retries_active_event_without_another_source_write() {
        assert_deferred_source_retried(false, true);
    }

    #[test]
    fn watch_retries_active_startup_source_after_streaming_scan() {
        assert_deferred_source_retried(true, true);
    }

    #[test]
    fn watch_retries_active_startup_source_after_batch_scan() {
        assert_deferred_source_retried(true, false);
    }

    // Linux exposes writable descriptors through /proc. The isolated command
    // deliberately has no PATH, so this does not claim macOS lsof coverage.
    #[cfg(target_os = "linux")]
    #[test]
    fn watch_retains_writer_held_source_after_another_deferred_source_is_indexed() {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let sessions = home.path().join(".factory/sessions/-test");
        fs::create_dir_all(&sessions).unwrap();
        let completed = sessions.join("completed.jsonl");
        let held = sessions.join("held.jsonl");
        write_factory_session(&completed, "completedwatchneedle", "completed-watch");
        write_factory_session(&held, "heldwatchneedle", "held-watch");
        let writer = fs::OpenOptions::new()
            .append(true)
            .open(&held)
            .expect("hold a real writable source descriptor");
        let before_completed = fs::read(&completed).expect("completed source bytes");
        let before_held = fs::read(&held).expect("held source bytes");
        let completed_modified = fs::metadata(&completed).unwrap().modified().unwrap();
        let held_modified = fs::metadata(&held).unwrap().modified().unwrap();
        let (mut child, log_path) = start_watch(home.path(), &data, true);
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut writer_skips_after_completed = None;
        loop {
            let logs = fs::read_to_string(&log_path).expect("read watch log");
            assert!(
                child.0.try_wait().expect("watch status").is_none(),
                "watch exited: {logs}"
            );
            let result = search(
                home.path(),
                &data,
                "completedwatchneedle OR heldwatchneedle",
            );
            assert_eq!(
                content_hit_count(&result, "heldwatchneedle"),
                0,
                "writer-held source became searchable before its descriptor closed: {result}"
            );
            // Read after the successful search: counts sampled before it could
            // mistake two refusals within that same scan for a later retry.
            let logs = fs::read_to_string(&log_path).expect("read watch log after search");
            let writer_skips = logs
                .lines()
                .filter(|line| {
                    line.contains("held.jsonl")
                        && line.contains("WritableFileDescriptor")
                        && line
                            .contains("skipping session source that appears to be actively written")
                })
                .count();
            if content_hit_count(&result, "completedwatchneedle") == 1 && writer_skips > 0 {
                if writer_skips_after_completed.is_some_and(|previous| writer_skips > previous) {
                    break;
                }
                writer_skips_after_completed.get_or_insert(writer_skips);
            }
            assert!(
                Instant::now() < deadline,
                "completed source did not become searchable while the other source stayed pending: {logs}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        let logs = fs::read_to_string(&log_path).expect("read watch deferral evidence");
        for source in ["completed.jsonl", "held.jsonl"] {
            assert!(
                logs.lines().any(|line| {
                    line.contains(source)
                        && line.contains("RecentlyModified")
                        && line
                            .contains("skipping session source that appears to be actively written")
                }),
                "both sources must have entered the deferred queue: {source}: {logs}"
            );
        }

        // Closing a writable descriptor may emit CLOSE_WRITE on Linux. The
        // three tests above prove the separate no-further-event contract; this
        // phase proves a fresh writer snapshot admits the now-closed source.
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let logs = fs::read_to_string(&log_path).expect("read watch log");
            assert!(
                child.0.try_wait().expect("watch status").is_none(),
                "watch exited: {logs}"
            );
            let result = search(
                home.path(),
                &data,
                "completedwatchneedle OR heldwatchneedle",
            );
            assert_eq!(content_hit_count(&result, "completedwatchneedle"), 1);
            if content_hit_count(&result, "heldwatchneedle") == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "closed source did not become searchable with a fresh writer snapshot: {logs}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(fs::read(&completed).unwrap(), before_completed);
        assert_eq!(fs::read(&held).unwrap(), before_held);
        assert_eq!(
            fs::metadata(&completed).unwrap().modified().unwrap(),
            completed_modified
        );
        assert_eq!(
            fs::metadata(&held).unwrap().modified().unwrap(),
            held_modified
        );
    }

    // The real cass child sees this test process's append descriptor in /proc.
    // No writer-close event is allowed to make either positive assertion pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn complete_codex_with_held_writer_indexes_and_retries_unterminated_watch_tail() {
        use std::io::Write;

        fn canonical_messages(data: &Path, source: &Path) -> Vec<(i64, i64, i64, String)> {
            let storage = SqliteStorage::open_readonly(&data.join("agent_search.db"))
                .expect("read held-writer canonical history");
            storage
                .raw()
                .query_map_collect(
                    "SELECT c.id, m.id, m.idx, m.content \
                     FROM conversations c JOIN messages m ON m.conversation_id = c.id \
                     WHERE c.source_path = ?1 ORDER BY c.id, m.idx",
                    &[source.to_string_lossy().as_ref().into()],
                    |row| {
                        Ok((
                            row.get_typed(0)?,
                            row.get_typed(1)?,
                            row.get_typed(2)?,
                            row.get_typed(3)?,
                        ))
                    },
                )
                .expect("read canonical source identities")
        }

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let source = home
            .path()
            .join(".codex/sessions/rollout-idle-writer.jsonl");
        write_codex_session(&source, "heldcodexinitialneedle", "held-codex");
        let mut writer = fs::OpenOptions::new().append(true).open(&source).unwrap();
        writer
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
            .unwrap();
        let bytes = fs::read(&source).unwrap();
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["index", "--json", "--no-progress-events"])
            .timeout(Duration::from_secs(120))
            .assert()
            .success();
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "heldcodexinitialneedle"),
                "heldcodexinitialneedle"
            ),
            1
        );
        let initial_rows = canonical_messages(&data, &source);
        assert_eq!(initial_rows.len(), 2);

        // An unchanged rerun must retain the same conversation/message IDs,
        // even though the provider still holds its source open for appending.
        assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["index", "--json", "--no-progress-events"])
            .timeout(Duration::from_secs(120))
            .assert()
            .success();
        assert_eq!(canonical_messages(&data, &source), initial_rows);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), modified);

        let (mut watcher, log_path) = start_watch_with_env(
            home.path(),
            &data,
            true,
            &[("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "3600")],
        );
        let append = serde_json::json!({
            "timestamp":"2025-09-30T15:45:00.000Z",
            "type":"response_item",
            "payload":{"type":"message","role":"user","content":[
                {"type":"input_text","text":"heldcodexappendneedle"}
            ]}
        })
        .to_string();
        let split = append.len() - 1;
        writer.write_all(&append.as_bytes()[..split]).unwrap();
        writer.flush().unwrap();
        let logs_before_append = fs::read_to_string(&log_path).unwrap().len();
        // GH #559/#563: an actively written rollout is no longer skipped as a
        // whole. The watcher admits its verified prefix of complete records
        // and leaves the unterminated tail for a later scan. Wait for a Codex
        // scan cycle that admitted this source after the partial append (the
        // log offset is taken once the partial record is flushed); the
        // assertions below prove the tail stayed out of the archive.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let logs = fs::read_to_string(&log_path).unwrap();
            assert!(watcher.0.try_wait().unwrap().is_none(), "{logs}");
            let after_append = &logs[logs_before_append.min(logs.len())..];
            let admitted_prefix = after_append.find("admitting guarded Codex record prefix");
            if let Some(offset) = admitted_prefix
                && after_append[offset..]
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("rollout-idle-writer.jsonl"))
                && after_append[offset..].contains("watch_scan kind=Codex")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "unfinished source was not deferred: {logs}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "heldcodexappendneedle"),
                "heldcodexappendneedle"
            ),
            0
        );
        assert_eq!(canonical_messages(&data, &source), initial_rows);

        writer.write_all(&append.as_bytes()[split..]).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        wait_for_hit(
            &mut watcher,
            home.path(),
            &data,
            &log_path,
            "heldcodexappendneedle",
        );
        let final_rows = canonical_messages(&data, &source);
        assert_eq!(final_rows.len(), 3);
        assert_eq!(&final_rows[..2], initial_rows.as_slice());
        assert_eq!(
            final_rows
                .iter()
                .filter(|row| row.3 == "heldcodexappendneedle")
                .count(),
            1
        );
        assert_eq!(
            fs::read(&source).unwrap(),
            [bytes, append.into_bytes(), vec![b'\n']].concat()
        );
        drop(writer);
    }

    /// GH #538: exercise a resident watcher, including repeated source discovery
    /// and recovery after interruption. The raw-mirror unit workload covers the
    /// reporter's 20,816-file inventory; this test keeps 128 real preserved
    /// sources alongside a small canonical archive so DB fixture creation does
    /// not hide the watch-cycle behavior under test.
    // The persisted capture cache has strong inode/ctime fingerprints on Unix.
    #[cfg(unix)]
    #[test]
    fn gh538_live_watch_preserves_idle_mirror_and_recovers_repeated_updates() {
        use coding_agent_search::raw_mirror::{RawMirrorCaptureInput, capture_source_file};

        const STALL_ABORT_SECS: u64 = 20;

        fn age_source(path: &Path, seconds: u64) {
            fs::File::options()
                .write(true)
                .open(path)
                .expect("open fixture for timestamp update")
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .expect("set fixture modification time");
        }

        fn staging_modified(data: &Path) -> std::time::SystemTime {
            fs::metadata(data.join("raw-mirror/v1/tmp"))
                .expect("mirror staging directory")
                .modified()
                .expect("staging directory modification time")
        }

        // An unchanged Codex session is discovered again without being captured
        // again, so count the scans themselves.
        fn scan_count(logs: &str) -> usize {
            logs.lines()
                .filter(|line| line.contains("watch_scan kind=Codex"))
                .count()
        }

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let archived_sources = home.path().join("preserved-sources");
        fs::create_dir(&archived_sources).expect("preserved fixture directory");
        for index in 0..128 {
            let source = archived_sources.join(format!("rollout-{index:04}.jsonl"));
            write_codex_session(
                &source,
                &format!("preservedsource{index:04}"),
                &format!("preserved-source-{index:04}"),
            );
            capture_source_file(RawMirrorCaptureInput {
                data_dir: &data,
                provider: "codex",
                source_id: "local",
                origin_kind: "local",
                origin_host: None,
                source_path: &source,
                db_links: &[],
            })
            .expect("capture real archived source");
        }
        let expected_idle_mirror = snapshot_mirror(&data);
        let expected_idle_staging = staging_modified(&data);
        assert_eq!(
            expected_idle_mirror.len(),
            387,
            "128 whole-file captures (manifest, blob, source cache), the baseline's prefix \
             capture (manifest, blob) and the generation fence"
        );

        let stall_abort_secs = STALL_ABORT_SECS.to_string();
        let environment = [
            ("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0"),
            ("CASS_INDEX_STALL_DETECT_SECS", "5"),
            ("CASS_INDEX_STALL_ABORT_SECS", stall_abort_secs.as_str()),
            ("CASS_INDEX_FINALIZE_ABORT_SECS", stall_abort_secs.as_str()),
            ("RUST_LOG", "info,coding_agent_search::indexer=debug"),
        ];
        let (mut child, log_path) = start_watch_with_env(home.path(), &data, true, &environment);
        let watch_started = Instant::now();
        let sessions = home.path().join(".codex/sessions");

        // Each marker generates a real filesystem notification under the
        // watched root. Its old timestamp admits rediscovery of the unchanged
        // baseline without modifying that source's strong cache fingerprint.
        // An unrelated suffix keeps the marker out of the connector's input.
        // Keep doing real discovery work beyond the configured abort window,
        // even when the first three cycles finish quickly on this machine.
        let mut cycle = 0;
        while cycle < 3 || watch_started.elapsed() <= Duration::from_secs(STALL_ABORT_SECS) {
            let previous = scan_count(&fs::read_to_string(&log_path).unwrap());
            let marker = sessions.join(format!("rediscover-{cycle}.marker"));
            fs::write(&marker, b"root discovery notification").expect("emit filesystem event");
            age_source(&marker, 1_600_000_000);
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let logs = fs::read_to_string(&log_path).expect("read scan evidence");
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "watch exited: {logs}"
                );
                if scan_count(&logs) > previous {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "duplicate discovery never ran: {logs}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(
                snapshot_mirror(&data),
                expected_idle_mirror,
                "unchanged discovery cycle {cycle} rewrote preserved evidence or its mutation fence"
            );
            assert_eq!(
                staging_modified(&data),
                expected_idle_staging,
                "unchanged discovery cycle {cycle} created transient staging work"
            );
            cycle += 1;
        }

        let live = sessions.join("rollout-gh538-live.jsonl");
        write_codex_session(&live, "watchnewgh538", "gh538-live");
        wait_for_hit(&mut child, home.path(), &data, &log_path, "watchnewgh538");
        for needle in ["watchappendonegh538", "watchappendtwogh538"] {
            append_user(&live, needle);
            wait_for_hit(&mut child, home.path(), &data, &log_path, needle);
        }
        assert_ne!(
            fs::read(data.join("raw-mirror/v1/.usage-generation")).unwrap(),
            expected_idle_mirror
                .iter()
                .find(|(path, _, _)| path.ends_with(".usage-generation"))
                .unwrap()
                .1,
            "actual source changes must advance the mutation fence"
        );
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "baselinewatch"),
                "baselinewatch"
            ),
            1,
            "replayed discovery must preserve the baseline without duplication"
        );
        // An interrupted resident process must release its leases, and a
        // successor must discover an append made while no watcher was alive.
        child.0.kill().expect("interrupt resident watcher");
        child.0.wait().expect("reap interrupted resident watcher");
        append_user(&live, "watchrestartgh538");
        let (mut restarted, restart_log) =
            start_watch_with_env(home.path(), &data, true, &environment);
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "watchrestartgh538",
        );
        append_user(&live, "watchafterrestartgh538");
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "watchafterrestartgh538",
        );
        for needle in [
            "watchnewgh538",
            "watchappendonegh538",
            "watchappendtwogh538",
        ] {
            assert_eq!(
                content_hit_count(&search(home.path(), &data, needle), needle),
                1,
                "restart lost or duplicated an earlier watch update"
            );
        }
        let logs = fs::read_to_string(&restart_log).expect("read recovered watcher log");
        assert!(
            !logs.contains("index-stalled"),
            "recovered watcher stalled: {logs}"
        );
        assert!(restarted.0.try_wait().unwrap().is_none());
        for (path, bytes, modified) in expected_idle_mirror {
            if path.ends_with(".usage-generation") {
                continue;
            }
            assert_eq!(
                fs::read(&path).expect("preserved mirror evidence after restart"),
                bytes,
                "watch updates or recovery modified archived evidence: {}",
                path.display()
            );
            assert_eq!(
                fs::metadata(&path).unwrap().modified().unwrap(),
                modified,
                "watch updates or recovery rewrote archived evidence: {}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    fn health(home: &Path, data: &Path) -> (Option<i32>, Value) {
        let output = assert_cmd::Command::from_std(cass(home, data))
            .args(["health", "--json"])
            .timeout(Duration::from_secs(10))
            .output()
            .expect("read health");
        let state = serde_json::from_slice(&output.stdout).expect("health JSON");
        (output.status.code(), state)
    }

    /// Agents ask `cass health` before they search. A watcher never audits the
    /// content, and some session is always being written: neither is a reason to
    /// exit 1, not even for a moment. An interrupted publication is, and so is a
    /// change by anyone else.
    #[cfg(unix)]
    #[test]
    fn health_stays_good_beside_a_watcher_and_an_active_session() {
        use coding_agent_search::franken_sync::compat::ConnectionExt;
        use coding_agent_search::storage::sqlite::FrankenStorage;

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let project = home.path().join(".claude/projects/active");
        fs::create_dir_all(&project).expect("Claude project");
        // The write window outlasts the test: the session never settles, and
        // the watcher reads it again and again.
        let environment = [("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "600")];
        let (mut child, log) = start_watch_with_env(home.path(), &data, true, &environment);
        let becomes_healthy = |child: &mut WatchChild, when: &str| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let (code, state) = health(home.path(), &data);
                if code == Some(0) {
                    assert_eq!(state["healthy"], true, "{when}: {state}");
                    return;
                }
                assert!(child.0.try_wait().expect("watch status").is_none());
                assert!(Instant::now() < deadline, "{when}: {state}");
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        becomes_healthy(&mut child, "before any event");

        let live = project.join("active.jsonl");
        write_claude_session_with_id(&live, "healthfirstneedle", "health-active");
        wait_for_hit(&mut child, home.path(), &data, &log, "healthfirstneedle");
        becomes_healthy(&mut child, "after a new session");
        for needle in ["healthsecondneedle", "healththirdneedle"] {
            append_claude_user(&live, needle, "health-active");
            wait_for_hit(&mut child, home.path(), &data, &log, needle);
        }
        becomes_healthy(&mut child, "after two more messages");
        for _ in 0..40 {
            let (code, state) = health(home.path(), &data);
            assert_eq!(code, Some(0), "{state}");
            std::thread::sleep(Duration::from_millis(100));
        }
        let (_, state) = health(home.path(), &data);
        assert_eq!(state["state"]["index"]["status"], "unverified", "{state}");
        assert_eq!(
            state["state"]["pending"]["lexical_replay"], false,
            "{state}"
        );

        // The watcher is gone. It was between two passes, or its next start
        // finds what it left; either way a later change is not covered.
        child.0.kill().expect("stop watcher");
        child.0.wait().expect("reap watcher");
        let storage = FrankenStorage::open(&data.join("agent_search.db")).expect("open archive");
        storage
            .raw()
            .execute_compat(
                "INSERT INTO meta(key, value) VALUES (?1, ?2)",
                coding_agent_search::franken_sync::params![
                    "watch_lexical_replay_v1:interrupted",
                    "{}"
                ],
            )
            .expect("leave an interrupted publication");
        storage.close().expect("close archive");
        let (code, state) = health(home.path(), &data);
        assert_eq!(code, Some(1), "{state}");
        assert_eq!(state["state"]["index"]["status"], "stale", "{state}");
        assert_eq!(state["state"]["pending"]["lexical_replay"], true, "{state}");
    }

    /// A full raw mirror must not block provider ingestion. Exercise startup,
    /// native notifications and restart
    /// with capture actually refused throughout, then inspect canonical rows
    /// as well as lexical hits so de-duplicated search results cannot hide
    /// duplicated conversations or messages in storage.
    #[cfg(unix)]
    #[test]
    fn gh538_live_watch_ingests_startup_append_and_restart_over_mirror_cap() {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let sessions = home.path().join(".codex/sessions");
        let baseline = sessions.join("rollout-baseline.jsonl");
        let preserved = snapshot_mirror(&data);
        assert!(
            preserved.len() >= 3,
            "the baseline must have a real manifest, blob and generation"
        );
        let environment = [
            ("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0"),
            ("CASS_RAW_MIRROR_MAX_BYTES", "1"),
            ("CASS_RAW_MIRROR_MIN_FREE_BYTES", "67108864"),
        ];

        // These changes predate native watcher registration. No standalone
        // index command is run after this point, including across restarts.
        append_user(&baseline, "capbaselineappendgh538");
        let startup = sessions.join("rollout-cap-startup.jsonl");
        write_codex_session(&startup, "capstartupgh538", "cap-startup-gh538");
        let projects = home.path().join(".claude/projects");
        let startup_project = projects.join("cap-startup");
        fs::create_dir_all(&startup_project).expect("Claude project present before startup");
        let claude_startup = startup_project.join("cap-startup.jsonl");
        write_claude_session_with_id(
            &claude_startup,
            "claudequotaopen538",
            "claude-cap-startup-gh538",
        );
        let (mut child, log_path) = start_watch_with_env(home.path(), &data, true, &environment);
        for needle in [
            "capbaselineappendgh538",
            "capstartupgh538",
            "claudequotaopen538",
        ] {
            wait_for_hit(&mut child, home.path(), &data, &log_path, needle);
        }

        // A directory created after native watcher installation and a sibling
        // subsequently created in that same directory exercise both event
        // shapes from the report. Payload times remain older than ingestion.
        let nested = sessions.join("2026/10/31");
        fs::create_dir_all(&nested).expect("create new watched source directory");
        let live = nested.join("rollout-cap-live.jsonl");
        write_codex_session(&live, "caplivegh538", "cap-live-gh538");
        wait_for_hit(&mut child, home.path(), &data, &log_path, "caplivegh538");
        let sibling = nested.join("rollout-cap-sibling.jsonl");
        write_codex_session(&sibling, "capsiblinggh538", "cap-sibling-gh538");
        wait_for_hit(&mut child, home.path(), &data, &log_path, "capsiblinggh538");
        for needle in ["capappendonegh538", "capappendtwogh538"] {
            append_user(&live, needle);
            wait_for_hit(&mut child, home.path(), &data, &log_path, needle);
        }
        let live_project = projects.join("cap-live");
        fs::create_dir(&live_project).expect("new Claude project while watcher is resident");
        let claude_live = live_project.join("cap-live.jsonl");
        write_claude_session_with_id(&claude_live, "claudequotalive538", "claude-cap-live-gh538");
        wait_for_hit(
            &mut child,
            home.path(),
            &data,
            &log_path,
            "claudequotalive538",
        );
        for needle in ["claudequotaone538", "claudequotatwo538"] {
            append_claude_user(&claude_live, needle, "claude-cap-live-gh538");
            wait_for_hit(&mut child, home.path(), &data, &log_path, needle);
        }
        let first_logs = fs::read_to_string(&log_path).expect("first watch evidence");
        assert!(
            first_logs.contains("raw_mirror_capture_paused"),
            "the fixture must reach a real cap refusal: {first_logs}"
        );
        child.0.kill().expect("interrupt watcher between updates");
        child.0.wait().expect("reap interrupted watcher");

        append_user(&live, "caprestartgh538");
        append_claude_user(
            &claude_live,
            "claudequotarestart538",
            "claude-cap-live-gh538",
        );
        let offline_dir = sessions.join("2026/11/01");
        fs::create_dir_all(&offline_dir).expect("new source directory while watcher is stopped");
        let offline = offline_dir.join("rollout-cap-offline.jsonl");
        write_codex_session(&offline, "capofflinegh538", "cap-offline-gh538");
        let (mut restarted, restart_log) =
            start_watch_with_env(home.path(), &data, true, &environment);
        for needle in [
            "caprestartgh538",
            "capofflinegh538",
            "claudequotarestart538",
        ] {
            wait_for_hit(&mut restarted, home.path(), &data, &restart_log, needle);
        }
        append_user(&live, "capafterrestartgh538");
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "capafterrestartgh538",
        );
        append_claude_user(&claude_live, "claudequotaafter538", "claude-cap-live-gh538");
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "claudequotaafter538",
        );
        for needle in [
            "baselinewatch",
            "capbaselineappendgh538",
            "capstartupgh538",
            "caplivegh538",
            "capsiblinggh538",
            "capappendonegh538",
            "capappendtwogh538",
            "caprestartgh538",
            "capofflinegh538",
            "capafterrestartgh538",
            "claudequotaopen538",
            "claudequotalive538",
            "claudequotaone538",
            "claudequotatwo538",
            "claudequotarestart538",
            "claudequotaafter538",
        ] {
            assert_eq!(
                content_hit_count(&search(home.path(), &data, needle), needle),
                1,
                "old and new content must remain searchable exactly once: {needle}"
            );
        }
        let status = assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["status", "--json"])
            .timeout(Duration::from_secs(10))
            .output()
            .expect("status after searchable publication");
        assert!(
            status.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let status: Value = serde_json::from_slice(&status.stdout).expect("status JSON");
        assert_eq!(status["pending"]["watch_active"], true, "{status}");
        assert_eq!(status["pending"]["sessions"], 0, "{status}");
        // A resident watcher publishes without the content audit that ends an
        // ordinary run: its index is complete, but not verified.
        assert_eq!(status["index"]["status"], "unverified", "{status}");
        assert_eq!(status["index"]["content_audit_deferred"], true, "{status}");
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["index"]["stale"], false, "{status}");
        assert_eq!(status["index"]["partial"], false, "{status}");
        // The five Codex fixture conversations each contain one
        // "acknowledged" assistant message. They remain canonical evidence
        // but are intentionally excluded from lexical search as hard noise.
        assert_eq!(status["database"]["messages"], 23, "{status}");
        assert_eq!(status["index"]["documents"], 18, "{status}");
        assert_eq!(status["index"]["live_documents"], 18, "{status}");
        assert_eq!(
            content_hit_count(&search(home.path(), &data, "ready"), "ready"),
            2,
            "both Claude assistant bodies must remain searchable"
        );
        assert_eq!(
            content_hit_count(&search(home.path(), &data, "acknowledged"), "acknowledged"),
            0,
            "canonical acknowledgements must stay out of the lexical sink"
        );

        let restarted_logs = fs::read_to_string(&restart_log).expect("restart watch evidence");
        assert!(
            restarted_logs.contains("raw_mirror_capture_paused"),
            "capture must remain refused after restart: {restarted_logs}"
        );
        assert!(
            !restarted_logs.contains("index-stalled"),
            "{restarted_logs}"
        );
        restarted
            .0
            .kill()
            .expect("stop watcher before canonical inspection");
        restarted
            .0
            .wait()
            .expect("reap watcher before canonical inspection");

        let storage = SqliteStorage::open_readonly(&data.join("agent_search.db"))
            .expect("inspect canonical archive after watcher exit");
        let source_paths: Vec<String> = storage
            .raw()
            .query_map_collect("SELECT source_path FROM conversations", &[], |row| {
                row.get_typed(0)
            })
            .expect("read canonical conversation identities");
        assert_eq!(
            source_paths.len(),
            7,
            "no duplicate canonical conversations"
        );
        let rows: Vec<(String, String)> = storage
            .raw()
            .query_map_collect(
                "SELECT c.source_path, m.content FROM conversations c \
                 JOIN messages m ON m.conversation_id = c.id ORDER BY c.id, m.idx",
                &[],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .expect("read every canonical message, including repeated assistant text");
        let expected: [(&Path, &[&str]); 7] = [
            (
                &baseline,
                &["baselinewatch", "acknowledged", "capbaselineappendgh538"],
            ),
            (&startup, &["capstartupgh538", "acknowledged"]),
            (
                &live,
                &[
                    "caplivegh538",
                    "acknowledged",
                    "capappendonegh538",
                    "capappendtwogh538",
                    "caprestartgh538",
                    "capafterrestartgh538",
                ],
            ),
            (&sibling, &["capsiblinggh538", "acknowledged"]),
            (&offline, &["capofflinegh538", "acknowledged"]),
            (&claude_startup, &["claudequotaopen538", "ready"]),
            (
                &claude_live,
                &[
                    "claudequotalive538",
                    "ready",
                    "claudequotaone538",
                    "claudequotatwo538",
                    "claudequotarestart538",
                    "claudequotaafter538",
                ],
            ),
        ];
        assert_eq!(rows.len(), 23, "no hidden or duplicate canonical messages");
        assert_eq!(
            rows.iter()
                .filter(|(_, content)| content == "acknowledged")
                .count(),
            5,
            "all five excluded lexical acknowledgements remain canonical"
        );
        for (path, messages) in expected {
            let canonical = fs::canonicalize(path).expect("canonical fixture path");
            let actual: Vec<&str> = rows
                .iter()
                .filter(|(source, _)| fs::canonicalize(source).unwrap() == canonical)
                .map(|(_, content)| content.as_str())
                .collect();
            assert_eq!(
                actual,
                messages,
                "canonical contents for {}",
                path.display()
            );
        }
        assert_eq!(
            snapshot_mirror(&data),
            preserved,
            "cap pressure must retain existing evidence without publishing new raw captures"
        );
    }

    /// Native directory watches follow filesystem objects. Replacing an agent
    /// root must restore delivery for its new inode while retaining the old
    /// canonical history, including across a later process restart.
    #[cfg(unix)]
    #[test]
    fn gh538_live_watch_recovers_replaced_root_and_retains_history() {
        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let agent_root = home.path().join(".codex");
        let preserved_root = home.path().join("preserved-codex");
        let baseline_relative = Path::new("sessions/rollout-baseline.jsonl");
        let baseline_bytes = fs::read(agent_root.join(baseline_relative)).expect("baseline source");
        let preserved_mirror = snapshot_mirror(&data);
        let environment = [
            ("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0"),
            ("CASS_RAW_MIRROR_MAX_BYTES", "1"),
            ("CASS_RAW_MIRROR_MIN_FREE_BYTES", "67108864"),
        ];
        let (mut child, log) = start_watch_with_env(home.path(), &data, true, &environment);
        wait_for_hit(&mut child, home.path(), &data, &log, "baselinewatch");

        // Preserve, rather than delete, every original source. No watched
        // ancestor of the replacement remains at its original filesystem
        // identity; subsequent writes need a newly established registration.
        fs::rename(&agent_root, &preserved_root).expect("park original agent root");
        let sessions = agent_root.join("sessions");
        fs::create_dir_all(&sessions).expect("replace agent source root");
        let source = sessions.join("rollout-replacement.jsonl");
        write_codex_session(&source, "rootreplacementgh538", "root-replacement-gh538");
        wait_for_hit(&mut child, home.path(), &data, &log, "rootreplacementgh538");
        for needle in ["rootappendonegh538", "rootappendtwogh538"] {
            append_user(&source, needle);
            wait_for_hit(&mut child, home.path(), &data, &log, needle);
        }
        child
            .0
            .kill()
            .expect("interrupt watcher after root recovery");
        child.0.wait().expect("reap interrupted watcher");

        append_user(&source, "rootdowntimegh538");
        let (mut restarted, restart_log) =
            start_watch_with_env(home.path(), &data, true, &environment);
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "rootdowntimegh538",
        );
        append_user(&source, "rootafterrestartgh538");
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "rootafterrestartgh538",
        );
        for needle in [
            "baselinewatch",
            "rootreplacementgh538",
            "rootappendonegh538",
            "rootappendtwogh538",
            "rootdowntimegh538",
            "rootafterrestartgh538",
        ] {
            assert_eq!(
                content_hit_count(&search(home.path(), &data, needle), needle),
                1,
                "historical and replacement content must remain searchable once: {needle}"
            );
        }
        restarted.0.kill().expect("stop recovered watcher");
        restarted.0.wait().expect("reap recovered watcher");

        let storage = SqliteStorage::open_readonly(&data.join("agent_search.db"))
            .expect("inspect recovered canonical archive");
        let conversations: i64 = storage
            .raw()
            .query_row_map("SELECT COUNT(*) FROM conversations", &[], |row| {
                row.get_typed(0)
            })
            .expect("count historical and replacement conversations");
        assert_eq!(
            conversations, 2,
            "root recovery must not duplicate a conversation"
        );
        let rows: Vec<(i64, String)> = storage
            .raw()
            .query_map_collect(
                "SELECT idx, content FROM messages ORDER BY conversation_id, idx",
                &[],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .expect("inspect every canonical message");
        assert_eq!(
            rows,
            [
                (0, "baselinewatch"),
                (1, "acknowledged"),
                (0, "rootreplacementgh538"),
                (1, "acknowledged"),
                (2, "rootappendonegh538"),
                (3, "rootappendtwogh538"),
                (4, "rootdowntimegh538"),
                (5, "rootafterrestartgh538"),
            ]
            .map(|(idx, content)| (idx, content.to_string())),
            "recovery must preserve message order, repeated text and exactly one canonical row"
        );
        assert_eq!(
            fs::read(preserved_root.join(baseline_relative)).expect("preserved original source"),
            baseline_bytes
        );
        assert_eq!(snapshot_mirror(&data), preserved_mirror);
    }

    /// A writer killed between writing its manifest proposal and claiming the
    /// generation leaves the proposal behind. With no message waiting, nothing
    /// rebuilds the index, so the next writer has to commit past the leftover.
    #[test]
    fn an_interrupted_index_commit_does_not_block_the_next_writers() {
        fn leave_interrupted_proposal(data: &Path) -> std::path::PathBuf {
            let index = coding_agent_search::search::tantivy::expected_index_dir(data);
            let mut proposed = frankensearch::quill::load_manifest_pair(&index)
                .expect("published manifest")
                .manifest;
            proposed.generation += 1;
            let leftover = index.join(format!(".tmp-manifest-{}", proposed.generation));
            fs::write(&leftover, proposed.to_bytes().expect("encode proposal"))
                .expect("leave an interrupted proposal");
            leftover
        }

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let source = home.path().join(".codex/sessions/rollout-baseline.jsonl");
        let environment = [("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")];

        let leftover = leave_interrupted_proposal(&data);
        append_user(&source, "oncepastleftover");
        assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["index", "--json", "--watch-once"])
            .arg(&source)
            .env("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0")
            .timeout(Duration::from_secs(120))
            .assert()
            .success();
        assert!(!leftover.exists(), "the leftover still holds its name");
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "oncepastleftover"),
                "oncepastleftover"
            ),
            1
        );

        leave_interrupted_proposal(&data);
        let (mut child, log) = start_watch_with_env(home.path(), &data, true, &environment);
        append_user(&source, "watchpastleftover");
        wait_for_hit(&mut child, home.path(), &data, &log, "watchpastleftover");
        for needle in ["baselinewatch", "oncepastleftover"] {
            assert_eq!(
                content_hit_count(&search(home.path(), &data, needle), needle),
                1,
                "earlier content must stay searchable once: {needle}"
            );
        }
    }

    /// A real contended filesystem lease must remain diagnosable and abortable,
    /// then leave the next watcher able to recover the unfinished source. This
    /// exercises the production watcher/watchdog/lock path, not a timer that
    /// impersonates a blocked syscall. It does not reproduce macOS's lstat wait.
    #[cfg(unix)]
    #[test]
    fn gh538_live_watch_diagnoses_blocked_mirror_and_recovers_after_watchdog_abort() {
        use std::os::unix::fs::FileTypeExt;

        const ABORT_SECS: u64 = 20;

        fn watch_state(data: &Path) -> Option<Vec<u8>> {
            match fs::read(data.join("watch_state.json")) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("read watch watermark: {error}"),
            }
        }

        fn stall_event(logs: &str, event: &str) -> Option<Value> {
            logs.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|value| value["event"] == event)
        }

        fn blocked_lock_elapsed(payload: &Value, lock_path: &Path) -> Option<u64> {
            let expected = lock_path.to_str().expect("UTF-8 fixture lock path");
            payload
                .pointer("/diagnostics/raw_mirror_io")?
                .as_array()?
                .iter()
                .find(|operation| {
                    operation["operation"] == "acquire_mutation_lock"
                        && operation["path"] == expected
                })?
                .get("elapsed_ms")?
                .as_u64()
        }

        let home = indexed_watch_home();
        let data = home.path().join("cass-data");
        let environment = [
            ("CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS", "0"),
            ("CASS_INDEX_STALL_DETECT_SECS", "4"),
            ("CASS_INDEX_STALL_ABORT_SECS", "20"),
            ("CASS_INDEX_FINALIZE_ABORT_SECS", "20"),
        ];
        let (mut child, log_path) = start_watch_with_env(home.path(), &data, true, &environment);
        // Readiness is emitted only after startup indexing and native watcher
        // registration. Contend with an actual watch event, not startup work.
        // The legacy diagnostic candidate is not the live engine checkpoint.
        // A FIFO there makes an unguarded diagnostic read block indefinitely:
        // reporting the underlying stall must never stall the watchdog itself.
        let diagnostic_root = data.join("index");
        fs::create_dir_all(&diagnostic_root).expect("legacy diagnostic directory");
        let diagnostic_fifo = diagnostic_root.join("lexical_rebuild_state.json");
        assert!(
            !diagnostic_fifo.exists(),
            "the test must not overwrite an existing checkpoint"
        );
        assert_cmd::Command::new("mkfifo")
            .arg(&diagnostic_fifo)
            .timeout(Duration::from_secs(5))
            .assert()
            .success();
        assert!(
            fs::symlink_metadata(&diagnostic_fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        // Keep the same spelling passed to --data-dir. macOS may expose the
        // temp directory through /var while canonicalize returns /private/var.
        let lock_path = data.join("raw-mirror/v1/.mutation.lock");
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open existing mirror lease");
        lease.try_lock().expect("hold real mirror mutation lease");
        let watermark_before = watch_state(&data);
        let generation_before = fs::read(data.join("raw-mirror/v1/.usage-generation"))
            .expect("mirror generation before blocked update");
        let blocked = home.path().join(".codex/sessions/rollout-blocked.jsonl");
        write_codex_session(&blocked, "blockedwatchgh538", "blocked-watch-gh538");

        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let logs = fs::read_to_string(&log_path).expect("read blocked watcher log");
            if let Some(event) = stall_event(&logs, "stall_detected") {
                assert!(
                    blocked_lock_elapsed(&event, &lock_path).is_some_and(|ms| ms >= 4_000),
                    "stall diagnostics must name the still-blocked operation and exact path: {event}"
                );
                break;
            }
            assert!(
                child.0.try_wait().expect("blocked watch status").is_none(),
                "watcher exited without diagnosing the held lease: {logs}"
            );
            assert!(
                Instant::now() < deadline,
                "no blocked-I/O diagnosis: {logs}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "blockedwatchgh538"),
                "blockedwatchgh538"
            ),
            0,
            "the waiting capture must not be presented as completed indexing"
        );
        assert_eq!(
            content_hit_count(
                &search(home.path(), &data, "baselinewatch"),
                "baselinewatch"
            ),
            1,
            "a blocked capture must leave the published generation searchable"
        );
        assert_eq!(watch_state(&data), watermark_before);
        let competing = assert_cmd::Command::from_std(cass(home.path(), &data))
            .args(["index", "--json"])
            .timeout(Duration::from_secs(10))
            .output()
            .expect("competing index command");
        assert_eq!(
            competing.status.code(),
            Some(7),
            "the blocked watcher must retain index ownership: {}",
            String::from_utf8_lossy(&competing.stderr)
        );

        let status = loop {
            if let Some(status) = child.0.try_wait().expect("watchdog exit status") {
                break status;
            }
            let logs = fs::read_to_string(&log_path).expect("read watchdog evidence");
            assert!(
                Instant::now() < deadline,
                "lock polling must not manufacture progress or defeat the watchdog: {logs}"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let logs = fs::read_to_string(&log_path).expect("watchdog stderr");
        let stdout = fs::read_to_string(log_path.with_extension("stdout.jsonl"))
            .expect("watchdog JSON stdout");
        assert_eq!(status.code(), Some(70), "stdout={stdout}\nstderr={logs}");
        for evidence in [&logs, &stdout] {
            let abort = stall_event(evidence, "stall_aborting")
                .unwrap_or_else(|| panic!("missing structured abort event: {evidence}"));
            assert_eq!(abort["exit_code"], 70);
            assert_eq!(abort["abort_threshold_secs"], ABORT_SECS);
            assert_eq!(
                abort.pointer("/diagnostics/filesystem_probe/status"),
                Some(&serde_json::json!("pending")),
                "blocked diagnostic I/O must be reported without delaying the watchdog: {abort}"
            );
            assert!(
                blocked_lock_elapsed(&abort, &lock_path).is_some_and(|ms| ms >= ABORT_SECS * 1000),
                "abort must retain the same in-flight operation: {abort}"
            );
        }
        let envelope = logs
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|value| value["kind"] == "index-stalled")
            .expect("exit-70 machine-readable envelope");
        assert_eq!(envelope["code"], 70);
        assert_eq!(envelope["retryable"], true);
        assert_eq!(watch_state(&data), watermark_before);
        assert_eq!(
            fs::read(data.join("raw-mirror/v1/.usage-generation")).unwrap(),
            generation_before,
            "waiting must not publish a mutation generation"
        );
        lease.unlock().expect("release contended mirror lease");
        drop(lease);

        // No second write/event for the blocked source: restart itself must
        // recover it, with the OS lease released by the watchdog's exit.
        let (mut restarted, restart_log) =
            start_watch_with_env(home.path(), &data, true, &environment);
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "blockedwatchgh538",
        );
        append_user(&blocked, "afterblockedrestartgh538");
        wait_for_hit(
            &mut restarted,
            home.path(),
            &data,
            &restart_log,
            "afterblockedrestartgh538",
        );
        for needle in ["baselinewatch", "blockedwatchgh538"] {
            assert_eq!(
                content_hit_count(&search(home.path(), &data, needle), needle),
                1,
                "abort/restart lost or duplicated a committed result"
            );
        }
        assert_eq!(fs::read_to_string(&log_path).unwrap(), logs);
    }
}

fn run_index_full(
    data_dir: &Path,
    home_dir: &Path,
    xdg_data: &Path,
    xdg_config: &Path,
) -> (std::process::Output, String, String) {
    let mut cmd = std::process::Command::new(cass_bin());
    cmd.arg("index")
        .arg("--full")
        .arg("--data-dir")
        .arg(data_dir)
        .current_dir(home_dir)
        .env("HOME", home_dir)
        .env("XDG_DATA_HOME", xdg_data)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env("CODEX_HOME", data_dir.join(".codex"));
    let output = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("run full index");
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    (output, stdout, stderr)
}

fn run_watch_once(
    paths: &[&Path],
    data_dir: &Path,
    home_dir: &Path,
    xdg_data: &Path,
    xdg_config: &Path,
) -> (std::process::Output, String, String) {
    run_watch_once_with_env(paths, data_dir, home_dir, xdg_data, xdg_config, &[])
}

fn run_watch_once_with_env(
    paths: &[&Path],
    data_dir: &Path,
    home_dir: &Path,
    xdg_data: &Path,
    xdg_config: &Path,
    extra_env: &[(&str, &str)],
) -> (std::process::Output, String, String) {
    let mut cmd = std::process::Command::new(cass_bin());
    cmd.arg("index")
        .arg("--watch")
        .arg("--watch-once")
        .arg(
            paths
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(","),
        )
        .arg("--data-dir")
        .arg(data_dir)
        .env("HOME", home_dir)
        .env("XDG_DATA_HOME", xdg_data)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env("CODEX_HOME", data_dir.join(".codex"));
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let output = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("run watch");
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    (output, stdout, stderr)
}

fn run_robot_search(
    query: &str,
    data_dir: &Path,
    home_dir: &Path,
    xdg_data: &Path,
    xdg_config: &Path,
) -> Value {
    let mut cmd = std::process::Command::new(cass_bin());
    cmd.arg("search")
        .arg(query)
        .arg("--json")
        .arg("--data-dir")
        .arg(data_dir)
        .env("HOME", home_dir)
        .env("XDG_DATA_HOME", xdg_data)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env("CODEX_HOME", data_dir.join(".codex"));
    let output = cmd.output().expect("run search");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "search failed for query {query:?}\nstderr:\n{stderr}"
    );
    serde_json::from_slice(&output.stdout).expect("parse search json")
}

fn content_hit_count(search_json: &Value, needle: &str) -> usize {
    search_json["hits"].as_array().map_or(0, |hits| {
        hits.iter()
            .filter(|hit| {
                hit.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains(needle))
            })
            .count()
    })
}

/// Gives a finished fixture rollout the mtime of a closed one.
///
/// Since stable-prefix admission (f9d7a0a80), a Codex rollout written within
/// the active-session recent-write window (120 s by default) is treated as
/// still being written: its trailing record awaits a neighbor and the scan
/// reports the source as incomplete (exit 9). Watch tests about deferred
/// sources set that window explicitly; these fixtures model finished rollouts.
fn age_closed_session(path: &Path) {
    std::fs::File::open(path)
        .and_then(|file| {
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
        })
        .unwrap();
}

fn write_codex_session(path: &Path, user_text: &str, session_id: &str) {
    let sample = format!(
        concat!(
            "{{\"timestamp\":\"2025-09-30T15:42:34.559Z\",\"type\":\"session_meta\",",
            "\"payload\":{{\"id\":\"{session_id}\",\"cwd\":\"/test/workspace\",\"cli_version\":\"0.42.0\"}}}}\n",
            "{{\"timestamp\":\"2025-09-30T15:42:36.190Z\",\"type\":\"response_item\",",
            "\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",",
            "\"text\":\"{user_text}\"}}]}}}}\n",
            "{{\"timestamp\":\"2025-09-30T15:42:43.000Z\",\"type\":\"response_item\",",
            "\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",",
            "\"text\":\"acknowledged\"}}]}}}}\n"
        ),
        session_id = session_id,
        user_text = user_text
    );
    std::fs::write(path, sample).expect("write codex session");
}

fn write_claude_session(path: &Path, user_text: &str) {
    write_claude_session_with_id(path, user_text, "sess-1");
}

fn write_claude_session_with_id(path: &Path, user_text: &str, session_id: &str) {
    let sample = format!(
        concat!(
            "{{\"type\":\"user\",\"cwd\":\"/workspace\",\"sessionId\":\"{session_id}\",\"gitBranch\":\"main\",",
            "\"message\":{{\"role\":\"user\",\"content\":\"{user_text}\"}},",
            "\"timestamp\":\"2025-11-12T18:31:18.000Z\"}}\n",
            "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"model\":\"claude-opus-4\",",
            "\"content\":[{{\"type\":\"text\",\"text\":\"ready\"}}]}},",
            "\"timestamp\":\"2025-11-12T18:31:20.000Z\"}}\n"
        ),
        user_text = user_text,
        session_id = session_id,
    );
    std::fs::write(path, sample).expect("write claude session");
}

fn write_factory_session(path: &Path, user_text: &str, session_id: &str) {
    let mut lines = vec![serde_json::json!({
        "type": "session_start", "id": session_id, "title": session_id, "cwd": "/workspace"
    })];
    for (second, role, text) in [(18, "user", user_text), (20, "assistant", "ready")] {
        lines.push(serde_json::json!({
            "type": "message", "timestamp": format!("2025-11-12T18:31:{second}.000Z"),
            "message": {"role": role, "content": text}
        }));
    }
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(path, lines).expect("write factory session");
}

/// E2E: targeted watch-once reindex should index the changed file without persisting daemon watermarks.
#[test]
fn watch_once_reindexes_targeted_file_without_persisting_watch_state() {
    // Temp sandbox to isolate all filesystem access
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    std::fs::create_dir_all(&home_dir).expect("home dir");
    std::fs::create_dir_all(&xdg_data).expect("xdg data");
    std::fs::create_dir_all(&xdg_config).expect("xdg config");

    // Seed a tiny connector fixture under Codex path so watch can detect
    let codex_root = data_dir.join(".codex/sessions");
    std::fs::create_dir_all(&codex_root).expect("codex root");
    let rollout = codex_root.join("rollout-1.jsonl");
    write_codex_session(&rollout, "watchhello", "watch-hello");

    let (output, stdout, stderr) = run_watch_once(
        &[rollout.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        output.status.success(),
        "watch run failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let watch_state_path = data_dir.join("watch_state.json");
    assert!(
        !watch_state_path.exists(),
        "explicit watch-once indexing should not persist watch_state: {}",
        watch_state_path.display()
    );

    let search_json = run_robot_search("watchhello", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert!(
        content_hit_count(&search_json, "watchhello") >= 1,
        "expected indexed hit for targeted watch-once import: {search_json}"
    );
}

/// Ensure multiple targeted paths across connectors index successfully without mutating daemon watch state.
#[test]
fn watch_once_indexes_multiple_connectors_without_persisting_watch_state() {
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&xdg_data).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();

    // Codex fixture
    let codex_root = data_dir.join(".codex/sessions/2025/12/02");
    std::fs::create_dir_all(&codex_root).unwrap();
    let codex_file = codex_root.join("rollout-2.jsonl");
    write_codex_session(&codex_file, "codexunique", "watch-multi-codex");

    // Claude fixture lives under HOME/.claude/projects for detection
    let claude_root = home_dir.join(".claude/projects/demo");
    std::fs::create_dir_all(&claude_root).unwrap();
    let claude_file = claude_root.join("session.jsonl");
    write_claude_session(&claude_file, "claudeunique");

    let (output, stdout, stderr) = run_watch_once(
        &[codex_file.as_path(), claude_file.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        output.status.success(),
        "watch run failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    assert!(
        !data_dir.join("watch_state.json").exists(),
        "explicit watch-once indexing should not persist watch_state"
    );

    let codex_hits = run_robot_search("codexunique", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert!(
        content_hit_count(&codex_hits, "codexunique") >= 1,
        "expected codex hit after watch-once import: {codex_hits}"
    );

    let claude_hits =
        run_robot_search("claudeunique", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert!(
        content_hit_count(&claude_hits, "claudeunique") >= 1,
        "expected claude hit after watch-once import: {claude_hits}"
    );
}

/// If files change quickly in succession, targeted watch-once imports should refresh indexed content.
#[test]
fn watch_once_reindexes_updated_content_without_persisting_watch_state() {
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&xdg_data).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();

    let codex_root = data_dir.join(".codex/sessions");
    std::fs::create_dir_all(&codex_root).unwrap();
    let rollout = codex_root.join("rollout-rapid.jsonl");
    write_codex_session(&rollout, "firstunique", "watch-rapid");

    let (first, stdout1, stderr1) = run_watch_once(
        &[rollout.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        first.status.success(),
        "first watch failed\nstdout:\n{stdout1}\nstderr:\n{stderr1}"
    );

    let first_hits = run_robot_search("firstunique", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert_eq!(
        content_hit_count(&first_hits, "firstunique"),
        1,
        "expected a single indexed hit for initial content: {first_hits}"
    );

    // Rewrite the same file with different content for an indexed message. The
    // archive keeps the first version, and the run says so with exit code 9
    // instead of ignoring the new text; --reconcile-sources accepts it.
    write_codex_session(&rollout, "secondunique", "watch-rapid");
    std::thread::sleep(Duration::from_millis(20));
    let (second, stdout2, stderr2) = run_watch_once(
        &[rollout.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert_eq!(
        second.status.code(),
        Some(9),
        "a changed message must be reported\nstdout:\n{stdout2}\nstderr:\n{stderr2}"
    );

    assert!(
        !data_dir.join("watch_state.json").exists(),
        "explicit watch-once indexing should not persist watch_state"
    );

    let canonical_hits =
        run_robot_search("firstunique", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert_eq!(
        content_hit_count(&canonical_hits, "firstunique"),
        1,
        "expected canonical first-pass content to remain stable after reimport: {canonical_hits}"
    );

    let duplicate_variant_hits =
        run_robot_search("secondunique", &data_dir, &home_dir, &xdg_data, &xdg_config);
    assert_eq!(
        content_hit_count(&duplicate_variant_hits, "secondunique"),
        0,
        "expected conflicting duplicate-idx replay content to be ignored: {duplicate_variant_hits}"
    );
}

/// Corrupt inputs should not crash targeted watch-once imports or create daemon watch state.
#[test]
fn watch_once_survives_corrupt_file_without_persisting_watch_state() {
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&xdg_data).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();

    let codex_root = data_dir.join(".codex/sessions");
    std::fs::create_dir_all(&codex_root).unwrap();
    let rollout = codex_root.join("rollout-corrupt.jsonl");
    std::fs::write(&rollout, r#"{"role": "user", "content": bad json"#).unwrap();
    age_closed_session(&rollout);

    let (output, stdout, stderr) = run_watch_once(
        &[rollout.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        output.status.success(),
        "watch with corrupt file should not crash\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !data_dir.join("watch_state.json").exists(),
        "explicit watch-once indexing should not persist watch_state"
    );
}

/// Repeated idle incremental watch passes should stay healthy and still ingest later updates.
#[test]
fn watch_once_repeated_idle_cycles_stay_healthy_and_accept_new_content() {
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&xdg_data).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();

    let codex_root = data_dir.join(".codex/sessions/2025/12/03");
    std::fs::create_dir_all(&codex_root).unwrap();
    let rollout = codex_root.join("rollout-idle.jsonl");
    write_codex_session(&rollout, "watch_idle_baseline", "watch-idle-baseline");

    let (full_output, full_stdout, full_stderr) =
        run_index_full(&data_dir, &home_dir, &xdg_data, &xdg_config);
    assert!(
        full_output.status.success(),
        "full index should succeed before repeated incremental watch passes\nstdout:\n{full_stdout}\nstderr:\n{full_stderr}"
    );

    let db_path = data_dir.join("agent_search.db");
    let storage = SqliteStorage::open(&db_path).expect("open indexed db");
    let namespaced: i64 = storage
        .raw()
        .query_row_map("PRAGMA fsqlite.autocommit_retain;", &[], |row| {
            row.get_typed(0)
        })
        .expect("query fsqlite autocommit_retain");
    let alias: i64 = storage
        .raw()
        .query_row_map("PRAGMA autocommit_retain;", &[], |row| row.get_typed(0))
        .expect("query autocommit_retain alias");
    assert_eq!(
        namespaced, 0,
        "writer connections should disable retained autocommit"
    );
    assert_eq!(alias, 0, "autocommit_retain alias should also be disabled");

    for cycle in 1..=8 {
        let (output, stdout, stderr) = run_watch_once_with_env(
            &[rollout.as_path()],
            &data_dir,
            &home_dir,
            &xdg_data,
            &xdg_config,
            &[("CASS_WATCH_RECYCLE_INTERVAL", "1")],
        );
        assert!(
            output.status.success(),
            "idle watch cycle {cycle} should not fail or crash-loop\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    assert!(
        !data_dir.join("watch_state.json").exists(),
        "explicit watch-once indexing should not persist watch_state during repeated idle passes"
    );

    let baseline_hits = run_robot_search(
        "watch_idle_baseline",
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        content_hit_count(&baseline_hits, "watch_idle_baseline") >= 1,
        "baseline content should remain searchable after repeated idle watch passes: {baseline_hits}"
    );

    let followup = codex_root.join("rollout-idle-followup.jsonl");
    write_codex_session(&followup, "watch_idle_followup", "watch-idle-followup");
    std::thread::sleep(Duration::from_millis(20));

    let (output, stdout, stderr) = run_watch_once_with_env(
        &[followup.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
        &[("CASS_WATCH_RECYCLE_INTERVAL", "1")],
    );
    assert!(
        output.status.success(),
        "watch should still ingest a new session after repeated idle passes\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let followup_hits = run_robot_search(
        "watch_idle_followup",
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        content_hit_count(&followup_hits, "watch_idle_followup") >= 1,
        "new content should still be indexed after repeated idle watch cycles: {followup_hits}"
    );
}

// ========================================================================
// Bead coding_agent_session_search-ev4f7 (child of ibuuh.10, scenario
// "watch-mode refresh after canonical edit").
//
// The existing watch_once_* tests cover single-file watch, multi-
// connector watch, idempotent replay, corrupt-file resilience, and
// idle cycles. None pin what the readiness surface reports AFTER a
// successful watch-once on a fresh corpus: if watch-once left the
// system in a partial/not_initialized state, agents polling
// `cass health --json` after every routine refresh would see confusing
// or wrong readiness, which is the exact kind of silent-misleading
// surface ibuuh.10's "truthful readiness" AC is meant to catch.
//
// Test shape:
//   1. Seed a Codex session and run `cass index --watch --watch-once
//      <path>` against a fresh data-dir. Bootstrap succeeds.
//   2. Seeded content is searchable via `cass search --json`.
//   3. `cass health --json` reports status="healthy",
//      state.database.exists=true, state.index.exists=true. No
//      regression to "not_initialized", no partial state.
//   4. watch_state.json is NOT persisted — watch-once must never
//      leave daemon state behind.
//
// Note on bootstrap path: `cass index --full` currently trips a
// shard-plan-vs-doc-count invariant check on single-conversation
// seeds (bug coding_agent_session_search-rx1ex), so this test uses
// watch-once to get a known-good bootstrap. That's also more faithful
// to the real production flow this AC targets (watch-mode refresh).
// ========================================================================

#[test]
fn watch_once_bootstraps_corpus_and_health_reports_truthful_ready_state() {
    let sandbox = TempDir::new().expect("temp dir");
    let data_dir = sandbox.path().join("data");
    let home_dir = sandbox.path().join("home");
    let xdg_data = sandbox.path().join("xdg-data");
    let xdg_config = sandbox.path().join("xdg-config");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    std::fs::create_dir_all(&home_dir).expect("home dir");
    std::fs::create_dir_all(&xdg_data).expect("xdg data");
    std::fs::create_dir_all(&xdg_config).expect("xdg config");

    // Phase 1 — seed a single Codex session and bootstrap the
    // corpus via watch-once. This mirrors how an operator onboards
    // cass to a live connector path for the first time.
    let codex_root = data_dir.join(".codex/sessions");
    std::fs::create_dir_all(&codex_root).expect("codex root");
    let rollout = codex_root.join("rollout-watch-bootstrap.jsonl");
    write_codex_session(&rollout, "watchbootstrapcontent", "watch-bootstrap-sess");
    age_closed_session(&rollout);

    let (out, stdout, stderr) = run_watch_once(
        &[rollout.as_path()],
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        out.status.success(),
        "bootstrap watch-once must succeed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // Phase 2 — seeded content is searchable.
    let hits = run_robot_search(
        "watchbootstrapcontent",
        &data_dir,
        &home_dir,
        &xdg_data,
        &xdg_config,
    );
    assert!(
        content_hit_count(&hits, "watchbootstrapcontent") >= 1,
        "seeded session must be searchable after watch-once: {hits}"
    );

    // Phase 3 — readiness surface is truthful. This is the ibuuh.10
    // slice: after a normal watch-once refresh, `cass health --json`
    // must not lie about the state. status="healthy" AND both DB and
    // lexical index exist — not "not_initialized", not a partial
    // state, not a rebuild-in-progress phantom.
    let health_out = std::process::Command::new(cass_bin())
        .arg("health")
        .arg("--json")
        .arg("--data-dir")
        .arg(&data_dir)
        .env("HOME", &home_dir)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("CODEX_HOME", data_dir.join(".codex"))
        .output()
        .expect("run cass health");
    let health_stdout = String::from_utf8_lossy(&health_out.stdout);
    let health_json: Value = serde_json::from_str(&health_stdout)
        .unwrap_or_else(|err| panic!("health JSON parse failed: {err}; stdout: {health_stdout}"));
    assert_eq!(
        health_json.get("status").and_then(Value::as_str),
        Some("healthy"),
        "post-watch health must report status=healthy; payload: {health_json}"
    );
    assert_eq!(
        health_json.get("healthy").and_then(Value::as_bool),
        Some(true),
        "post-watch health.healthy must be true; payload: {health_json}"
    );
    assert_eq!(
        health_json
            .get("state")
            .and_then(|s| s.get("database"))
            .and_then(|db| db.get("exists"))
            .and_then(Value::as_bool),
        Some(true),
        "post-watch state.database.exists must be true; payload: {health_json}"
    );
    assert_eq!(
        health_json
            .get("state")
            .and_then(|s| s.get("index"))
            .and_then(|i| i.get("exists"))
            .and_then(Value::as_bool),
        Some(true),
        "post-watch state.index.exists must be true; payload: {health_json}"
    );

    // Phase 4 — watch-once must never persist daemon watch_state.
    // Losing this invariant would cause every watch-once invocation
    // to start a long-running background daemon even in single-shot
    // agent usage.
    assert!(
        !data_dir.join("watch_state.json").exists(),
        "watch-once must not persist watch_state.json"
    );
}
