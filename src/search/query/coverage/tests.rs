use super::*;
use crate::franken_sync::compat::ConnectionExt;
use crate::franken_sync::params;
use crate::indexer::semantic::{SemanticBackfillStoragePlan, SemanticIndexer};
use crate::indexer::semantic_progress::SemanticProgressSink;
use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use crate::search::model_manager::load_hash_semantic_context_strict;
use crate::search::semantic_manifest::{SemanticCurrentPointerV1, SemanticManifest, TierKind};
use crate::storage::sqlite::FrankenStorage;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

type OpeningInterleave = Box<dyn FnMut(&Path, usize) -> Result<()>>;
type ArchiveOpenInterleave = Box<dyn FnMut(&Path) -> Result<()>>;

thread_local! {
    static OPENING_INTERLEAVE: RefCell<Option<OpeningInterleave>> = const { RefCell::new(None) };
    static ARCHIVE_OPEN_INTERLEAVE: RefCell<Option<ArchiveOpenInterleave>> = const { RefCell::new(None) };
}

struct ArchiveOpenInterleaveGuard;

impl ArchiveOpenInterleaveGuard {
    fn new(interleave: impl FnMut(&Path) -> Result<()> + 'static) -> Self {
        ARCHIVE_OPEN_INTERLEAVE.with_borrow_mut(|current| {
            assert!(
                current.is_none(),
                "archive opening interleave already installed"
            );
            *current = Some(Box::new(interleave));
        });
        Self
    }
}

impl Drop for ArchiveOpenInterleaveGuard {
    fn drop(&mut self) {
        ARCHIVE_OPEN_INTERLEAVE.with_borrow_mut(|current| *current = None);
    }
}

pub(super) fn after_canonical_archive_metadata(path: &Path) -> Result<()> {
    ARCHIVE_OPEN_INTERLEAVE.with_borrow_mut(|current| {
        current
            .as_mut()
            .map_or(Ok(()), |interleave| interleave(path))
    })
}

#[test]
fn canonical_archive_witness_keeps_same_file_writes_and_rejects_replacement() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("archive.db");
    std::fs::write(&path, b"original database")?;
    let witness = CanonicalDatabaseWitness {
        handle: CanonicalDatabaseWitness::open_handle(&path)?,
        path: path.clone(),
    };
    // Ordinary writes and checkpoints may alter contents and size without
    // changing the file owned by the hydration connection.
    std::fs::write(&path, b"updated database with additional pages")?;
    witness.verify()?;
    std::fs::rename(&path, root.path().join("retained-archive.db"))?;
    std::fs::write(&path, b"updated database with additional pages")?;
    assert!(
        witness
            .verify()
            .unwrap_err()
            .to_string()
            .contains("file changed since the hydration connection opened")
    );
    Ok(())
}

#[test]
fn canonical_archive_open_rejects_a_substituted_final_symlink() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("archive.db");
    let retained = root.path().join("retained-archive.db");
    std::fs::write(&path, b"original database")?;
    let interleave_retained = retained.clone();
    let guard = ArchiveOpenInterleaveGuard::new(move |path| {
        std::fs::rename(path, &interleave_retained)?;
        std::os::unix::fs::symlink(&interleave_retained, path)?;
        Ok(())
    });
    let error = CanonicalDatabaseWitness::open_handle(&path).unwrap_err();
    drop(guard);
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(|error| error.raw_os_error()),
        Some(libc::ELOOP),
        "{error:#}"
    );
    assert_eq!(std::fs::read(retained)?, b"original database");
    Ok(())
}

#[test]
fn canonical_archive_open_does_not_wait_for_a_substituted_fifo_writer() -> Result<()> {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let root = tempfile::tempdir()?;
    let (_, module) = module_path!()
        .split_once("::")
        .context("canonical archive test has no module prefix")?;
    let child_test = format!("{module}::canonical_archive_fifo_open_child");
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            &child_test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CASS_TEST_CANONICAL_ARCHIVE_FIFO_ROOT", root.path())
        .stdin(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                match outcome {
                    Err(error) => return Err(error.into()),
                    _ => bail!("canonical archive open waited for a substituted FIFO writer"),
                }
            }
        }
    };
    assert!(status.success(), "canonical archive FIFO child failed");
    assert_eq!(
        std::fs::read(root.path().join("fifo-open-completed"))?,
        b"regular-observed,fifo-refused,regular-retry"
    );
    Ok(())
}

