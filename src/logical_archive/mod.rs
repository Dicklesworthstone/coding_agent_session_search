//! Explicit logical-archive commands. Kept outside the ordinary search startup
//! path. Only explicit import flags opt into canonical-only lexical rebuilding
//! or the reviewed v20/v21/v22/v23 -> v24 schema migrations; export and verification never do so.

mod codec;
#[cfg(test)]
#[path = "conversation_extract_cli_tests.rs"]
mod conversation_cli_tests;
mod conversation_extract;
mod export;
mod extract;
mod import;
mod migrate;
mod query;
mod reimport;

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};
use coding_agent_search::franken_sync::FrankenError;
use coding_agent_search::indexer::IndexRunBusy;
use coding_agent_search::search::archive_rebuild::ArchiveIndexPlan;

#[derive(Parser)]
#[command(name = "cass", disable_version_flag = true)]
struct Cli {
    /// Existing canonical archive. Export never creates or repairs this file.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// Explicit canonical archive directory (also accepts CASS_DATA_DIR).
    #[arg(long, global = true, env = "CASS_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Receipts are JSON regardless of this compatibility flag.
    #[arg(long, global = true, visible_alias = "robot")]
    json: bool,
    #[command(subcommand)]
    command: Root,
}

#[derive(Subcommand)]
enum Root {
    /// Export, verify or restore a bounded, versioned logical canonical archive.
    Archive {
        #[command(subcommand)]
        command: Operation,
    },
}

#[derive(Subcommand)]
enum Operation {
    /// Stream a read-only snapshot to a NEW private JSONL file.
    Export {
        #[arg(long)]
        output: PathBuf,
        /// Stable source archive identity; reuse it for subsequent snapshots.
        /// It is supplied explicitly, never inferred from a filesystem path.
        #[arg(long)]
        archive_id: String,
        /// Acknowledge that full session bodies and metadata are exported.
        #[arg(long)]
        include_private: bool,
        /// Wire version: 3 preserves allocation history and supports large rows.
        /// Legacy 1/2 omit allocation history; 1 also limits rows to 8 MiB.
        #[arg(long, default_value_t = codec::SEQUENCE_VERSION, value_parser = clap::value_parser!(u32).range(1..=3))]
        format_version: u32,
    },
    /// Verify framing, identities, counts and digest without opening a database.
    Verify { input: PathBuf },
    /// Search verified backup message bodies without restoring a DB or index.
    Search {
        input: PathBuf,
        /// Case-sensitive literal substring, not indexed query syntax.
        #[arg(long)]
        contains: String,
        /// Maximum retained matches (1..100); the entire backup is verified.
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Restrict matching to this exact positive canonical conversation ID.
        #[arg(long)]
        conversation_id: Option<i64>,
        /// Continue with next_cursor from the same backup and query/filter.
        #[arg(long)]
        cursor: Option<String>,
        /// Acknowledge that result excerpts contain private session content.
        #[arg(long)]
        include_private: bool,
    },
    /// Read complete bounded message bodies directly from a verified backup.
    View {
        input: PathBuf,
        /// Exact canonical message ID from archive search, not a physical line.
        #[arg(long)]
        message_id: i64,
        /// Bind the selected ID to the content_sha256 returned by search/verify.
        #[arg(long)]
        content_sha256: String,
        /// Actual messages on each side (0..20); complete bodies must fit 64 KiB.
        #[arg(long, short = 'C', default_value_t = 2)]
        context: usize,
        /// Acknowledge that complete private session text will be displayed.
        #[arg(long)]
        include_private: bool,
    },
    /// Extract one complete message field to a NEW private file, without a DB restore.
    Extract {
        input: PathBuf,
        /// Exact canonical message ID from archive search, not a physical line.
        #[arg(long)]
        message_id: i64,
        /// Require the exact backup content digest returned by search or verify.
        #[arg(long)]
        content_sha256: String,
        /// Stored field: text is exact UTF-8; extra-bin is decoded raw BLOB bytes.
        #[arg(long, value_enum, default_value = "content")]
        field: extract::Field,
        /// New file only. Parent must exist; existing files are never replaced.
        #[arg(long)]
        output: PathBuf,
        /// Acknowledge that the file contains complete private session content.
        #[arg(long)]
        include_private: bool,
    },
    /// Recover a complete conversation and all message fields without restoring a DB.
    ExtractConversation {
        input: PathBuf,
        /// Positive conversation ID from archive search, scoped to the exact digest.
        #[arg(long)]
        conversation_id: i64,
        /// Require the exact backup content digest returned by search or verify.
        #[arg(long)]
        content_sha256: String,
        /// New private typed JSONL transcript; not a full archive import input.
        #[arg(long)]
        output: PathBuf,
        /// Acknowledge that all private message bodies and metadata are copied.
        #[arg(long)]
        include_private: bool,
    },
    /// Restore canonical rows into a NEW database; never replace an archive.
    Import {
        input: PathBuf,
        /// New database file, not a data directory or an existing live archive.
        #[arg(long)]
        output: PathBuf,
        /// Require this exact source identity before creating a restore candidate.
        #[arg(long)]
        archive_id: String,
        /// Acknowledge that full private session bodies will be restored.
        #[arg(long)]
        include_private: bool,
        /// Accept an existing destination only after a read-only full-digest or
        /// reviewed migration-projection match. This never grants overwrite permission.
        #[arg(long)]
        if_identical: bool,
        /// Permit only reviewed storage-schema v20, v21, v22 or v23 -> v24 migrations.
        /// Canonical table/column/primary-key descriptors must match the current
        /// ones, apart from tables added after the archived schema, which start
        /// empty. Existing source and session tombstones are preserved.
        #[arg(long)]
        allow_compatible_schema: bool,
        /// Rebuild lexical search from the restored DB, without scanning providers.
        /// Output must be <existing-data-directory>/agent_search.db, and input
        /// must be outside that directory. The DB is retained if indexing fails.
        #[arg(long)]
        rebuild_index: bool,
    },
}

