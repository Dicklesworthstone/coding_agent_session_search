//! Exercise the shipped CLI against real canonical storage, not injected input rows.
use super::*;
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::search::quill_bridge::QuillCassIndex;
use coding_agent_search::storage::sqlite::FrankenStorage;
use frankensearch::quill::cass::CassDocument;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
// Only the unix signal test below uses these.
#[cfg(unix)]
use std::{process::Stdio, time::Instant};

fn seed(dir: &Path) -> Result<PathBuf> {
    let db = dir.join("agent_search.db");
    let storage = FrankenStorage::open(&db)?;
    let agent = storage.ensure_agent(&Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    let mut lexical =
        QuillCassIndex::open_or_create(&coding_agent_search::search::tantivy::index_dir(dir)?)?;
    for (ordinal, count) in [(1, 1), (2, 3), (3, 1)] {
        let source_path = PathBuf::from(format!("/fixture/external-{ordinal}.jsonl"));
        let messages: Vec<_> = (0..count)
            .map(|idx| Message {
                id: None,
                idx,
                role: MessageRole::User,
                author: None,
                created_at: Some(1_700_000_000_500),
                content: format!(
                    "private corpus conversation {ordinal} message {idx} compiler evidence"
                ),
                extra_json: json!({}),
                snippets: Vec::new(),
            })
            .collect();
        let conversation = Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some(format!("external-{ordinal}")),
            title: Some(format!("external fixture {ordinal}")),
            source_path: source_path.clone(),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_001_000),
            approx_tokens: None,
            metadata_json: json!({}),
            messages,
            source_id: "local".into(),
            origin_host: None,
        };
        let inserted = storage.insert_conversation_tree(agent, None, &conversation)?;
        let documents: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| CassDocument {
                agent: "codex".into(),
                workspace: None,
                workspace_original: None,
                source_path: source_path.display().to_string(),
                msg_idx: message.idx as u64,
                created_at: message.created_at,
                title: conversation.title.clone(),
                content: message.content.clone(),
                source_id: "local".into(),
                origin_kind: "local".into(),
                origin_host: None,
                conversation_id: Some(inserted.conversation_id),
            })
            .collect();
        lexical.add_cass_documents(&documents)?;
    }
    lexical.commit()?;
    Ok(db)
}

fn process(server: &Server, dir: &Path, db: &Path) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    // Never let inherited provider, model-directory, governor or test hooks
    // turn this loopback fixture into a request against a real service.
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("CASS_") || key.starts_with("FRANKENSEARCH_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(dir)
        .args(["--color=never", "--db"])
        .arg(db)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("CASS_DATA_DIR", dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_INDEX_NO_PROGRESS_EVENTS", "1")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("CASS_EXTERNAL_EMBEDDINGS", "1")
        .env("CASS_EXTERNAL_EMBEDDING_URL", &server.url)
        .env("CASS_EXTERNAL_EMBEDDING_MODEL", "fixture-model")
        .env("CASS_EXTERNAL_EMBEDDING_DIMENSION", "384")
        .env("CASS_EXTERNAL_EMBEDDING_REVISION", "v1")
        .env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "2")
        .env("CASS_EXTERNAL_EMBEDDING_TIMEOUT_MS", "2000");
    command
}

fn backfill(server: &Server, dir: &Path, db: &Path, batches: u32) -> Command {
    let mut command = process(server, dir, db);
    command
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--batch-conversations",
            "1",
            "--json",
            "--max-batches",
        ])
        .arg(batches.to_string())
        .arg("--data-dir")
        .arg(dir);
    command
}

fn run(command: Command) -> Result<Output> {
    Ok(assert_cmd::Command::from_std(command)
        .timeout(Duration::from_secs(45))
        .output()?)
}

fn success(output: Output) -> Result<Value> {
    anyhow::ensure!(
        output.status.success(),
        "CLI failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn corpus(server: &Server) -> Vec<String> {
    server
        .take_inputs()
        .into_iter()
        .flatten()
        .filter(|text| text.starts_with("private corpus"))
        .collect()
}

fn signature(path: &Path) -> Result<BTreeMap<String, Vec<u32>>> {
    let index = VectorIndex::open_read_only(path)?;
    (0..index.record_count())
        .map(|row| {
            Ok((
                index.doc_id_at(row)?.to_owned(),
                index
                    .vector_at_f32(row)?
                    .into_iter()
                    .map(f32::to_bits)
                    .collect(),
            ))
        })
        .collect()
}

#[test]
fn external_cli_policy_builds_without_minilm_and_retains_one_provider() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut command = backfill(&server, dir.path(), &db, 10);
    command.env("CASS_SEMANTIC_EMBEDDER", "external");
    let report = success(run(command)?)?;
    assert_eq!(report["published"], true);
    assert_eq!(report["batches_completed"], 3);
    assert_eq!(report["model_initializations"], 1);
    let manifest = SemanticManifest::load(dir.path())?.context("published manifest")?;
    let artifact = manifest.quality_tier.context("quality artifact")?;
    assert_eq!(
        artifact.embedder_id,
        server.config("fixture-model", 384, "v1")?.identity()
    );
    assert_eq!(artifact.model_revision, artifact.embedder_id);
    assert_eq!(artifact.doc_count, 5);
    assert!(manifest.fast_tier.is_none());
    assert!(!dir.path().join("models").exists());
    assert_eq!(corpus(&server).len(), 5);
    Ok(())
}

#[test]
fn external_cli_canonical_resume_rejects_partial_batches_and_preserves_durable_vectors()
-> Result<()> {
    for (fault, retries) in [
        (PARTIAL, 0),
        (SERVER_FAILURE, 0),
        (BAD_DIMENSION, 0),
        (PARTIAL, 2),
        (SERVER_FAILURE, 2),
        (BAD_DIMENSION, 2),
    ] {
        let dir = tempfile::tempdir()?;
        let db = seed(dir.path())?;
        let server = Server::start(384)?;
        let mut first = backfill(&server, dir.path(), &db, 1);
        first.args(["--embedder", "external"]);
        let first_report = success(run(first)?)?;
        let staging = PathBuf::from(
            first_report["index_path"]
                .as_str()
                .context("staging path")?,
        );
        let before = fs::read(&staging)?;
        let checkpoint = SemanticManifest::load(dir.path())?
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(checkpoint.docs_embedded, 1);
        server.take_inputs();
        // Four preflight requests (three probes at two rows), then one good
        // corpus request: fail the second half of a three-message conversation.
        server
            .state
            .good_requests_before_fault
            .store(5, Ordering::SeqCst);
        server.state.fault.store(fault, Ordering::SeqCst);
        let mut failing = backfill(&server, dir.path(), &db, 10);
        failing
            .args(["--embedder", "external"])
            .env("CASS_EXTERNAL_EMBEDDING_MAX_RETRIES", retries.to_string());
        let error = run(failing)?;
        assert!(!error.status.success());
        assert_eq!(
            corpus(&server).len(),
            3 + if matches!(fault, SERVER_FAILURE | PARTIAL) {
                retries
            } else {
                0
            },
            "only transient HTTP and partial-response failures may be retried"
        );
        assert_eq!(fs::read(&staging)?, before);
        let retained = SemanticManifest::load(dir.path())?
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(
            serde_json::to_value(&retained)?,
            serde_json::to_value(&checkpoint)?
        );
        assert!(!vector_index_path(dir.path(), &retained.embedder_id).exists());
        server.state.fault.store(GOOD, Ordering::SeqCst);
        let mut resume = backfill(&server, dir.path(), &db, 10);
        resume.args(["--embedder", "external"]);
        let report = success(run(resume)?)?;
        assert_eq!(report["published"], true);
        assert_eq!(report["model_initializations"], 1);
        let sent = corpus(&server);
        assert_eq!(sent.len(), 4);
        assert!(sent.iter().all(|text| !text.contains("conversation 1")));
        let fresh = tempfile::tempdir()?;
        let fresh_db = seed(fresh.path())?;
        let mut independent = backfill(&server, fresh.path(), &fresh_db, 10);
        independent.args(["--embedder", "external"]);
        let fresh_report = success(run(independent)?)?;
        assert_eq!(
            signature(Path::new(report["index_path"].as_str().unwrap()))?,
            signature(Path::new(fresh_report["index_path"].as_str().unwrap()))?
        );
    }
    Ok(())
}