#[test]
#[ignore = "subprocess helper for the bounded canonical archive FIFO-open regression"]
fn canonical_archive_fifo_open_child() -> Result<()> {
    let Ok(root) = dotenvy::var("CASS_TEST_CANONICAL_ARCHIVE_FIFO_ROOT") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let path = root.join("archive.db");
    let retained = root.join("retained-archive.db");
    std::fs::write(&path, b"original database")?;
    let interleave_retained = retained.clone();
    let guard = ArchiveOpenInterleaveGuard::new(move |path| {
        std::fs::rename(path, &interleave_retained)?;
        anyhow::ensure!(
            std::process::Command::new("mkfifo")
                .arg(path)
                .status()?
                .success(),
            "create substituted canonical archive FIFO"
        );
        Ok(())
    });
    let error = CanonicalDatabaseWitness::open_handle(&path).unwrap_err();
    drop(guard);
    assert!(
        error
            .to_string()
            .contains("descriptor must remain a regular non-symlink file"),
        "{error:#}"
    );
    std::fs::rename(&path, root.join("retained-substituted-fifo"))?;
    std::fs::rename(&retained, &path)?;
    let witness = CanonicalDatabaseWitness {
        handle: CanonicalDatabaseWitness::open_handle(&path)?,
        path,
    };
    witness.verify()?;
    std::fs::write(
        root.join("fifo-open-completed"),
        b"regular-observed,fifo-refused,regular-retry",
    )?;
    Ok(())
}

/// Interleave real filesystem mutations after the dedicated worker has opened
/// its database and before production verifies the opening seal. The thread-
/// local scope keeps concurrent tests from injecting races into other clients.
struct OpeningInterleaveGuard;

impl OpeningInterleaveGuard {
    fn new(interleave: impl FnMut(&Path, usize) -> Result<()> + 'static) -> Self {
        OPENING_INTERLEAVE.with_borrow_mut(|current| {
            assert!(current.is_none(), "opening interleave already installed");
            *current = Some(Box::new(interleave));
        });
        Self
    }
}

impl Drop for OpeningInterleaveGuard {
    fn drop(&mut self) {
        OPENING_INTERLEAVE.with_borrow_mut(|current| *current = None);
    }
}

pub(super) fn after_hydration_connection_open(path: &Path, attempt: usize) -> Result<()> {
    OPENING_INTERLEAVE.with_borrow_mut(|current| {
        current
            .as_mut()
            .map_or(Ok(()), |interleave| interleave(path, attempt))
    })
}

fn create_unrelated_archive_sibling(path: &Path, attempt: usize) -> Result<()> {
    let parent = path.parent().context("fixture archive parent")?;
    let before = std::fs::metadata(parent)?;
    std::fs::write(
        parent.join(format!("unrelated-opening-{attempt}")),
        b"unrelated sibling",
    )?;
    // Ensure detection even when directory timestamps have coarse resolution.
    std::fs::File::open(parent)?.set_times(
        std::fs::FileTimes::new().set_modified(before.modified()? + Duration::from_secs(2)),
    )?;
    Ok(())
}

struct Fixture {
    root: tempfile::TempDir,
    storage: FrankenStorage,
    agent: i64,
    conversations: Vec<(i64, Conversation)>,
}

fn message(index: i64, content: &str) -> Message {
    Message {
        id: None,
        idx: index,
        role: MessageRole::Agent,
        author: None,
        created_at: None,
        content: content.to_owned(),
        extra_json: serde_json::json!({}),
        snippets: Vec::new(),
    }
}

impl Fixture {
    fn new(contents: &[&str]) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&root.path().join("agent_search.db"))?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let mut fixture = Self {
            root,
            storage,
            agent,
            conversations: Vec::new(),
        };
        for (number, content) in contents.iter().enumerate() {
            fixture.insert(&format!("conversation-{number}"), content)?;
        }
        fixture.publish()?;
        Ok(fixture)
    }

    fn insert(&mut self, name: &str, content: &str) -> Result<i64> {
        let conversation = Conversation {
            id: None,
            agent_slug: "codex".into(),
            workspace: None,
            external_id: Some(name.to_owned()),
            title: Some(name.to_owned()),
            source_path: self.root.path().join(format!("{name}.jsonl")),
            started_at: None,
            ended_at: None,
            approx_tokens: None,
            metadata_json: serde_json::json!({}),
            messages: vec![message(0, content)],
            source_id: "local".into(),
            origin_host: None,
        };
        let outcome = self
            .storage
            .insert_conversation_tree(self.agent, None, &conversation)?;
        self.conversations
            .push((outcome.conversation_id, conversation));
        Ok(outcome.conversation_id)
    }

    fn publish(&self) -> Result<()> {
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::load_or_default(self.root.path())?;
        let outcome = indexer.run_backfill_from_storage_with_sink(
            &self.storage,
            self.root.path(),
            &mut manifest,
            SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(
                    &self.storage,
                )?,
                model_revision: "hash".into(),
                max_conversations: usize::MAX,
            },
            &SemanticProgressSink::disabled(),
        )?;
        assert!(outcome.published);
        assert!(manifest.coverage.contains_key(indexer.embedder_id()));
        Ok(())
    }

    fn attach_context(&self, client: &SearchClient) -> Result<()> {
        let path = self.root.path().join("agent_search.db");
        let setup = load_hash_semantic_context_strict(self.root.path(), &path);
        let context = setup
            .context
            .ok_or_else(|| anyhow!("{}", setup.availability.summary()))?;
        client.set_semantic_artifacts_context(
            context.embedder,
            context.artifacts,
            context.quality_artifact,
            context.filter_maps,
            context.roles,
        )
    }

    fn unattached_client(&self) -> Result<SearchClient> {
        SearchClient::open_semantic(
            &self.root.path().join("agent_search.db"),
            SearchClientOptions {
                enable_reload: false,
                enable_warm: false,
                strict_read_only: true,
            },
        )?
        .context("fixture archive is missing")
    }

    fn client(&self) -> Result<SearchClient> {
        let client = self.unattached_client()?;
        self.attach_context(&client)?;
        Ok(client)
    }

    fn copied_database(&mut self) -> Result<PathBuf> {
        self.storage
            .raw()
            .query("PRAGMA wal_checkpoint(TRUNCATE)")?;
        self.storage.close_without_checkpoint_in_place()?;
        let copied = self.root.path().join("copied-archive.db");
        std::fs::copy(self.root.path().join("agent_search.db"), &copied)?;
        Ok(copied)
    }
}