/// A malformed or unacknowledged `cass archive` request (exit 2). Every other
/// failure used to be reported as this class too, which told automation not
/// to retry a transient I/O error and made a corrupt archive look like a typo.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ArchiveUsageError(String);

/// The archive stream itself failed verification (exit 5): framing, identity,
/// count or digest checks, as opposed to reading the file.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ArchiveIntegrityError(String);

/// Another archive command held the destination lock past its wait (exit 7).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ArchiveBusyError(String);

pub fn failure_hint(error: &anyhow::Error) -> Option<String> {
    error
        .downcast_ref::<migrate::ExactSchemaMismatch>()
        .map(migrate::ExactSchemaMismatch::hint)
}

/// An integrity failure detected while decoding, with no underlying cause.
fn integrity(message: impl std::fmt::Display) -> anyhow::Error {
    ArchiveIntegrityError(message.to_string()).into()
}

/// Tag a decode failure as an integrity failure unless it was I/O, which keeps
/// its own class. Only reader-side decoding may use this: the same validator
/// also checks records being encoded, where a failure is not corruption.
fn integrity_unless_io(error: anyhow::Error) -> anyhow::Error {
    if error.chain().any(|cause| cause.is::<std::io::Error>()) {
        error
    } else {
        // Outermost message only, as before: inner decode causes can quote
        // archive values, and stderr must not echo private content.
        ArchiveIntegrityError(error.to_string()).into()
    }
}

fn require_private_acknowledgement(include_private: bool, message: &str) -> Result<()> {
    if include_private {
        Ok(())
    } else {
        Err(ArchiveUsageError(message.to_owned()).into())
    }
}