#[test]
fn external_cli_disabled_and_local_selection_never_send_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut disabled = backfill(&server, dir.path(), &db, 1);
    disabled
        .args(["--embedder", "external"])
        .env("CASS_EXTERNAL_EMBEDDINGS", "0");
    let output = run(disabled)?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("external_disabled"));
    assert!(!SemanticManifest::path(dir.path()).exists());
    assert!(server.take_inputs().is_empty());
    // Even valid consent plus a URL does not select an external producer.
    let mut local = backfill(&server, dir.path(), &db, 10);
    local.args(["--embedder", "hash"]);
    assert_eq!(success(run(local)?)?["embedder_id"], "fnv1a-384");
    assert!(server.take_inputs().is_empty());
    Ok(())
}

#[test]
fn external_cli_scheduled_policy_obeys_pause_before_preflight() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut paused = backfill(&server, dir.path(), &db, 2);
    paused
        .arg("--scheduled")
        .env("CASS_SEMANTIC_EMBEDDER", "external")
        .env("CASS_SEMANTIC_BACKFILL_FOREGROUND_ACTIVE", "1");
    let report = success(run(paused)?)?;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["model_initializations"], 0);
    assert!(server.take_inputs().is_empty());
    let mut admitted = backfill(&server, dir.path(), &db, 10);
    admitted
        .arg("--scheduled")
        .env("CASS_SEMANTIC_EMBEDDER", "external")
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1");
    assert_eq!(success(run(admitted)?)?["published"], true);
    assert_eq!(corpus(&server).len(), 5);
    Ok(())
}

#[test]
fn external_cli_query_uses_matching_space_and_disabled_queries_send_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut build = backfill(&server, dir.path(), &db, 10);
    build.args(["--embedder", "external"]);
    success(run(build)?)?;
    server.take_inputs();
    let query = "private corpus conversation 1 message 0 compiler evidence";
    for policy in [false, true] {
        let mut search = process(&server, dir.path(), &db);
        search.args([
            "search",
            query,
            "--mode",
            "semantic",
            "--no-daemon",
            "--no-maintenance",
            "--json",
            "--timeout",
            "15000",
            "--limit",
            "5",
        ]);
        if policy {
            search.env("CASS_SEMANTIC_EMBEDDER", "external");
        } else {
            search.args(["--model", "external"]);
        }
        let report = success(run(search)?)?;
        assert!(!report["hits"].as_array().context("search hits")?.is_empty());
        assert_eq!(corpus(&server), vec![query.to_owned()]);
    }
    let mut disabled = process(&server, dir.path(), &db);
    disabled
        .args([
            "search",
            query,
            "--mode",
            "semantic",
            "--model",
            "external",
            "--no-maintenance",
            "--json",
        ])
        .env("CASS_EXTERNAL_EMBEDDINGS", "0");
    assert!(!run(disabled)?.status.success());
    assert!(server.take_inputs().is_empty());
    Ok(())
}

#[test]
fn external_cli_search_admits_published_native_graph_and_falls_back_on_revocation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut build = backfill(&server, dir.path(), &db, 10);
    build.args(["--embedder", "external"]);
    success(run(build)?)?;
    server.take_inputs();

    let mut accelerate = process(&server, dir.path(), &db);
    accelerate.args(["models", "build-hnsw", "--tier", "quality", "--json"]);
    assert_eq!(success(run(accelerate)?)?["state_after"], "native_valid");
    assert!(server.take_inputs().is_empty());

    let query = "private corpus conversation 1 message 0 compiler evidence";
    let search = || -> Result<Value> {
        let mut command = process(&server, dir.path(), &db);
        command.args([
            "search",
            query,
            "--mode",
            "semantic",
            "--model",
            "external",
            "--no-daemon",
            "--no-maintenance",
            "--approximate",
            "--robot",
            "--robot-meta",
            "--limit",
            "2",
        ]);
        let result = success(run(command)?)?;
        assert!(!result["hits"].as_array().context("search hits")?.is_empty());
        assert_eq!(corpus(&server), vec![query.to_owned()]);
        Ok(result)
    };
    let native = search()?;
    assert!(
        native
            .pointer("/_meta/ann_stats")
            .is_some_and(Value::is_object),
        "{native}"
    );
    assert!(
        native.pointer("/_meta/ann_unavailable_reason").is_none(),
        "{native}"
    );

    let mut manifest = SemanticManifest::load(dir.path())?.context("published manifest")?;
    manifest.hnsw.as_mut().context("published graph")?.ready = false;
    manifest.save(dir.path())?;
    let exact = search()?;
    assert!(
        exact.pointer("/_meta/ann_stats").is_none_or(Value::is_null),
        "{exact}"
    );
    assert_eq!(
        exact["_meta"]["ann_unavailable_reason"],
        "ann_sidecar_missing"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn external_cli_signals_stop_after_inflight_request_and_resume_from_checkpoint() -> Result<()> {
    for (signal, expected_code) in [("-INT", 130), ("-TERM", 143)] {
        let dir = tempfile::tempdir()?;
        let db = seed(dir.path())?;
        let server = Server::start(384)?;
        let mut first = backfill(&server, dir.path(), &db, 1);
        first.args(["--embedder", "external"]);
        let report = success(run(first)?)?;
        let staged = PathBuf::from(report["index_path"].as_str().unwrap());
        let before = fs::read(&staged)?;
        let checkpoint = SemanticManifest::load(dir.path())?
            .unwrap()
            .checkpoint
            .unwrap();
        server.take_inputs();
        server.state.hold_corpus_reply.store(true, Ordering::SeqCst);
        let mut command = backfill(&server, dir.path(), &db, 10);
        command
            .args(["--embedder", "external"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let ready = Instant::now() + Duration::from_secs(20);
        while !server.state.corpus_waiting.load(Ordering::SeqCst) && Instant::now() < ready {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("backfill exited before request: {status}");
            }
            thread::sleep(Duration::from_millis(5));
        }
        if !server.state.corpus_waiting.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("backfill did not reach the synchronized corpus request");
        }
        assert!(
            Command::new("kill")
                .args([signal, &child.id().to_string()])
                .status()?
                .success()
        );
        // The child records a signal on a thread of its own. Answering at once
        // lets a busy machine send the next request before that thread runs.
        thread::sleep(Duration::from_millis(500));
        server
            .state
            .hold_corpus_reply
            .store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait()?.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if child.try_wait()?.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("cancelled CLI exceeded HTTP deadline and retained its worker");
        }
        let output = child.wait_with_output()?;
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["status"], "cancelled");
        assert_eq!(report["batches_completed"], 0);
        assert_eq!(fs::read(&staged)?, before);
        assert_eq!(
            serde_json::to_value(
                SemanticManifest::load(dir.path())?
                    .unwrap()
                    .checkpoint
                    .unwrap()
            )?,
            serde_json::to_value(&checkpoint)?
        );
        assert_eq!(
            corpus(&server).len(),
            2,
            "no subsequent request after signal"
        );
        let mut resume = backfill(&server, dir.path(), &db, 10);
        resume.args(["--embedder", "external"]);
        assert_eq!(success(run(resume)?)?["published"], true);
        assert_eq!(corpus(&server).len(), 4);
    }
    Ok(())
}