fn search(
    client: &SearchClient,
    limit: usize,
) -> Result<(Vec<SearchHit>, SemanticCoverageSnapshot)> {
    let (hits, stats, coverage) = client.search_semantic_with_tier_and_coverage(
        "retained semantic coverage",
        SearchFilters::default(),
        limit,
        0,
        FieldMask::new(true, true, true, true),
        false,
        SemanticTierMode::Single,
    )?;
    assert!(stats.is_none());
    Ok((
        hits,
        coverage.context("certified query omitted its coverage receipt")?,
    ))
}

#[test]
fn certified_semantic_retains_complete_generation_across_ingest_and_publication() -> Result<()> {
    let mut fixture = Fixture::new(&["retained semantic coverage first passage"])?;
    let old_client = fixture.client()?;
    let (initial, complete) = search(&old_client, 10)?;
    assert_eq!(initial.len(), 1);
    assert_eq!(complete.status, "complete");
    fixture.insert(
        "new-conversation",
        "new retained semantic coverage second passage",
    )?;
    let (old_hits, partial) = search(&old_client, 10)?;
    assert_eq!(old_hits.len(), 1);
    assert_eq!(partial.status, "partial");
    assert_eq!(partial.generation, complete.generation);
    assert!(partial.current_mutation_seq > complete.current_mutation_seq);
    fixture.publish()?;
    let (current, newer) = search(&fixture.client()?, 10)?;
    assert_eq!(current.len(), 2);
    assert_eq!(newer.status, "complete");
    assert_ne!(newer.generation, partial.generation);
    // A concurrent publisher cannot replace or relabel an already retained owner.
    let (retained, receipt) = search(&old_client, 10)?;
    assert_eq!(retained.len(), 1);
    assert_eq!(receipt.generation, partial.generation);
    assert_eq!(complete.status, "complete"); // Request-local receipt was not mutated.
    Ok(())
}

#[test]
fn certified_semantic_warm_client_allows_append_but_refuses_database_path_changes() -> Result<()> {
    let mut fixture = Fixture::new(&["retained semantic coverage owned archive"])?;
    let client = fixture.unattached_client()?;
    // Open the actual cached hydration connection through a lexical operation,
    // before any semantic context exists on this client.
    let lexical = client.browse_by_date(SearchFilters::default(), 10, 0, true, FieldMask::FULL)?;
    assert_eq!(lexical.len(), 1);
    fixture.attach_context(&client)?;
    let (_, complete) = search(&client, 10)?;
    assert_eq!(complete.status, "complete");
    fixture.insert("ordinary-append", "new unembedded canonical passage")?;
    let (hits, partial) = search(&client, 10)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(partial.status, "partial");
    assert_eq!(partial.generation, complete.generation);
    assert!(partial.current_mutation_seq > complete.current_mutation_seq);

    // The replacement has the same bytes and archive_id, so the SQL authority
    // check alone cannot reject continued use of the old open connection.
    let replacement = fixture.copied_database()?;
    let path = fixture.root.path().join("agent_search.db");
    let retained = fixture.root.path().join("retained-archive.db");
    std::fs::rename(&path, &retained)?;
    std::fs::rename(&replacement, &path)?;
    let changed = search(&client, 10).unwrap_err();
    assert!(
        changed
            .to_string()
            .contains("canonical archive file changed")
    );
    assert!(
        !same_file::is_same_file(&path, &retained)?,
        "replacement must have a different file identity"
    );
    // The failed request has evicted its owner. A separate request can open
    // this byte-identical incarnation and validate its certificate normally.
    assert_eq!(search(&client, 10)?.1.status, "partial");
    let replacement_retained = fixture.root.path().join("replacement-retained.db");
    std::fs::rename(&path, &replacement_retained)?;
    let missing = search(&client, 10).unwrap_err();
    assert!(matches!(
        missing.downcast_ref::<crate::search::privacy::PrivacyError>(),
        Some(crate::search::privacy::PrivacyError::SnapshotInvalidated { .. })
    ));

    std::os::unix::fs::symlink(&replacement_retained, &path)?;
    let alias = search(&client, 10).unwrap_err();
    assert!(matches!(
        alias.downcast_ref::<crate::search::privacy::PrivacyError>(),
        Some(crate::search::privacy::PrivacyError::SnapshotInvalidated { .. })
    ));
    Ok(())
}