/// Engine payloads can contain SQL, filesystem paths or private cell values.
/// Report only structural error codes and numeric I/O coordinates, retaining
/// the typed cause so automation can still distinguish busy and I/O failures.
fn database_failure_message(context: impl std::fmt::Display, error: &FrankenError) -> String {
    let detail = match error {
        FrankenError::Io(error) => match error.raw_os_error() {
            Some(code) => format!("; I/O {:?} (OS error {code})", error.kind()),
            None => format!("; I/O {:?}", error.kind()),
        },
        FrankenError::IoRead { page } => format!("; cannot read database page {page}"),
        FrankenError::IoWrite { page } => format!("; cannot write database page {page}"),
        FrankenError::ShortRead { expected, actual } => {
            format!("; short read: expected {expected} bytes, received {actual}")
        }
        FrankenError::NoSuchTable { .. } => "; missing table".to_owned(),
        FrankenError::NoSuchColumn { .. } => "; missing column".to_owned(),
        FrankenError::QueryReturnedNoRows => "; required row missing".to_owned(),
        FrankenError::QueryReturnedMultipleRows => "; expected a single row".to_owned(),
        FrankenError::SnapshotTooOld { .. } => {
            "; source snapshot is too old; retry the archive command for a fresh snapshot".to_owned()
        }
        FrankenError::WriteConflict { page, .. } => {
            format!("; database write conflict on page {page}")
        }
        FrankenError::SerializationFailure { page } => {
            format!("; database page {page} changed after the transaction snapshot")
        }
        FrankenError::LockFailed { .. } => "; database lock operation failed".to_owned(),
        FrankenError::CheckpointFailed { .. } => "; database checkpoint failed".to_owned(),
        FrankenError::MultiProcessContractViolation { .. } => {
            "; multi-process consistency could not be established; inspect the database before retrying".to_owned()
        }
        FrankenError::WalCorrupt { .. } => "; corrupt WAL".to_owned(),
        _ => String::new(),
    };
    format!(
        "{context}: FrankenSQLite {:?} (code {}){detail}",
        error.error_code(),
        error.extended_error_code(),
    )
}

fn database_failure(context: impl std::fmt::Display, error: FrankenError) -> anyhow::Error {
    let message = database_failure_message(context, &error);
    anyhow::Error::new(error).context(message)
}