fn scheduled_fast(server: &Server, dir: &Path, db: &Path, batches: u32) -> Command {
    let mut command = process(server, dir, db);
    command
        .args([
            "models",
            "backfill",
            "--tier",
            "fast",
            "--embedder",
            "hash",
            "--batch-conversations",
            "1",
            "--scheduled",
            "--json",
            "--max-batches",
        ])
        .arg(batches.to_string())
        .arg("--data-dir")
        .arg(dir)
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1");
    command
}

#[test]
fn external_cli_direct_scheduled_calls_refuse_foreign_owners_before_preflight() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let other = Server::start(384)?;
    let mut first = backfill(&server, dir.path(), &db, 1);
    first.args(["--embedder", "external"]);
    let report = success(run(first)?)?;
    let staging = PathBuf::from(report["index_path"].as_str().context("staging path")?);
    let manifest_path = SemanticManifest::path(dir.path());
    let before = fs::read(&manifest_path)?;
    let vectors_before = fs::read(&staging)?;
    let wal = frankensearch::index::wal_path_for(&staging);
    let wal_before = fs::read(&wal).ok();
    server.take_inputs();

    // No internal parent flag: the public --scheduled option is sufficient.
    let mut fast = scheduled_fast(&server, dir.path(), &db, 1);
    fast.env_remove("CASS_SCHEDULE_PRESERVE_CHECKPOINT");
    let output = run(fast)?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("semantic_checkpoint_owned"));
    assert!(server.take_inputs().is_empty());
    assert_eq!(fs::read(&manifest_path)?, before);
    assert_eq!(fs::read(&staging)?, vectors_before);
    assert_eq!(fs::read(&wal).ok(), wal_before);
    assert!(!vector_index_path(dir.path(), "fnv1a-384").exists());

    for (key, value, diagnostic) in [
        (
            "CASS_EXTERNAL_EMBEDDING_MODEL",
            "different-model",
            "semantic_checkpoint_owned",
        ),
        (
            "CASS_EXTERNAL_EMBEDDING_DIMENSION",
            "128",
            "semantic_checkpoint_owned",
        ),
        (
            "CASS_EXTERNAL_EMBEDDING_REVISION",
            "different-revision",
            "semantic_checkpoint_owned",
        ),
        (
            "CASS_EXTERNAL_EMBEDDING_URL",
            other.url.as_str(),
            "semantic_checkpoint_owned",
        ),
        ("CASS_EXTERNAL_EMBEDDINGS", "0", "external_disabled"),
    ] {
        let mut command = backfill(&server, dir.path(), &db, 1);
        command
            .args(["--embedder", "external", "--scheduled"])
            .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
            .env_remove("CASS_SCHEDULE_PRESERVE_CHECKPOINT")
            .env(key, value);
        let output = run(command)?;
        assert!(!output.status.success(), "{key}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{key}"
        );
        assert!(
            server.take_inputs().is_empty(),
            "{key}: no original-endpoint preflight"
        );
        assert!(
            other.take_inputs().is_empty(),
            "{key}: no alternate-endpoint preflight"
        );
        assert_eq!(fs::read(&manifest_path)?, before, "{key}");
        assert_eq!(fs::read(&staging)?, vectors_before, "{key}");
        assert_eq!(fs::read(&wal).ok(), wal_before, "{key}");
    }

    let mut resume = backfill(&server, dir.path(), &db, 10);
    resume
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env_remove("CASS_SCHEDULE_PRESERVE_CHECKPOINT");
    let completed = success(run(resume)?)?;
    assert_eq!(completed["published"], true);
    assert_eq!(completed["model_initializations"], 1);
    let sent = corpus(&server);
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|text| !text.contains("conversation 1")));
    let fresh = tempfile::tempdir()?;
    let fresh_db = seed(fresh.path())?;
    let mut independent = backfill(&server, fresh.path(), &fresh_db, 10);
    independent.args(["--embedder", "external"]);
    let expected = success(run(independent)?)?;
    assert_eq!(
        signature(Path::new(completed["index_path"].as_str().unwrap()))?,
        signature(Path::new(expected["index_path"].as_str().unwrap()))?
    );
    Ok(())
}

#[test]
fn external_cli_direct_scheduled_corrupt_ledger_fails_before_storage_or_http() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let manifest = SemanticManifest::path(dir.path());
    fs::create_dir_all(manifest.parent().context("manifest parent")?)?;
    fs::write(&manifest, b"{incomplete checkpoint")?;
    let before = fs::read(&db)?;
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let shm = PathBuf::from(format!("{}-shm", db.display()));
    let wal_before = fs::read(&wal).ok();
    let shm_before = fs::read(&shm).ok();
    for selected in ["external", "hash"] {
        let mut command = backfill(&server, dir.path(), &db, 1);
        command
            .args(["--embedder", selected, "--scheduled"])
            .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
            .env_remove("CASS_SCHEDULE_PRESERVE_CHECKPOINT");
        let output = run(command)?;
        assert!(!output.status.success(), "{selected}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("semantic_checkpoint_unreadable"));
        assert!(server.take_inputs().is_empty(), "{selected}");
        assert_eq!(fs::read(&manifest)?, b"{incomplete checkpoint");
        assert_eq!(fs::read(&db)?, before);
        assert_eq!(fs::read(&wal).ok(), wal_before);
        assert_eq!(fs::read(&shm).ok(), shm_before);
        assert!(!vector_index_path(dir.path(), "fnv1a-384").exists());
    }
    Ok(())
}

#[test]
fn external_cli_direct_scheduled_pause_precedes_checkpoint_admission() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let manifest = SemanticManifest::path(dir.path());
    fs::create_dir_all(manifest.parent().context("manifest parent")?)?;
    fs::write(&manifest, b"{paused corrupt checkpoint")?;
    let mut command = backfill(&server, dir.path(), &db, 1);
    command
        .args(["--embedder", "external", "--scheduled"])
        .env_remove("CASS_SCHEDULE_PRESERVE_CHECKPOINT")
        .env("CASS_EXTERNAL_EMBEDDINGS", "0")
        .env("CASS_SEMANTIC_BACKFILL_FOREGROUND_ACTIVE", "1");
    let report = success(run(command)?)?;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["model_initializations"], 0);
    assert!(server.take_inputs().is_empty());
    assert_eq!(fs::read(manifest)?, b"{paused corrupt checkpoint");
    Ok(())
}