#[test]
fn certified_semantic_attachment_cannot_rebind_an_existing_hydration_owner() -> Result<()> {
    let mut fixture = Fixture::new(&["retained semantic coverage prior lexical owner"])?;
    let client = fixture.unattached_client()?;
    let path = fixture.root.path().join("agent_search.db");
    let context = load_hash_semantic_context_strict(fixture.root.path(), &path)
        .context
        .context("fixture semantic context")?;
    assert_eq!(
        client
            .browse_by_date(SearchFilters::default(), 10, 0, true, FieldMask::FULL)?
            .len(),
        1
    );
    let replacement = fixture.copied_database()?;
    std::fs::rename(&path, fixture.root.path().join("prior-archive.db"))?;
    std::fs::rename(&replacement, &path)?;
    // Attaching an already admitted context after replacement must not transfer
    // the previous connection's witness to the new, byte-identical pathname.
    client.set_semantic_artifacts_context(
        context.embedder,
        context.artifacts,
        context.quality_artifact,
        context.filter_maps,
        context.roles,
    )?;
    let error = search(&client, 10).unwrap_err();
    assert!(error.to_string().contains("canonical archive file changed"));
    Ok(())
}

#[test]
fn certified_semantic_opening_seal_detects_ancestor_rename_restore_through_parent_symlink()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("target");
    let alias = root.path().join("alias");
    std::fs::create_dir(&target)?;
    std::os::unix::fs::symlink(&target, &alias)?;
    let path = alias.join("archive.db");
    std::fs::write(&path, b"database opening seal fixture")?;

    // A stable symlink in a parent path is supported. Only a final-component
    // database symlink is refused.
    CanonicalDatabaseOpening::capture(&path)?
        .finish()?
        .verify()?;
    let opening = CanonicalDatabaseOpening::capture(&path)?;
    let file_before = std::fs::metadata(&path)?;
    let target_before = std::fs::metadata(&target)?;
    let moved = root.path().join("moved-target");
    std::fs::rename(&target, &moved)?;
    // Make the directory's change deterministic even on filesystems whose
    // timestamp resolution can merge the two renames into one clock tick.
    std::fs::File::open(&moved)?.set_times(
        std::fs::FileTimes::new().set_modified(target_before.modified()? + Duration::from_secs(2)),
    )?;
    std::fs::rename(&moved, &target)?;
    crate::search::semantic_coverage::ensure_same_file_metadata(
        &file_before,
        &std::fs::metadata(&path)?,
    )?;
    let error = opening.finish().unwrap_err();
    assert!(error.to_string().contains("ancestor changed"));
    Ok(())
}

/// The opening seal watches every parent directory, so also the temporary
/// directory that all tests of the run create theirs in. A scenario that races
/// its own first attempt can lose the remaining two to them. Run it again for
/// that refusal and no other; a seal that never holds still fails.
fn outlast_neighbouring_tests(scenario: fn() -> Result<()>) -> Result<()> {
    for _ in 0..4 {
        match scenario() {
            Err(error)
                if format!("{error:#}")
                    .contains("ancestor changed during hydration connection opening") => {}
            outcome => return outcome,
        }
    }
    scenario()
}

#[test]
fn certified_semantic_opening_retries_transient_sibling_churn_before_first_query() -> Result<()> {
    outlast_neighbouring_tests(opening_retries_transient_sibling_churn)
}

fn opening_retries_transient_sibling_churn() -> Result<()> {
    for strict_read_only in [false, true] {
        let fixture = Fixture::new(&["retained semantic coverage transient opening race"])?;
        let mut client = fixture.client()?;
        client.strict_read_only = strict_read_only;
        let attempts = Rc::new(Cell::new(0));
        let observed = Rc::clone(&attempts);
        let interleave = OpeningInterleaveGuard::new(move |path, attempt| {
            observed.set(attempt);
            if attempt == 1 {
                create_unrelated_archive_sibling(path, attempt)?;
            }
            Ok(())
        });

        let (hits, receipt) = search(&client, 10)?;
        drop(interleave);
        assert_eq!(hits.len(), 1);
        assert_eq!(receipt.status, "complete");
        assert!(
            (2..=SEARCH_SQLITE_OPEN_WITNESS_ATTEMPTS).contains(&attempts.get()),
            "the raced connection must be retried before the first certified query"
        );
        assert_eq!(search(&client, 10)?.1.generation, receipt.generation);
    }
    Ok(())
}