/// Exit code, kebab-case error kind and retryability for a failed archive
/// command: usage 2, integrity 5, busy 7, I/O 14 (retryable, like every other
/// cass `io` kind), anything else 9. Classification is by error type, never by
/// message text, so a path that happens to contain "usage" stays I/O. Busy
/// covers destination/source locks and transaction conflicts. Retry the whole
/// command to obtain a fresh consistent snapshot; never resume an emitted
/// prefix with a different generation. An ambiguous multi-process contract
/// refusal stays nonretryable because it can represent damaged shared state.
pub fn classify_failure(error: &anyhow::Error) -> (i32, &'static str, bool) {
    let has = |matches: fn(&(dyn std::error::Error + 'static)) -> bool| error.chain().any(matches);
    if has(|cause| cause.is::<ArchiveUsageError>()) {
        return (2, "logical-archive-usage", false);
    }
    if has(|cause| {
        cause.is::<ArchiveBusyError>()
            || cause.is::<IndexRunBusy>()
            || cause.downcast_ref::<FrankenError>().is_some_and(|error| {
                matches!(
                    error,
                    FrankenError::Busy
                        | FrankenError::BusyRecovery
                        | FrankenError::BusySnapshot { .. }
                        | FrankenError::DatabaseLocked { .. }
                        | FrankenError::SnapshotTooOld { .. }
                        | FrankenError::WriteConflict { .. }
                        | FrankenError::SerializationFailure { .. }
                        | FrankenError::LockFailed { .. }
                )
            })
    }) {
        return (7, "logical-archive-busy", true);
    }
    if has(|cause| {
        cause.is::<std::io::Error>()
            || cause.downcast_ref::<FrankenError>().is_some_and(|error| {
                matches!(
                    error,
                    FrankenError::Io(_)
                        | FrankenError::IoRead { .. }
                        | FrankenError::IoWrite { .. }
                        | FrankenError::ShortRead { .. }
                        | FrankenError::CheckpointFailed { .. }
                )
            })
    }) {
        return (14, "logical-archive-io", true);
    }
    if has(|cause| cause.is::<ArchiveIntegrityError>()) {
        return (5, "logical-archive-integrity", false);
    }
    (9, "logical-archive-error", false)
}

/// Keep the canonical-restore receipt and retry instructions in the visible
/// message without flattening the indexing cause. Index workers and engine
/// errors may contain private text, so summarize only recognized typed causes.
fn index_rebuild_failure(
    error: anyhow::Error,
    database: &Path,
    created: bool,
    retry_flags: &str,
) -> anyhow::Error {
    let detail = if error
        .chain()
        .any(|cause| cause.is::<IndexRunBusy>() || cause.is::<ArchiveBusyError>())
    {
        "lexical rebuild failed: maintenance or database lock contention".to_owned()
    } else if let Some(cause) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<FrankenError>())
    {
        database_failure_message("lexical rebuild failed", cause)
    } else if let Some(cause) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
    {
        match cause.raw_os_error() {
            Some(code) => format!(
                "lexical rebuild failed: I/O {:?} (OS error {code})",
                cause.kind()
            ),
            None => format!("lexical rebuild failed: I/O {:?}", cause.kind()),
        }
    } else {
        "lexical rebuild failed during index recovery admission or publication".to_owned()
    };
    error.context(format!(
        "canonical archive was {} and is retained at {}; {detail}; retry the same import with {retry_flags}",
        if created { "created" } else { "verified unchanged" },
        database.display(),
    ))
}

/// The `archive` subcommand tree, for the main CLI's help and command
/// schemas. This parser's root-level globals (`--db`, `--data-dir`, `--json`)
/// are copied onto the subcommand unbuilt. Building this root first instead
/// adds clap's own `help` subcommand (a duplicate under the main CLI) and
/// freezes the subtree, so the main CLI's propagated `--robot-format` stays
/// unbuilt and `cass help archive` panics inside clap.
pub fn clap_commands() -> Vec<clap::Command> {
    use clap::CommandFactory;
    let root = Cli::command();
    let globals: Vec<clap::Arg> = root
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .cloned()
        .collect();
    root.find_subcommand("archive")
        .cloned()
        .map(|archive| archive.args(globals))
        .into_iter()
        .collect()
}

pub fn run(args: Vec<String>) -> Result<()> {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(ArchiveUsageError(error.to_string()).into()),
    };
    let _ = cli.json;
    let Root::Archive { command } = cli.command;
    let mut destination_status = None;
    let mut lexical_rebuild = None;
    let mut schema_migration = None;
    let (operation, header, completion) = match command {
        Operation::Export {
            output,
            archive_id,
            include_private,
            format_version,
        } => {
            require_private_acknowledgement(
                include_private,
                "full-fidelity export contains private session data; pass --include-private to acknowledge this",
            )?;
            let source = cli
                .db
                .or_else(|| {
                    cli.data_dir
                        .map(|directory| directory.join("agent_search.db"))
                })
                .ok_or_else(|| {
                    ArchiveUsageError(
                        "export requires an explicit --db or --data-dir (or CASS_DATA_DIR)".into(),
                    )
                })?;
            let (header, completion) = if format_version == codec::SEQUENCE_VERSION {
                export::export_file(&source, &output, archive_id)?
            } else {
                export::export_file_for_version(&source, &output, archive_id, format_version)?
            };
            ("export", header, completion)
        }
        Operation::Verify { input } => {
            let (header, completion) = export::verify_file(&input)?;
            ("verify", header, completion)
        }
        Operation::Search {
            input,
            contains,
            limit,
            conversation_id,
            cursor,
            include_private,
        } => {
            require_private_acknowledgement(
                include_private,
                "backup search emits private session excerpts; pass --include-private to acknowledge this",
            )?;
            let result =
                query::search(&input, &contains, limit, conversation_id, cursor.as_deref())?;
            println!("{result}");
            return Ok(());
        }
        Operation::View {
            input,
            message_id,
            content_sha256,
            context,
            include_private,
        } => {
            require_private_acknowledgement(
                include_private,
                "backup view emits private session text; pass --include-private to acknowledge this",
            )?;
            let result = query::view(&input, message_id, context, &content_sha256)?;
            println!("{result}");
            return Ok(());
        }
        Operation::Extract {
            input,
            message_id,
            content_sha256,
            field,
            output,
            include_private,
        } => {
            require_private_acknowledgement(
                include_private,
                "backup extraction writes complete private session data; pass --include-private to acknowledge this",
            )?;
            let result =
                extract::extract_file(&input, &output, message_id, &content_sha256, field)?;
            println!("{result}");
            return Ok(());
        }
        Operation::ExtractConversation {
            input,
            conversation_id,
            content_sha256,
            output,
            include_private,
        } => {
            require_private_acknowledgement(
                include_private,
                "conversation extraction writes complete private session data; pass --include-private to acknowledge this",
            )?;
            let result = conversation_extract::extract_file(
                &input,
                &output,
                conversation_id,
                &content_sha256,
            )?;
            println!("{result}");
            return Ok(());
        }
        Operation::Import {
            input,
            output,
            archive_id,
            include_private,
            if_identical,
            allow_compatible_schema,
            rebuild_index,
        } => {
            require_private_acknowledgement(
                include_private,
                "restoration writes private session data; pass --include-private to acknowledge this",
            )?;
            let plan = rebuild_index
                .then(|| ArchiveIndexPlan::prepare(&output, &input))
                .transpose()?;
            let output = plan
                .as_ref()
                .map_or(output.as_path(), ArchiveIndexPlan::database);
            let (header, completion, created) = if allow_compatible_schema {
                let outcome =
                    migrate::import_compatible(&input, output, &archive_id, if_identical)?;
                schema_migration = outcome.migration;
                (outcome.header, outcome.completion, outcome.created)
            } else if if_identical {
                import::import_file_with_policy(&input, output, &archive_id, true)?
            } else {
                let (header, completion) = import::import_file(&input, output, &archive_id)?;
                (header, completion, true)
            };
            destination_status = Some(if created { "created" } else { "unchanged" });
            if let Some(plan) = plan {
                let retry_flags = if schema_migration.is_some() {
                    "--if-identical --allow-compatible-schema --rebuild-index"
                } else {
                    "--if-identical --rebuild-index"
                };
                lexical_rebuild = Some(plan.rebuild().map_err(|error| {
                    index_rebuild_failure(error, plan.database(), created, retry_flags)
                })?);
            }
            ("import", header, completion)
        }
    };
    let mut receipt = serde_json::json!({
        "operation": operation,
        "format": codec::FORMAT,
        "schema_version": header.schema_version,
        "archive_id": header.archive_id,
        "records": completion.records,
        "tables": completion.tables,
        "content_sha256": completion.content_sha256,
        "contains_private_data": header.contains_private_data,
        "derived_search_assets": "omitted_rebuild_required",
        "integrity_verified": true
    });
    if let Some(status) = destination_status {
        receipt["destination_status"] = serde_json::Value::String(status.to_owned());
    }
    if let Some(migration) = schema_migration {
        receipt["schema_migration"] = serde_json::to_value(migration)?;
    }
    if let Some(rebuild) = lexical_rebuild {
        receipt["derived_search_assets"] = serde_json::json!("lexical_rebuilt_semantic_not_built");
        receipt["lexical_rebuild"] = serde_json::to_value(rebuild)?;
    }
    println!("{receipt}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    fn classified(error: FrankenError) -> (i32, &'static str, bool) {
        classify_failure(
            &anyhow::Error::new(error)
                .context("cannot open source archive read-only; no repair was attempted"),
        )
    }

    #[test]
    fn a_locked_source_database_is_busy_and_retryable() {
        let busy = (7, "logical-archive-busy", true);
        assert_eq!(classified(FrankenError::Busy), busy);
        assert_eq!(classified(FrankenError::BusyRecovery), busy);
        assert_eq!(
            classified(FrankenError::BusySnapshot {
                conflicting_pages: "2".into()
            }),
            busy
        );
        assert_eq!(
            classified(FrankenError::DatabaseLocked {
                path: PathBuf::from("agent_search.db")
            }),
            busy
        );
        // Negative: a corrupt source is not something a retry clears.
        assert_eq!(
            classified(FrankenError::DatabaseCorrupt {
                detail: "bad page".into()
            }),
            (9, "logical-archive-error", false)
        );
        // Negative: nor is a type mismatch; only lock contention is busy.
        assert_eq!(
            classified(FrankenError::DatatypeMismatch),
            (9, "logical-archive-error", false)
        );
    }

    #[test]
    fn database_io_variants_remain_retryable_through_context() {
        let io = (14, "logical-archive-io", true);
        for error in [
            FrankenError::Io(std::io::ErrorKind::PermissionDenied.into()),
            FrankenError::IoRead { page: 42 },
            FrankenError::IoWrite { page: 43 },
            FrankenError::ShortRead {
                expected: 4096,
                actual: 2048,
            },
            FrankenError::CheckpointFailed {
                detail: "PRIVATE-CHECKPOINT-PATH-AND-SQL".into(),
            },
        ] {
            assert_eq!(classified(error), io);
        }
    }

    #[test]
    fn failed_index_rebuild_keeps_typed_causes_and_private_retry_diagnostics() {
        for (cause, class, detail) in [
            (
                anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "PRIVATE-WORKER-CONTENT",
                )),
                (14, "logical-archive-io", true),
                "I/O StorageFull",
            ),
            (
                anyhow::Error::new(FrankenError::IoRead { page: 42 }),
                (14, "logical-archive-io", true),
                "cannot read database page 42",
            ),
            (
                anyhow::Error::new(FrankenError::CheckpointFailed {
                    detail: "PRIVATE-WORKER-CONTENT".into(),
                }),
                (14, "logical-archive-io", true),
                "database checkpoint failed",
            ),
            (
                anyhow::Error::new(FrankenError::BusySnapshot {
                    conflicting_pages: "PRIVATE-WORKER-CONTENT".into(),
                }),
                (7, "logical-archive-busy", true),
                "FrankenSQLite",
            ),
            (
                anyhow::Error::new(FrankenError::SnapshotTooOld { txn_id: 88 }),
                (7, "logical-archive-busy", true),
                "retry the archive command for a fresh snapshot",
            ),
            (
                anyhow::Error::new(FrankenError::WriteConflict {
                    page: 44,
                    holder: 88,
                }),
                (7, "logical-archive-busy", true),
                "database write conflict on page 44",
            ),
            (
                anyhow::Error::new(FrankenError::DatabaseCorrupt {
                    detail: "PRIVATE-WORKER-CONTENT".into(),
                }),
                (9, "logical-archive-error", false),
                "FrankenSQLite",
            ),
            (
                anyhow!("busy permission denied PRIVATE-WORKER-CONTENT"),
                (9, "logical-archive-error", false),
                "index recovery admission or publication",
            ),
        ] {
            let has_engine_cause = cause.downcast_ref::<FrankenError>().is_some();
            let has_io_cause = cause.downcast_ref::<std::io::Error>().is_some();
            let error = index_rebuild_failure(
                cause.context("PRIVATE-WORKER-CONTENT in a producer context"),
                Path::new("recovered/agent_search.db"),
                false,
                "--if-identical --allow-compatible-schema --rebuild-index",
            );
            assert_eq!(classify_failure(&error), class);
            assert_eq!(
                error.downcast_ref::<FrankenError>().is_some(),
                has_engine_cause
            );
            assert_eq!(
                error.downcast_ref::<std::io::Error>().is_some(),
                has_io_cause
            );
            let message = error.to_string();
            assert!(message.contains("verified unchanged and is retained at"));
            assert!(message.contains("recovered/agent_search.db"));
            assert!(message.contains(detail), "{message}");
            assert!(message.contains("--if-identical --allow-compatible-schema --rebuild-index"));
            assert!(!message.contains("PRIVATE-WORKER-CONTENT"), "{message}");
        }
    }

    #[test]
    fn snapshot_conflicts_and_lock_failures_keep_safe_retryable_causes() {
        for (cause, detail) in [
            (
                FrankenError::SnapshotTooOld { txn_id: 88 },
                "retry the archive command for a fresh snapshot",
            ),
            (
                FrankenError::WriteConflict {
                    page: 42,
                    holder: 88,
                },
                "database write conflict on page 42",
            ),
            (
                FrankenError::SerializationFailure { page: 43 },
                "database page 43 changed after the transaction snapshot",
            ),
            (
                FrankenError::LockFailed {
                    detail: "PRIVATE-LOCK-PATH-AND-SQL".into(),
                },
                "database lock operation failed",
            ),
        ] {
            let error = database_failure(
                "cannot stream logical table messages before row 60001, after 60000 complete rows",
                cause,
            );
            assert_eq!(classify_failure(&error), (7, "logical-archive-busy", true));
            assert!(error.downcast_ref::<FrankenError>().is_some());
            let message = error.to_string();
            assert!(message.contains("before row 60001, after 60000 complete rows"));
            assert!(message.contains(detail), "{message}");
            assert!(!message.contains("PRIVATE-LOCK-PATH-AND-SQL"));
        }
    }

    #[test]
    fn contract_and_data_failures_do_not_become_retryable_from_message_text() {
        for cause in [
            // The engine also maps this to SQLITE_BUSY, but its detail can
            // describe damaged freelist/shared state rather than contention.
            FrankenError::MultiProcessContractViolation {
                detail: "SQLITE_BUSY PRIVATE-SQL-AND-MESSAGE".into(),
            },
            FrankenError::DatabaseCorrupt {
                detail: "I/O busy retry PRIVATE-SQL-AND-MESSAGE".into(),
            },
            FrankenError::UniqueViolation {
                columns: "busy PRIVATE-SQL-AND-MESSAGE".into(),
            },
            FrankenError::DatabaseFull,
        ] {
            let error = database_failure("logical table messages, row 257", cause);
            assert_eq!(
                classify_failure(&error),
                (9, "logical-archive-error", false)
            );
            assert!(error.downcast_ref::<FrankenError>().is_some());
            assert!(!error.to_string().contains("PRIVATE-SQL-AND-MESSAGE"));
        }
        assert_eq!(
            classify_failure(&anyhow!("database busy: retry the archive command")),
            (9, "logical-archive-error", false)
        );
    }

    #[test]
    fn safe_database_diagnostics_preserve_classes_without_private_payloads() {
        let cases = [
            (
                FrankenError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "PRIVATE-SQL-AND-MESSAGE",
                )),
                (14, "logical-archive-io", true),
            ),
            (
                FrankenError::IoWrite { page: 43 },
                (14, "logical-archive-io", true),
            ),
            (
                FrankenError::ShortRead {
                    expected: 4096,
                    actual: 2048,
                },
                (14, "logical-archive-io", true),
            ),
            (
                FrankenError::CheckpointFailed {
                    detail: "PRIVATE-SQL-AND-MESSAGE".into(),
                },
                (14, "logical-archive-io", true),
            ),
            (
                FrankenError::BusySnapshot {
                    conflicting_pages: "PRIVATE-SQL-AND-MESSAGE".into(),
                },
                (7, "logical-archive-busy", true),
            ),
            (
                FrankenError::DatabaseLocked {
                    path: PathBuf::from("PRIVATE-SQL-AND-MESSAGE"),
                },
                (7, "logical-archive-busy", true),
            ),
            (
                FrankenError::DatabaseCorrupt {
                    detail: "PRIVATE-SQL-AND-MESSAGE".into(),
                },
                (9, "logical-archive-error", false),
            ),
        ];
        for (cause, expected) in cases {
            let error = database_failure(
                "record 260: logical table messages, row 257 (id=1799), insertion failed",
                cause,
            );
            assert_eq!(classify_failure(&error), expected);
            assert!(error.downcast_ref::<FrankenError>().is_some());
            let message = error.to_string();
            assert!(message.contains("logical table messages, row 257 (id=1799)"));
            assert!(message.contains("FrankenSQLite"));
            assert!(!message.contains("PRIVATE-SQL-AND-MESSAGE"));
        }
    }
}