#[test]
fn external_cli_stale_scheduled_worker_cannot_erase_another_checkpoint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut first = backfill(&server, dir.path(), &db, 1);
    first.args(["--embedder", "external"]);
    let first_report = success(run(first)?)?;
    let staging = PathBuf::from(
        first_report["index_path"]
            .as_str()
            .context("staging path")?,
    );
    let manifest_path = SemanticManifest::path(dir.path());
    let manifest_before = fs::read(&manifest_path)?;
    let vectors_before = fs::read(&staging)?;
    let wal = frankensearch::index::wal_path_for(&staging);
    let wal_before = fs::read(&wal).ok();
    server.take_inputs();

    // This is the worker a stale fast-first schedule would have launched.
    let refused = run(scheduled_fast(&server, dir.path(), &db, 1))?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("semantic_checkpoint_owned"));
    assert!(
        server.take_inputs().is_empty(),
        "a hash worker must send no HTTP"
    );
    assert_eq!(fs::read(&manifest_path)?, manifest_before);
    assert_eq!(fs::read(&staging)?, vectors_before);
    assert_eq!(fs::read(&wal).ok(), wal_before);
    assert!(!vector_index_path(dir.path(), "fnv1a-384").exists());

    // A same-tier worker whose endpoint revision changed is not the owner either.
    let mut changed = backfill(&server, dir.path(), &db, 1);
    changed
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_EXTERNAL_EMBEDDING_REVISION", "v2")
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1");
    let refused = run(changed)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("semantic_checkpoint_owned"));
    assert!(
        server.take_inputs().is_empty(),
        "a foreign nightly producer must be refused before even fixed preflight probes"
    );
    assert_eq!(fs::read(&manifest_path)?, manifest_before);
    assert_eq!(fs::read(&staging)?, vectors_before);
    assert_eq!(fs::read(&wal).ok(), wal_before);

    let mut resume = backfill(&server, dir.path(), &db, 10);
    resume
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1");
    assert_eq!(success(run(resume)?)?["published"], true);
    let resumed = corpus(&server);
    assert_eq!(resumed.len(), 4);
    assert!(resumed.iter().all(|text| !text.contains("conversation 1")));
    let quality = SemanticManifest::load(dir.path())?
        .unwrap()
        .quality_tier
        .unwrap();
    let signature_before = signature(&dir.path().join(&quality.index_path))?;
    assert_eq!(
        success(run(scheduled_fast(&server, dir.path(), &db, 10))?)?["published"],
        true
    );
    assert!(server.take_inputs().is_empty());
    assert_eq!(
        SemanticManifest::load(dir.path())?.unwrap().quality_tier,
        Some(quality.clone())
    );
    assert_eq!(
        signature(&dir.path().join(&quality.index_path))?,
        signature_before
    );
    Ok(())
}

#[cfg(unix)]
fn nightly(server: &Server, dir: &Path, db: &Path) -> Command {
    let mut command = process(server, dir, db);
    // A real nightly invokes connector discovery. Carry only the explicit
    // fixture settings, not agent-home overrides from the developer's shell.
    let environment: Vec<_> = command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key.to_os_string(), value.to_os_string())))
        .collect();
    command
        .env_clear()
        .envs(environment)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args([
            "schedule",
            "run",
            "--job",
            "nightly",
            "--force",
            "--json",
            "--data-dir",
        ])
        .arg(dir)
        .env("CASS_SEMANTIC_EMBEDDER", "external")
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT", "1")
        .env("CASS_SCHEDULE_MAX_BACKFILL_BATCHES", "1");
    command
}

#[cfg(unix)]
#[test]
fn external_cli_nightly_resumes_quality_across_budget_boundaries_before_starting_fast() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut first = backfill(&server, dir.path(), &db, 1);
    first.args(["--embedder", "external"]);
    success(run(first)?)?;
    let original = SemanticManifest::load(dir.path())?
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(original.docs_embedded, 1);
    server.take_inputs();

    for (night, corpus_count) in [(1, 3), (2, 1)] {
        let report = success(run(nightly(&server, dir.path(), &db))?)?;
        let workers: Vec<_> = report["steps"]
            .as_array()
            .context("nightly steps")?
            .iter()
            .filter(|step| {
                step["name"].as_str().is_some_and(|name| {
                    name.starts_with("semantic-backfill:fast:")
                        || name.starts_with("semantic-backfill:quality:")
                })
            })
            .collect();
        assert_eq!(
            workers.len(),
            1,
            "one worker in the shared nightly budget: {report}"
        );
        assert_eq!(
            workers[0]["result"]["tier"], "quality",
            "night {night}: {report}"
        );
        let sent = corpus(&server);
        assert_eq!(sent.len(), corpus_count, "night {night}");
        assert!(sent.iter().all(|text| !text.contains("conversation 1")));
        let manifest = SemanticManifest::load(dir.path())?.context("nightly manifest")?;
        assert!(
            manifest.fast_tier.is_none(),
            "fast cannot preempt unfinished quality work"
        );
        if night == 1 {
            let checkpoint = manifest
                .checkpoint
                .context("bounded quality continuation")?;
            assert_eq!(checkpoint.embedder_id, original.embedder_id);
            assert_eq!(checkpoint.tier, TierKind::Quality);
            assert_eq!(checkpoint.docs_embedded, 4);
        } else {
            assert!(manifest.checkpoint.is_none());
            let artifact = manifest
                .quality_tier
                .context("completed external quality")?;
            assert_eq!(artifact.doc_count, 5);
            assert!(artifact.ready);
        }
    }
    let fresh = tempfile::tempdir()?;
    let fresh_db = seed(fresh.path())?;
    let mut independent = backfill(&server, fresh.path(), &fresh_db, 10);
    independent.args(["--embedder", "external"]);
    let expected = success(run(independent)?)?;
    assert_eq!(
        signature(&vector_index_path(dir.path(), &original.embedder_id))?,
        signature(Path::new(expected["index_path"].as_str().unwrap()))?
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn external_cli_nightly_refuses_disabled_or_changed_resume_configuration_without_http() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut first = backfill(&server, dir.path(), &db, 1);
    first.args(["--embedder", "external"]);
    let checkpoint = success(run(first)?)?;
    let staged = PathBuf::from(checkpoint["index_path"].as_str().context("staging path")?);
    let manifest_before = fs::read(SemanticManifest::path(dir.path()))?;
    let vectors_before = fs::read(&staged)?;
    server.take_inputs();
    for (key, value) in [
        ("CASS_EXTERNAL_EMBEDDINGS", "0"),
        ("CASS_EXTERNAL_EMBEDDING_REVISION", "another-revision"),
    ] {
        let mut command = nightly(&server, dir.path(), &db);
        command.env(key, value);
        let output = run(command)?;
        assert!(!output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["ok"], false);
        let failure = report["steps"]
            .as_array()
            .context("nightly steps")?
            .iter()
            .find(|step| step["name"] == "semantic-backfill-plan")
            .context("a named checkpoint admission failure")?;
        assert_eq!(failure["result"]["semantic_workers_started"], false);
        assert!(
            server.take_inputs().is_empty(),
            "planning cannot send even probes"
        );
        assert_eq!(
            fs::read(SemanticManifest::path(dir.path()))?,
            manifest_before
        );
        assert_eq!(fs::read(&staged)?, vectors_before);
    }
    Ok(())
}

#[test]
fn external_cli_protected_worker_refuses_ledger_and_consent_before_storage_or_http() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    let mut first = backfill(&server, dir.path(), &db, 1);
    first.args(["--embedder", "external"]);
    let first_report = success(run(first)?)?;
    let staging = PathBuf::from(
        first_report["index_path"]
            .as_str()
            .context("staging path")?,
    );
    let ledger = SemanticManifest::path(dir.path());
    let ledger_before = fs::read(&ledger)?;
    let vectors_before = fs::read(&staging)?;
    let database_before = fs::read(&db)?;
    let sidecar = |suffix: &str| {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let wal = sidecar("-wal");
    let shm = sidecar("-shm");
    let sidecars_before = (fs::read(&wal).ok(), fs::read(&shm).ok());
    server.take_inputs();

    let mut disabled = backfill(&server, dir.path(), &db, 1);
    disabled
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1")
        .env("CASS_EXTERNAL_EMBEDDINGS", "0");
    let refused = run(disabled)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("external_disabled"));
    assert!(server.take_inputs().is_empty());
    assert_eq!(fs::read(&ledger)?, ledger_before);

    fs::write(&ledger, b"{broken-worker-ledger")?;
    // The external worker must not open the archive before discovering that
    // its ledger cannot be admitted. Local workers retain their old late gate.
    let mut external = backfill(&server, dir.path(), &db, 1);
    external
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1");
    let refused = run(external)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("semantic_checkpoint_unreadable"));
    assert!(server.take_inputs().is_empty());
    assert_eq!(fs::read(&ledger)?, b"{broken-worker-ledger");
    assert_eq!(fs::read(&staging)?, vectors_before);
    assert_eq!(fs::read(&db)?, database_before);
    assert_eq!((fs::read(&wal).ok(), fs::read(&shm).ok()), sidecars_before);
    // Restore the same checkpoint and prove this refusal did not destroy resume.
    fs::write(&ledger, &ledger_before)?;
    let mut resume = backfill(&server, dir.path(), &db, 10);
    resume
        .args(["--embedder", "external", "--scheduled"])
        .env("CASS_SEMANTIC_BACKFILL_FORCE", "1")
        .env("CASS_SCHEDULE_PRESERVE_CHECKPOINT", "1");
    let resumed = success(run(resume)?)?;
    assert_eq!(resumed["published"], true);
    assert_eq!(resumed["model_initializations"], 1);
    let sent = corpus(&server);
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|text| !text.contains("conversation 1")));
    Ok(())
}