#[test]
fn certified_semantic_forget_during_hydration_discards_the_entire_page() -> Result<()> {
    use crate::search::privacy::PrivacyError;
    use crate::storage::sqlite::ForgetConversationsFilter;
    let fixture = Fixture::new(&[
        "retained semantic coverage private forgotten passage",
        "retained semantic coverage surviving passage",
    ])?;
    assert_eq!(search(&fixture.client()?, 10)?.0.len(), 2);
    let client = fixture.client()?;
    let source = fixture.conversations[0]
        .1
        .source_path
        .to_str()
        .context("fixture source")?
        .to_owned();
    let deleted = Rc::new(Cell::new(false));
    let observed = Rc::clone(&deleted);
    let interleave = OpeningInterleaveGuard::new(move |path, _| {
        if observed.get() {
            return Ok(());
        }
        // Production has already embedded the query and found its candidates.
        // Delete while the canonical hydration owner opens, after inference's
        // own final fence check but before any page can be released.
        let storage = FrankenStorage::open(path)?;
        let report = storage.forget_conversations(
            &ForgetConversationsFilter {
                source_paths: std::slice::from_ref(&source),
                ..Default::default()
            },
            false,
        )?;
        assert_eq!(report.conversations_deleted, 1);
        assert!(storage.forget_derived_rebuild_pending()?);
        observed.set(true);
        Ok(())
    });
    let error = search(&client, 10).unwrap_err();
    drop(interleave);
    assert!(deleted.get(), "real canonical deletion must have run");
    assert!(
        matches!(
            error.downcast_ref::<PrivacyError>(),
            Some(PrivacyError::RepairPending { .. })
        ),
        "the final fence must win over both a surviving page and hydration errors: {error:#}"
    );
    Ok(())
}

#[test]
fn certified_semantic_opening_zero_budget_never_retries_or_certifies_a_raced_owner() -> Result<()> {
    let fixture = Fixture::new(&["retained semantic coverage opening timeout"])?;
    let attempts = Rc::new(Cell::new(0));
    let observed = Rc::clone(&attempts);
    let interleave = OpeningInterleaveGuard::new(move |path, attempt| {
        observed.set(attempt);
        create_unrelated_archive_sibling(path, attempt)
    });
    let mut connection = open_search_hydration_sqlite(
        &fixture.root.path().join("agent_search.db"),
        Duration::ZERO,
        true,
    )?;
    drop(interleave);
    assert_eq!(attempts.get(), 1);
    let error = connection.verify_canonical_archive().unwrap_err();
    assert!(error.to_string().contains("opening timeout exhausted"));
    assert!(error.to_string().contains("ancestor changed"));
    // Budget exhaustion keeps the already-open lexical reader usable while
    // refusing to certify it; no fresh witness is attached afterward.
    let rows = connection.query_sync("SELECT COUNT(*) FROM messages")?;
    assert_eq!(rows[0].get_typed::<i64>(0)?, 1);
    connection
        .close_without_checkpoint_sync()
        .map_err(|error| anyhow!("closing fixture hydration owner: {error}"))?;
    Ok(())
}

#[test]
fn certified_semantic_opening_retry_hydrates_the_replacement_from_a_new_owner() -> Result<()> {
    outlast_neighbouring_tests(opening_retry_hydrates_the_replacement)
}

fn opening_retry_hydrates_the_replacement() -> Result<()> {
    let mut fixture = Fixture::new(&["retained semantic coverage original opening owner"])?;
    let client = fixture.client()?;
    let replacement = fixture.copied_database()?;
    {
        let storage = FrankenStorage::open(&replacement)?;
        storage.raw().execute_compat(
            "UPDATE messages SET content = ?1",
            params!["replacement body without the original certified identity"],
        )?;
        storage.raw().query("PRAGMA wal_checkpoint(TRUNCATE)")?;
        storage.close_without_checkpoint()?;
    }
    let retained = fixture.root.path().join("opening-owner-retained.db");
    let attempts = Rc::new(Cell::new(0));
    let observed = Rc::clone(&attempts);
    let interleave = OpeningInterleaveGuard::new(move |path, attempt| {
        observed.set(attempt);
        if attempt == 1 {
            std::fs::rename(path, &retained)?;
            std::fs::rename(&replacement, path)?;
            assert!(!same_file::is_same_file(path, &retained)?);
        }
        Ok(())
    });

    let (hits, receipt) = search(&client, 10)?;
    drop(interleave);
    assert!(
        (2..=SEARCH_SQLITE_OPEN_WITNESS_ATTEMPTS).contains(&attempts.get()),
        "the connection opened before replacement must be discarded"
    );
    // Merely attaching a new pathname witness to the original worker would
    // expose the original body's certified score and fail this assertion.
    assert!(hits.is_empty());
    assert_eq!(receipt.status, "partial");
    assert_eq!(receipt.stale_reason, Some("candidate_identity_changed"));
    assert_eq!(receipt.excluded_candidates, 1);
    assert!(search(&client, 10)?.0.is_empty());
    Ok(())
}

#[test]
fn certified_semantic_retries_with_a_new_owner_after_an_unavailable_opening_seal() -> Result<()> {
    let mut fixture = Fixture::new(&["retained semantic coverage opening recovery"])?;
    let client = fixture.client()?;
    let attempts = Rc::new(Cell::new(0));
    let observed = Rc::clone(&attempts);
    let interleave = OpeningInterleaveGuard::new(move |path, attempt| {
        observed.set(attempt);
        create_unrelated_archive_sibling(path, attempt)
    });
    // Ordinary lexical hydration remains available, but every actual opening
    // seal races. Exhaustion must retain an uncertified owner and its cause.
    let lexical = client.browse_by_date(SearchFilters::default(), 10, 0, true, FieldMask::FULL)?;
    drop(interleave);
    assert_eq!(lexical.len(), 1);
    assert_eq!(attempts.get(), SEARCH_SQLITE_OPEN_WITNESS_ATTEMPTS);
    assert!(
        client
            .sqlite_guard()?
            .as_ref()
            .context("fixture hydration owner")?
            .archive_witness
            .is_err()
    );
    fixture.insert("recovery-append", "new unembedded recovery passage")?;
    let rejected = search(&client, 10).unwrap_err();
    assert!(rejected.to_string().contains("retry the search"));
    assert!(rejected.to_string().contains("ancestor changed"));
    assert!(rejected.to_string().contains("after 3 attempts"));
    assert!(
        client
            .sqlite
            .lock()
            .map_err(|_| anyhow!("fixture sqlite lock poisoned"))?
            .is_none(),
        "a failed opening seal must evict its actual cached owner"
    );
    let (hits, partial) = search(&client, 10)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(partial.status, "partial");
    assert!(partial.current_mutation_seq > partial.published_mutation_seq);
    assert_eq!(search(&client, 10)?.1.generation, partial.generation);
    Ok(())
}

#[test]
fn certified_semantic_concurrent_ingestion_keeps_request_payloads_and_receipts_coherent()
-> Result<()> {
    let fixture = Fixture::new(&["retained semantic coverage original concurrent passage"])?;
    let client = fixture.client()?;
    let original = fixture.conversations[0].0;
    let archive = fixture.root.path().join("agent_search.db");
    let mut conversation = fixture.conversations[0].1.clone();
    let agent = fixture.agent;
    let start = Arc::new(std::sync::Barrier::new(2));
    let writer_start = Arc::clone(&start);
    let writer = std::thread::spawn(move || -> Result<()> {
        writer_start.wait();
        let storage = FrankenStorage::open(&archive)?;
        for index in 1..=4 {
            conversation
                .messages
                .push(message(index, "new unembedded concurrent passage"));
            storage.insert_conversation_tree(agent, None, &conversation)?;
        }
        Ok(())
    });
    start.wait();
    let mut receipts = Vec::new();
    for _ in 0..4 {
        let (hits, receipt) = search(&client, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].conversation_id, Some(original));
        assert!(hits[0].content.contains("original concurrent"));
        assert!(receipt.current_mutation_seq >= receipt.published_mutation_seq);
        receipts.push(receipt);
    }
    writer
        .join()
        .map_err(|_| anyhow!("ingestion thread panicked"))??;
    let (hits, partial) = search(&client, 10)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(partial.status, "partial");
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt.generation == partial.generation)
    );
    Ok(())
}

#[test]
fn certified_semantic_raw_parent_changes_followed_by_ingest_cannot_rebind_old_scores() -> Result<()>
{
    for statement in [
        "UPDATE conversations SET source_path = 'reidentified.jsonl' WHERE id = ?1",
        "UPDATE conversations SET external_id = 'reidentified' WHERE id = ?1",
        "UPDATE conversations SET title = 'new canonical title' WHERE id = ?1",
        "UPDATE conversations SET started_at = 0 WHERE id = ?1",
        "UPDATE messages SET created_at = 0 WHERE conversation_id = ?1",
        "UPDATE messages SET conversation_id = 2, idx = 4 WHERE conversation_id = ?1",
    ] {
        let mut fixture = Fixture::new(&[
            "retained semantic coverage affected passage",
            "retained semantic coverage unaffected passage",
        ])?;
        let affected = fixture.conversations[0].0;
        let client = fixture.client()?;
        fixture
            .storage
            .raw()
            .execute_compat(statement, params![affected])?;
        fixture.insert("tracked-append", "later tracked append semantic coverage")?;
        let (hits, coverage) = search(&client, 10)?;
        assert_eq!(hits.len(), 1, "{statement}");
        assert_eq!(hits[0].conversation_id, Some(fixture.conversations[1].0));
        assert!(hits[0].content.contains("unaffected"));
        assert_eq!(coverage.status, "partial");
        assert_eq!(coverage.excluded_candidates, 1);
    }
    Ok(())
}

#[test]
fn certified_semantic_changed_content_and_deleted_messages_are_excluded_and_refilled() -> Result<()>
{
    let fixture = Fixture::new(&[
        "retained semantic coverage matching first passage",
        "retained semantic coverage matching second passage",
        "retained semantic coverage surviving third passage",
    ])?;
    let client = fixture.client()?;
    fixture.storage.raw().execute_compat(
        "UPDATE messages SET content = 'replaced unrelated canonical body' WHERE conversation_id = ?1",
        params![fixture.conversations[0].0],
    )?;
    // Simulate an uncoordinated canonical deletion to isolate missing-row
    // exclusion and refill. A real forget deliberately fences every reader
    // until derived repair finishes and is covered separately below.
    assert_eq!(
        fixture.storage.raw().execute_compat(
            "DELETE FROM messages WHERE conversation_id = ?1",
            params![fixture.conversations[1].0],
        )?,
        1
    );
    let (hits, coverage) = search(&client, 1)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, Some(fixture.conversations[2].0));
    assert!(hits[0].content.contains("surviving"));
    assert_eq!(coverage.status, "partial");
    assert!(!coverage.candidate_window_limited);
    Ok(())
}