#[test]
fn gh587_external_cli_transient_null_vector_retries_and_persistent_fails_closed() -> Result<()> {
    // 1) Transient HTTP 200 null-vector fault with MAX_RETRIES=5 retries only
    // the malformed sub-batch and converges to the exact same published vectors
    // as a clean independent run.
    let dir = tempfile::tempdir()?;
    let db = seed(dir.path())?;
    let server = Server::start(384)?;
    // Four preflight requests (two rounds x two sub-batches of 2+1 probes),
    // then two good corpus requests; corrupt only the third corpus request once.
    server
        .state
        .good_requests_before_fault
        .store(6, Ordering::SeqCst);
    server.state.one_shot_fault.store(true, Ordering::SeqCst);
    server.state.fault.store(NULL_VECTOR, Ordering::SeqCst);
    let mut retrying = backfill(&server, dir.path(), &db, 10);
    retrying
        .args(["--embedder", "external"])
        .env("CASS_EXTERNAL_EMBEDDING_MAX_RETRIES", "5");
    let report = success(run(retrying)?)?;
    assert_eq!(report["published"], true);
    let sent = corpus(&server);
    assert_eq!(
        sent.len(),
        6,
        "only the single failed one-input sub-batch should be resent (5 corpus inputs + 1 retry)"
    );
    let clean_dir = tempfile::tempdir()?;
    let clean_db = seed(clean_dir.path())?;
    let mut clean = backfill(&server, clean_dir.path(), &clean_db, 10);
    clean.args(["--embedder", "external"]);
    let clean_report = success(run(clean)?)?;
    assert_eq!(
        signature(Path::new(report["index_path"].as_str().unwrap()))?,
        signature(Path::new(clean_report["index_path"].as_str().unwrap()))?,
        "retried null-vector backfill must match a clean independent build bit-for-bit"
    );

    // 2) Negative control: persistent HTTP 200 null-vector fault exhausts
    // retries, never publishes or poisons vectors, and retains the prior
    // checkpoint untouched.
    let neg_dir = tempfile::tempdir()?;
    let neg_db = seed(neg_dir.path())?;
    server.take_inputs();
    let mut first = backfill(&server, neg_dir.path(), &neg_db, 1);
    first.args(["--embedder", "external"]);
    let first_report = success(run(first)?)?;
    let staging = PathBuf::from(first_report["index_path"].as_str().unwrap());
    let staging_before = fs::read(&staging)?;
    let checkpoint_before = SemanticManifest::load(neg_dir.path())?
        .unwrap()
        .checkpoint
        .unwrap();
    server.take_inputs();
    server
        .state
        .good_requests_before_fault
        .store(5, Ordering::SeqCst);
    server.state.one_shot_fault.store(false, Ordering::SeqCst);
    server.state.fault.store(NULL_VECTOR, Ordering::SeqCst);
    let mut persistent = backfill(&server, neg_dir.path(), &neg_db, 10);
    persistent
        .args(["--embedder", "external"])
        .env("CASS_EXTERNAL_EMBEDDING_MAX_RETRIES", "2");
    let failed = run(persistent)?;
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("external_response_json"),
        "expected external_response_json error, got: {stderr}"
    );
    assert_eq!(
        corpus(&server).len(),
        5,
        "2 good inputs + 1 failed input + 2 bounded retries = 5, with no later batches sent"
    );
    assert_eq!(fs::read(&staging)?, staging_before);
    assert_eq!(
        SemanticManifest::load(neg_dir.path())?.unwrap().checkpoint,
        Some(checkpoint_before)
    );
    assert!(
        SemanticManifest::load(neg_dir.path())?
            .unwrap()
            .quality_tier
            .is_none()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn gh587_external_cli_backfill_converges_across_wal_checkpoint_and_bookkeeping() -> Result<()> {
    // End-to-end CLI regression for GH #587 Part 1:
    // 1) A frozen archive undergoing WAL checkpointing + non-canonical
    //    bookkeeping writes mid-embedding MUST converge and publish cleanly.
    // 2) Negative control: a real canonical content edit mid-embedding MUST
    //    still fail closed with "canonical archive changed".
    for mutate_canonical in [false, true] {
        let dir = tempfile::tempdir()?;
        let db = seed(dir.path())?;
        let server = Server::start(384)?;
        // First batch creates a staging checkpoint so the second invocation
        // exercises `reconcile_backfill_from_storage` (both ReplayProof and
        // SemanticBuildSnapshot active across embedding).
        let mut first = backfill(&server, dir.path(), &db, 1);
        first.args(["--embedder", "external"]);
        let first_report = success(run(first)?)?;
        assert_eq!(first_report["checkpoint_saved"], true);
        assert_eq!(first_report["published"], false);

        server.state.corpus_waiting.store(false, Ordering::SeqCst);
        server.state.hold_corpus_reply.store(true, Ordering::SeqCst);
        let mut command = process(&server, dir.path(), &db);
        command
            .args([
                "models",
                "backfill",
                "--tier",
                "quality",
                "--embedder",
                "external",
                "--batch-conversations",
                "10",
                "--max-batches",
                "1",
                "--json",
                "--data-dir",
            ])
            .arg(dir.path())
            .env("CASS_EXTERNAL_EMBEDDING_TIMEOUT_MS", "10000")
            .env("CASS_SEMANTIC_STREAM_REPLAY", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !server.state.corpus_waiting.load(Ordering::SeqCst) {
            if let Some(status) = child.try_wait()? {
                let output = child.wait_with_output()?;
                anyhow::bail!(
                    "CLI exited before corpus wait ({status}): stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "timed out waiting for CLI backfill to enter embedding phase"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Perform concurrent archive activity while `cass models backfill` is
        // actively blocked inside `embed_messages_with_sink`.
        let handle = FrankenStorage::open(&db)?;
        if mutate_canonical {
            handle
                .raw()
                .execute("UPDATE messages SET content = 'mutated mid-cli-backfill' WHERE id = 1")?;
        } else {
            handle.set_last_embedded_message_id("other-cli-watermark", 42)?;
            handle.raw().execute(
                "CREATE TABLE IF NOT EXISTS gh587_cli_bookkeeping (id INTEGER PRIMARY KEY)",
            )?;
            handle
                .raw()
                .execute("INSERT OR REPLACE INTO gh587_cli_bookkeeping VALUES (1)")?;
            let _ = handle.raw().query("PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        let _ = handle.close_without_checkpoint();
        server
            .state
            .hold_corpus_reply
            .store(false, Ordering::SeqCst);

        let output = child.wait_with_output()?;
        if mutate_canonical {
            assert!(
                !output.status.success(),
                "canonical mutation mid-embedding must fail closed"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("canonical archive changed"),
                "expected canonical archive changed error, got: {stderr}"
            );
            assert!(
                SemanticManifest::load(dir.path())?
                    .unwrap()
                    .quality_tier
                    .is_none(),
                "failed canonical verification must not publish"
            );
        } else {
            let report = success(output)?;
            assert_eq!(report["published"], true);
            let clean_dir = tempfile::tempdir()?;
            let clean_db = seed(clean_dir.path())?;
            let mut clean = backfill(&server, clean_dir.path(), &clean_db, 10);
            clean.args(["--embedder", "external"]);
            let clean_report = success(run(clean)?)?;
            assert_eq!(
                signature(Path::new(report["index_path"].as_str().unwrap()))?,
                signature(Path::new(clean_report["index_path"].as_str().unwrap()))?,
                "backfill across WAL checkpoint + bookkeeping must match clean build bit-for-bit"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn gh594_gh595_cli_noop_cache_and_incremental_progress_events() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("agent_search.db");
    let claude_dir = dir.path().join(".claude/projects/gh595-proj");
    fs::create_dir_all(&claude_dir)?;
    let write_session = |ordinal: usize| -> Result<()> {
        let lines = [
            json!({
                "type": "user",
                "uuid": format!("u-{ordinal}-0"),
                "sessionId": format!("s-{ordinal:04}"),
                "timestamp": format!("2026-10-01T10:{ordinal:02}:00.000Z"),
                "cwd": "/tmp/gh595-proj",
                "message": {"role": "user", "content": format!("GH595 user prompt session {ordinal} diagnostics")}
            }),
            json!({
                "type": "assistant",
                "uuid": format!("u-{ordinal}-1"),
                "sessionId": format!("s-{ordinal:04}"),
                "timestamp": format!("2026-10-01T10:{ordinal:02}:10.000Z"),
                "cwd": "/tmp/gh595-proj",
                "message": {"role": "assistant", "content": format!("GH595 assistant reply session {ordinal} diagnostics")}
            }),
        ];
        let path = claude_dir.join(format!("session-{ordinal:04}.jsonl"));
        fs::write(&path, format!("{}\n{}\n", lines[0], lines[1]))?;
        let past = std::time::SystemTime::now() - Duration::from_secs(7200);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(past)?;
        Ok(())
    };
    for ordinal in 0..4 {
        write_session(ordinal)?;
    }

    let server = Server::start(384)?;

    // 1) Initial full index + full backfill.
    let mut idx1 = process(&server, dir.path(), &db);
    idx1.args(["index", "--full", "--json", "--data-dir"])
        .arg(dir.path());
    let _ = success(run(idx1)?)?;

    let mut bf1 = process(&server, dir.path(), &db);
    bf1.args([
        "models",
        "backfill",
        "--tier",
        "quality",
        "--embedder",
        "external",
        "--batch-conversations",
        "64",
        "--max-batches",
        "1",
        "--json",
        "--data-dir",
    ])
    .arg(dir.path());
    let rep1 = success(run(bf1)?)?;
    assert_eq!(rep1["status"], "published");
    assert_eq!(rep1["published"], true);
    assert_eq!(rep1["embedded_docs"], 8);

    // 2) Run a zero-change `cass index`, then verify `cass models backfill`
    //    hits the O(1) completed cache (`complete` only, zero canonical replay).
    let mut idx_noop = process(&server, dir.path(), &db);
    idx_noop
        .args(["index", "--json", "--data-dir"])
        .arg(dir.path());
    let _ = success(run(idx_noop)?)?;

    server.take_inputs();
    let noop_prog = dir.path().join("noop-progress.jsonl");
    let mut bf_noop = process(&server, dir.path(), &db);
    bf_noop
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "64",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path())
        .env("CASS_SEMANTIC_PROGRESS_JSONL", &noop_prog);
    let rep_noop = success(run(bf_noop)?)?;
    assert_eq!(rep_noop["status"], "unchanged");
    assert_eq!(rep_noop["unchanged"], true);
    assert_eq!(rep_noop["embedded_docs"], 0);
    assert!(corpus(&server).is_empty());
    let noop_events: Vec<String> = fs::read_to_string(&noop_prog)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        noop_events,
        vec!["complete".to_owned()],
        "no-op backfill after zero-change `cass index` must hit O(1) cache without replay; got {noop_events:?}"
    );

    // 3) Append 1 new session -> `cass index` -> incremental backfill with
    //    RSS budget enabled + progress JSONL. Verify only 2 delta docs embed,
    //    RSS measurement is enforced, and post-replay phases are emitted.
    write_session(4)?;
    let mut idx_inc = process(&server, dir.path(), &db);
    idx_inc
        .args(["index", "--json", "--data-dir"])
        .arg(dir.path());
    let _ = success(run(idx_inc)?)?;

    server.take_inputs();
    let inc_prog = dir.path().join("inc-progress.jsonl");
    let mut bf_inc = process(&server, dir.path(), &db);
    bf_inc
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "64",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path())
        .env("CASS_SEMANTIC_PROGRESS_JSONL", &inc_prog)
        .env("CASS_SEMANTIC_MAX_BACKFILL_RSS_MB", "4096");
    let rep_inc = success(run(bf_inc)?)?;
    assert_eq!(rep_inc["status"], "published");
    assert_eq!(rep_inc["unchanged"], false);
    assert_eq!(rep_inc["embedded_docs"], 2);
    assert_eq!(rep_inc["memory_budget"]["enforced"], true);
    assert!(
        rep_inc["memory_budget"]["resident_mb"]
            .as_u64()
            .is_some_and(|mb| mb > 0),
        "resident_mb must be measured: {}",
        rep_inc["memory_budget"]
    );
    let inc_events: Vec<String> = fs::read_to_string(&inc_prog)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    for expected in [
        "packet_replay_start",
        "packet_replay_done",
        "parent_proof_start",
        "parent_proof_done",
        "staging_write_start",
        "staging_write_done",
        "publish_start",
        "publish_done",
        "complete",
    ] {
        assert!(
            inc_events.iter().any(|ev| ev == expected),
            "expected `{expected}` in incremental backfill progress JSONL; got {inc_events:?}"
        );
    }

    // 4) Negative control: raw SQL edit BEFORE a zero-change `cass index` must
    //    NOT be masked by the no-op index cache rebind and must trigger repair.
    {
        let storage = FrankenStorage::open(&db)?;
        storage.raw().execute(
            "UPDATE messages SET content = 'tampered raw sql before noop index' WHERE id = 1",
        )?;
        let _ = storage.raw().query("PRAGMA wal_checkpoint(TRUNCATE);")?;
        storage.close()?;
    }
    let mut idx_after_tamper = process(&server, dir.path(), &db);
    idx_after_tamper
        .args(["index", "--json", "--data-dir"])
        .arg(dir.path());
    let _ = success(run(idx_after_tamper)?)?;

    server.take_inputs();
    let mut bf_repair = process(&server, dir.path(), &db);
    bf_repair
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "64",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let rep_repair = success(run(bf_repair)?)?;
    assert_eq!(rep_repair["status"], "published");
    assert_eq!(rep_repair["unchanged"], false);
    assert_eq!(rep_repair["embedded_docs"], 1);
    Ok(())
}

#[test]
fn gh599_external_backfill_packs_full_configured_http_batches_on_mixed_lengths() -> Result<()> {
    let seed_mixed_db = |db_path: &Path| -> Result<()> {
        let storage = FrankenStorage::open(db_path)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let mut messages = Vec::new();
        for idx in 0..24 {
            // Mix 4 long unsplit messages (~1,900 chars) with 20 short (~160 char)
            // messages. Under the local-ONNX 16 KiB char budget, 16384 / 1900 = 8
            // would slice this 24-item batch into >=3 tiny HTTP calls even with
            // CASS_EXTERNAL_EMBEDDING_BATCH_SIZE=24.
            let content = if idx % 6 == 0 {
                format!(
                    "private corpus long message {idx} {}",
                    "diagnostics-payload ".repeat(90)
                )
            } else {
                format!(
                    "private corpus short message {idx} compiler token sequence verification {}",
                    "word ".repeat(16)
                )
            };
            messages.push(Message {
                id: None,
                idx,
                role: MessageRole::User,
                author: None,
                created_at: Some(1_700_000_000_500 + idx),
                content,
                extra_json: json!({}),
                snippets: Vec::new(),
            });
        }
        let conversation = Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some("gh599-mixed".into()),
            title: Some("gh599 mixed lengths".into()),
            source_path: PathBuf::from("/fixture/gh599-mixed.jsonl"),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_001_000),
            approx_tokens: None,
            metadata_json: json!({}),
            messages,
            source_id: "local".into(),
            origin_host: None,
        };
        storage.insert_conversation_tree(agent, None, &conversation)?;
        Ok(())
    };

    let dir = tempfile::tempdir()?;
    let db = dir.path().join("agent_search.db");
    seed_mixed_db(&db)?;

    let server = Server::start_with_max_batch(384, 24)?;
    let mut bf = process(&server, dir.path(), &db);
    bf.env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "24")
        .env("CASS_EXTERNAL_EMBEDDING_MAX_REQUEST_BYTES", "262144")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "64",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let report = success(run(bf)?)?;
    assert_eq!(report["status"], "published");
    assert_eq!(report["embedded_docs"], 24);

    let corpus_requests: Vec<Vec<String>> = server
        .take_inputs()
        .into_iter()
        .filter(|req| req.iter().any(|text| text.starts_with("private corpus")))
        .collect();
    assert_eq!(
        corpus_requests.len(),
        1,
        "mixed-length external backfill must pack all 24 items into one configured HTTP batch instead of slicing by the 16 KiB local-ONNX cap; got sizes {:?}",
        corpus_requests.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert_eq!(corpus_requests[0].len(), 24);

    // Explicit CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET override must still apply
    // when an operator intentionally requests a smaller per-request char cap.
    let dir_override = tempfile::tempdir()?;
    let db_override = dir_override.path().join("agent_search.db");
    seed_mixed_db(&db_override)?;
    let mut bf_override = process(&server, dir_override.path(), &db_override);
    bf_override
        .env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "24")
        .env("CASS_EXTERNAL_EMBEDDING_MAX_REQUEST_BYTES", "262144")
        .env("CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET", "4096")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "64",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir_override.path());
    let rep_override = success(run(bf_override)?)?;
    assert_eq!(rep_override["status"], "published");
    assert_eq!(rep_override["embedded_docs"], 24);

    let override_requests: Vec<Vec<String>> = server
        .take_inputs()
        .into_iter()
        .filter(|req| req.iter().any(|text| text.starts_with("private corpus")))
        .collect();
    assert!(
        override_requests.len() > 1,
        "explicit CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET=4096 must split requests; got {:?}",
        override_requests.iter().map(Vec::len).collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn gh599_models_backfill_dry_run_predicts_exact_doc_counts_without_mutating_or_calling_server()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("agent_search.db");
    {
        let storage = FrankenStorage::open(&db)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        // 4 conversations with deliberately skewed lengths:
        // Conv 1: 3 long messages (>4,500 chars) -> 3 * 8 = 24 passages
        // Conv 2: 2 medium messages (2,600 chars) -> 2 * 6 = 12 passages + 1 low-signal "ok" (0 docs)
        // Conv 3: 5 short messages (1 doc each) -> 5 docs
        // Conv 4: 4 short messages (1 doc each) -> 4 docs
        // Total: 4 convs, 15 messages, 5 multi-passage msgs, 1 skipped passage, 45 docs.
        let long_msg = format!("private corpus long {}", "alpha-beta-gamma ".repeat(300));
        let med_msg = format!("private corpus medium {}", "delta-epsilon ".repeat(185));
        assert!(long_msg.chars().count() > 4_500);
        assert!(med_msg.chars().count() > 2_550 && med_msg.chars().count() < 3_060);

        let conv_specs: Vec<(i64, Vec<String>)> = vec![
            (1, vec![long_msg.clone(), long_msg.clone(), long_msg]),
            (2, vec![med_msg.clone(), med_msg, "ok".into()]),
            (
                3,
                (0..5)
                    .map(|i| format!("private corpus short c3 message {i} unique payload"))
                    .collect(),
            ),
            (
                4,
                (0..4)
                    .map(|i| format!("private corpus short c4 message {i} unique payload"))
                    .collect(),
            ),
        ];
        for (ordinal, contents) in conv_specs {
            let messages: Vec<Message> = contents
                .into_iter()
                .enumerate()
                .map(|(idx, content)| Message {
                    id: None,
                    idx: idx as i64,
                    role: MessageRole::User,
                    author: None,
                    created_at: Some(1_700_000_000_500 + ordinal * 100 + idx as i64),
                    content,
                    extra_json: json!({}),
                    snippets: Vec::new(),
                })
                .collect();
            let conversation = Conversation {
                id: None,
                agent_slug: "codex".into(),
                workspace: None,
                external_id: Some(format!("gh599-dryrun-{ordinal}")),
                title: Some(format!("gh599 dryrun {ordinal}")),
                source_path: PathBuf::from(format!("/fixture/gh599-dryrun-{ordinal}.jsonl")),
                started_at: Some(1_700_000_000_000),
                ended_at: Some(1_700_000_001_000),
                approx_tokens: None,
                metadata_json: json!({}),
                messages,
                source_id: "local".into(),
                origin_host: None,
            };
            storage.insert_conversation_tree(agent, None, &conversation)?;
        }
    }

    let server = Server::start_with_max_batch(384, 64)?;

    // 1) --dry-run --json with consent configured: exact counts, zero HTTP calls, zero disk writes.
    let mut dry = process(&server, dir.path(), &db);
    dry.env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "64")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "2",
            "--dry-run",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let plan = success(run(dry)?)?;
    assert_eq!(plan["status"], "dry_run");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["chunking_version"], 2);
    assert_eq!(plan["max_embed_chars"], 2000);
    assert_eq!(plan["embedding_passage_chars"], 510);
    assert_eq!(plan["max_embedding_passages"], 8);
    assert_eq!(plan["total_conversations"], 4);
    assert_eq!(plan["total_messages"], 15);
    assert_eq!(plan["multi_passage_messages"], 5);
    assert_eq!(plan["skipped_passages"], 1);
    assert_eq!(plan["estimated_docs"], 45);
    assert_eq!(plan["max_docs_in_conversation"], 24);
    assert_eq!(plan["dimension"], 384);
    assert_eq!(plan["estimated_vector_payload_bytes"], 45 * 384 * 2);
    assert_eq!(plan["embed_batch_char_budget"], 0);
    assert_eq!(plan["external_consent_enabled"], true);
    assert_eq!(plan["external_batch_size"], 64);
    assert_eq!(plan["first_batch"]["conversations"], 2);
    assert_eq!(plan["first_batch"]["estimated_docs"], 36);
    assert_eq!(plan["first_batch"]["stopped_by"], "batch_conversations");
    assert_eq!(plan["resuming_checkpoint"], false);
    assert!(plan["staged_vectors"].is_null());
    assert!(
        server.take_inputs().is_empty(),
        "--dry-run must never send preflight probes or archive text to external endpoints"
    );
    assert!(
        !dir.path().join("vector_index").exists(),
        "--dry-run must not create vector_index or manifest files"
    );

    // 2) --dry-run accurately reflects CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT caps.
    let mut dry_capped = process(&server, dir.path(), &db);
    dry_capped
        .env("CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT", "4")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "4",
            "--dry-run",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let capped_plan = success(run(dry_capped)?)?;
    assert_eq!(capped_plan["first_batch"]["conversations"], 1);
    assert_eq!(capped_plan["first_batch"]["estimated_docs"], 24);
    assert_eq!(
        capped_plan["first_batch"]["stopped_by"],
        "max_messages_per_checkpoint"
    );

    // 3) --dry-run works for --embedder external even before CASS_EXTERNAL_EMBEDDINGS=1 consent.
    let mut dry_no_consent = process(&server, dir.path(), &db);
    dry_no_consent
        .env("CASS_EXTERNAL_EMBEDDINGS", "0")
        .env("CASS_EXTERNAL_EMBEDDING_DIMENSION", "1024")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "2",
            "--dry-run",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let no_consent_plan = success(run(dry_no_consent)?)?;
    assert_eq!(no_consent_plan["status"], "dry_run");
    assert_eq!(no_consent_plan["external_consent_enabled"], false);
    assert_eq!(no_consent_plan["dimension"], 1024);
    assert_eq!(
        no_consent_plan["estimated_vector_payload_bytes"],
        45 * 1024 * 2
    );
    assert!(server.take_inputs().is_empty());

    // 4) Human-readable --dry-run prints the key planning summary cleanly.
    let mut dry_human = process(&server, dir.path(), &db);
    dry_human
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "2",
            "--dry-run",
            "--data-dir",
        ])
        .arg(dir.path());
    let human_out = run(dry_human)?;
    assert!(
        human_out.status.success(),
        "human --dry-run failed: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_stdout.contains("Semantic backfill (dry-run)"));
    assert!(human_stdout.contains("Estimated docs: 45"));
    assert!(human_stdout.contains("First batch (limit 2): 2 conversations, 6 messages, 36 docs"));
    assert!(server.take_inputs().is_empty());

    // 5) Real backfill matches the dry-run prediction bit-for-bit on Batch 1 and total published docs.
    let mut batch1 = process(&server, dir.path(), &db);
    batch1
        .env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "64")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "2",
            "--max-batches",
            "1",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let rep1 = success(run(batch1)?)?;
    assert_eq!(rep1["status"], "checkpointed");
    assert_eq!(
        rep1["conversations_processed"],
        plan["first_batch"]["conversations"]
    );
    assert_eq!(rep1["embedded_docs"], plan["first_batch"]["estimated_docs"]);

    let mut finish = process(&server, dir.path(), &db);
    finish
        .env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "64")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            "2",
            "--max-batches",
            "10",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path());
    let rep_done = success(run(finish)?)?;
    assert_eq!(rep_done["status"], "published");
    let manifest_raw = fs::read_to_string(dir.path().join("vector_index/semantic_manifest.json"))?;
    let manifest: Value = serde_json::from_str(&manifest_raw)?;
    assert_eq!(
        manifest["quality_tier"]["doc_count"], plan["estimated_docs"],
        "real published doc_count must match --dry-run estimated_docs exactly"
    );
    Ok(())
}