#[test]
fn certified_semantic_pending_forget_fences_retained_readers() -> Result<()> {
    let fixture = Fixture::new(&[
        "retained semantic coverage forgotten passage",
        "retained semantic coverage surviving passage",
    ])?;
    let client = fixture.client()?;
    assert_eq!(search(&client, 10)?.0.len(), 2);
    let forgotten = fixture.storage.forget_conversations_by_source_glob(
        fixture.conversations[0]
            .1
            .source_path
            .to_str()
            .context("fixture path")?,
        false,
    )?;
    assert_eq!(forgotten.conversations_deleted, 1);
    assert!(fixture.storage.forget_derived_rebuild_pending()?);
    let error = search(&client, 10)
        .expect_err("a pending forget must refuse the retained native semantic reader");
    assert_eq!(
        error
            .downcast_ref::<crate::search::privacy::PrivacyError>()
            .context("native semantic search omitted the typed privacy refusal")?
            .kind(),
        "forget-repair-pending"
    );
    assert!(fixture.storage.forget_derived_rebuild_pending()?);
    Ok(())
}

#[test]
fn certified_semantic_row_id_reuse_never_transfers_a_vector_to_another_conversation() -> Result<()>
{
    let mut fixture = Fixture::new(&[
        "retained semantic coverage stable first message",
        "retained semantic coverage identical reused message",
    ])?;
    let client = fixture.client()?;
    let deleted = fixture.storage.fetch_messages(fixture.conversations[1].0)?[0]
        .id
        .context("fixture deleted message id")?;
    // Mutate canonical rows directly so the privacy fence from coordinated
    // forget cannot mask this independent identity-reuse check.
    assert_eq!(
        fixture.storage.raw().execute_compat(
            "DELETE FROM messages WHERE conversation_id = ?1",
            params![fixture.conversations[1].0],
        )?,
        1
    );
    let replacement = fixture.insert(
        "replacement-parent",
        "retained semantic coverage identical reused message",
    )?;
    let allocated = fixture.storage.fetch_messages(replacement)?[0]
        .id
        .context("fixture replacement message id")?;
    // Exercise adversarial ID reuse explicitly; ordinary inserts need not reuse
    // deleted IDs. Keep the replacement's distinct parent and identical body.
    let updated = fixture.storage.raw().execute_compat(
        "UPDATE messages SET id = ?1 WHERE id = ?2 AND conversation_id = ?3",
        params![deleted, allocated, replacement],
    )?;
    assert_eq!(updated, 1, "reuse must update the replacement's actual row");
    let replacement_id = fixture.storage.fetch_messages(replacement)?[0].id;
    assert_eq!(
        replacement_id,
        Some(deleted),
        "fixture must exercise numeric ID reuse"
    );
    let (hits, coverage) = search(&client, 10)?;
    assert!(
        hits.iter()
            .all(|hit| hit.conversation_id != Some(replacement))
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(coverage.excluded_candidates, 1);
    Ok(())
}

#[test]
fn certified_semantic_current_pointer_transition_is_refused_by_warm_and_cold_loaders() -> Result<()>
{
    let fixture = Fixture::new(&["retained semantic coverage pointer transition"])?;
    let client = fixture.client()?;
    assert_eq!(search(&client, 1)?.0.len(), 1);
    let pointer = SemanticCurrentPointerV1::path(fixture.root.path());
    std::fs::create_dir_all(pointer.parent().context("pointer parent")?)?;
    std::fs::write(pointer, b"{}")?;
    assert!(
        search(&client, 1)
            .unwrap_err()
            .to_string()
            .contains("owner_backed_reader_required")
    );
    assert!(fixture.client().is_err());
    Ok(())
}

#[test]
fn certified_semantic_passage_winner_retains_its_full_identity() {
    let identity = SemanticDocId {
        message_id: 4,
        chunk_idx: 3,
        agent_id: 2,
        workspace_id: 1,
        source_id: 3,
        role: 1,
        created_at_ms: 9,
        content_hash: Some([7; 32]),
    };
    let mut weaker = identity;
    weaker.chunk_idx = 0;
    weaker.content_hash = Some([1; 32]);
    let mut winners = HashMap::new();
    for (parsed, score) in [(weaker, 0.2), (identity, 0.9)] {
        SearchClient::record_fs_semantic_hit(
            &mut winners,
            &FsVectorHit {
                index: 0,
                score,
                doc_id: parsed.to_doc_id_string().into(),
            },
        );
    }
    assert_eq!(winners[&4].identity, Some(identity));
    assert_eq!(winners[&4].chunk_idx, 3);
}

#[test]
fn certified_semantic_raw_role_change_uses_the_producers_canonical_normalization() -> Result<()> {
    let fixture = Fixture::new(&["retained semantic coverage role identity"])?;
    fixture
        .storage
        .raw()
        .execute("UPDATE messages SET role = 'user'")?;
    fixture.publish()?;
    let client = fixture.client()?;
    assert_eq!(search(&client, 10)?.0.len(), 1);
    fixture
        .storage
        .raw()
        .execute("UPDATE messages SET role = ' Assistant '")?;
    let (hits, receipt) = search(&client, 10)?;
    assert!(hits.is_empty());
    assert_eq!(receipt.excluded_candidates, 1);
    assert_eq!(receipt.status, "partial");
    Ok(())
}

fn receipt() -> SemanticCoverageSnapshot {
    SemanticCoverageSnapshot {
        status: "partial",
        generation: "fixture-generation".into(),
        published_at_ms: 1,
        published_mutation_seq: 1,
        current_mutation_seq: 2,
        published_max_message_id: 1,
        current_max_message_id: 2,
        indexed_passages: 1,
        excluded_candidates: 0,
        candidate_window_limited: false,
        stale_reason: Some("archive_changed_since_publication"),
    }
}

fn hit() -> SearchHit {
    SearchHit {
        title: "retained title".into(),
        snippet: "retained snippet".into(),
        content: "retained semantic coverage payload".into(),
        content_hash: 42,
        score: 1.0,
        source_path: "/retained/session.jsonl".into(),
        agent: "codex".into(),
        workspace: "/retained/workspace".into(),
        workspace_original: None,
        created_at: Some(1),
        line_number: Some(1),
        match_type: MatchType::Exact,
        source_id: "local".into(),
        origin_kind: "local".into(),
        origin_host: None,
        conversation_id: Some(1),
    }
}

fn assert_payload(actual: &SearchHit, expected: &SearchHit) {
    assert_eq!(actual.content_hash, expected.content_hash);
    let mut actual = serde_json::to_value(actual).unwrap();
    let mut expected = serde_json::to_value(expected).unwrap();
    actual.as_object_mut().unwrap().remove("score");
    expected.as_object_mut().unwrap().remove("score");
    assert_eq!(actual, expected);
    assert_eq!(actual["content"], expected["content"]);
}

#[test]
fn certified_rrf_exact_key_preserves_semantic_payload_despite_lexical_metadata_drift() {
    let semantic = hit();
    let mut lexical = semantic.clone();
    lexical.title = "later title".into();
    lexical.workspace = "/later/workspace".into();
    lexical.agent = "later-agent".into();
    lexical.snippet = "later snippet".into();
    assert_eq!(search_hit_doc_id(&lexical), search_hit_doc_id(&semantic));
    let fused = rrf_fuse_hits_with_coverage(
        &[lexical.clone()],
        std::slice::from_ref(&semantic),
        "retained",
        10,
        0,
        Some(&receipt()),
    );
    assert_eq!(fused.len(), 1);
    assert_payload(&fused[0], &semantic);
    assert_payload(
        &rrf_fuse_hits(&[lexical.clone()], &[semantic], "retained", 10, 0)[0],
        &lexical,
    );
}

#[test]
fn certified_rrf_compatibility_dedup_never_fills_semantic_identity_from_lexical() {
    for semantic_has_id in [true, false] {
        let mut semantic = hit();
        let mut lexical = semantic.clone();
        if semantic_has_id {
            lexical.conversation_id = None;
        } else {
            semantic.conversation_id = None;
        }
        lexical.workspace = "/different/workspace".into();
        assert_ne!(search_hit_doc_id(&lexical), search_hit_doc_id(&semantic));
        let fused = rrf_fuse_hits_with_coverage(
            &[lexical],
            &[semantic.clone()],
            "retained",
            10,
            0,
            Some(&receipt()),
        );
        assert_eq!(fused.len(), 1);
        assert_payload(&fused[0], &semantic);
    }
}

#[test]
fn certified_rrf_keeps_distinct_canonical_identities_and_content_separate() {
    let semantic = hit();
    for change_identity in [true, false] {
        let mut lexical = semantic.clone();
        if change_identity {
            lexical.conversation_id = Some(2);
        } else {
            lexical.content_hash += 1;
            lexical.content = "different canonical body".into();
        }
        let fused = rrf_fuse_hits_with_coverage(
            &[lexical],
            std::slice::from_ref(&semantic),
            "retained",
            10,
            0,
            Some(&receipt()),
        );
        assert_eq!(fused.len(), 2);
        assert!(
            fused
                .iter()
                .any(|hit| hit.content_hash == semantic.content_hash
                    && hit.conversation_id == semantic.conversation_id)
        );
    }
}

#[test]
fn certified_rrf_preserves_shaped_empty_fields_and_deterministic_semantic_duplicate() {
    let lexical = hit();
    let mut semantic = lexical.clone();
    semantic.title.clear();
    semantic.content.clear();
    semantic.snippet = "certified preview".into();
    let mut repeated = semantic.clone();
    repeated.snippet = "last certified preview".into();
    let fused = rrf_fuse_hits_with_coverage(
        &[lexical],
        &[semantic, repeated.clone()],
        "retained",
        10,
        0,
        Some(&receipt()),
    );
    assert_eq!(fused.len(), 1);
    assert_payload(&fused[0], &repeated);
}