/// A quality backfill of `batch_conversations`: one or more real batches, or
/// with `batches` absent a JSON (`json`) or text dry run.
fn gh622_backfill(
    server: &Server,
    dir: &Path,
    db: &Path,
    batch_conversations: &str,
    batches: Option<&str>,
    json: bool,
) -> Command {
    let mut command = process(server, dir, db);
    command
        .env("CASS_EXTERNAL_EMBEDDING_BATCH_SIZE", "64")
        .args([
            "models",
            "backfill",
            "--tier",
            "quality",
            "--embedder",
            "external",
            "--batch-conversations",
            batch_conversations,
        ]);
    match batches {
        Some(batches) => command.args(["--max-batches", batches]),
        None => command.arg("--dry-run"),
    };
    if json {
        command.arg("--json");
    }
    command.arg("--data-dir").arg(dir);
    command
}

#[test]
fn gh622_a_preview_after_a_checkpoint_counts_what_still_lacks_vectors() -> Result<()> {
    // A batch that skips a conversation over its message cap can still take a
    // later one, so its cursor ends at the end of the archive while work is
    // left. The preview planned from that cursor and found nothing to do.
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("agent_search.db");
    {
        let storage = FrankenStorage::open(&db)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        // One doc per message: conversations of 1, 2, 5 and 2 messages.
        for (ordinal, count) in [(1_i64, 1_i64), (2, 2), (3, 5), (4, 2)] {
            let messages: Vec<Message> = (0..count)
                .map(|idx| Message {
                    id: None,
                    idx,
                    role: MessageRole::User,
                    author: None,
                    created_at: Some(1_700_000_000_500 + ordinal * 100 + idx),
                    content: format!("private corpus c{ordinal} message {idx} unique payload"),
                    extra_json: json!({}),
                    snippets: Vec::new(),
                })
                .collect();
            let conversation = Conversation {
                id: None,
                agent_slug: "codex".into(),
                workspace: None,
                external_id: Some(format!("gh622-preview-{ordinal}")),
                title: Some(format!("gh622 preview {ordinal}")),
                source_path: PathBuf::from(format!("/fixture/gh622-preview-{ordinal}.jsonl")),
                started_at: Some(1_700_000_000_000),
                ended_at: Some(1_700_000_001_000),
                approx_tokens: None,
                metadata_json: json!({}),
                messages,
                source_id: "local".into(),
                origin_host: None,
            };
            storage.insert_conversation_tree(agent, None, &conversation)?;
        }
    }
    let server = Server::start_with_max_batch(384, 64)?;
    let texts = |conversation: i64, count: i64| -> Vec<String> {
        (0..count)
            .map(|idx| format!("private corpus c{conversation} message {idx} unique payload"))
            .collect()
    };
    let sorted = |mut texts: Vec<String>| {
        texts.sort();
        texts
    };

    let first = success(run(gh622_backfill(
        &server,
        dir.path(),
        &db,
        "1",
        Some("1"),
        true,
    ))?)?;
    assert_eq!(first["status"], "checkpointed");
    assert_eq!(corpus(&server), texts(1, 1));

    let mut capped = gh622_backfill(&server, dir.path(), &db, "4", Some("1"), true);
    capped.env("CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT", "4");
    let capped = success(run(capped)?)?;
    assert_eq!(capped["status"], "checkpointed");
    assert_eq!(capped["embedded_docs"], 4);
    assert_eq!(capped["conversations_processed"], 3);
    assert_eq!(
        capped["last_offset"], 4,
        "the cursor is at the archive's end"
    );
    assert_eq!(
        sorted(corpus(&server)),
        sorted([texts(2, 2), texts(4, 2)].concat()),
        "the third conversation is over the cap and waits"
    );

    let preview = success(run(gh622_backfill(
        &server,
        dir.path(),
        &db,
        "4",
        None,
        true,
    ))?)?;
    assert_eq!(preview["status"], "dry_run");
    assert_eq!(preview["estimated_docs"], 10);
    assert_eq!(preview["resuming_checkpoint"], true);
    assert!(
        preview["first_batch"].is_null(),
        "the staged vectors, not the cursor, decide the next batch: {preview}"
    );
    assert_eq!(preview["staged_vectors"]["docs"], 5);
    assert_eq!(preview["staged_vectors"]["conversations"], 3);
    assert_eq!(preview["staged_vectors"]["total_conversations"], 4);
    assert_eq!(preview["staged_vectors"]["estimated_docs_left"], 5);
    let text = run(gh622_backfill(&server, dir.path(), &db, "4", None, false))?;
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("Staged vectors: 5 docs for 3 of 4 conversations; about 5 docs left"),
        "{text}"
    );
    assert!(!text.contains("First batch"), "{text}");
    assert!(server.take_inputs().is_empty(), "a preview embeds nothing");

    let last = success(run(gh622_backfill(
        &server,
        dir.path(),
        &db,
        "4",
        Some("10"),
        true,
    ))?)?;
    assert_eq!(last["status"], "published");
    assert_eq!(
        last["embedded_docs"],
        preview["staged_vectors"]["estimated_docs_left"]
    );
    assert_eq!(corpus(&server), texts(3, 5));
    Ok(())
}
