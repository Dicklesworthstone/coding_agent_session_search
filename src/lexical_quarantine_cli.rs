//! Rebuild evidence inventory and explicitly approved offline cleanup.
//! Ordinary invocation remains read-only, including when the archive cannot open.

mod cleanup;
mod doctor;

pub use doctor::is_invocation as is_doctor_quarantine;

use std::io::{self, Write};
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};
use coding_agent_search::search::lexical_quarantine::{self, Inventory};
use coding_agent_search::{CliError, CliResult};

#[derive(Parser)]
#[command(name = "cass", disable_version_flag = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect retained failed lexical rebuilds without opening the database.
    /// Read-only by default; --apply requires the exact fingerprint from --plan.
    LexicalQuarantine {
        /// Explicit archive directory; never defaults to another user's archive.
        #[arg(long, value_name = "PATH")]
        data_dir: PathBuf,
        /// Emit one complete inventory; complete=false exits with code 8.
        #[arg(long, alias = "robot")]
        json: bool,
        /// Preview the complete cleanup policy and its approval fingerprint; no writes.
        #[arg(long, conflicts_with = "apply")]
        plan: bool,
        /// Apply only a matching preview under the indexer lock. Preserves newest/recent evidence.
        #[arg(long, value_name = "FINGERPRINT", conflicts_with = "plan", value_parser = cleanup::parse_approval)]
        apply: Option<String>,
    },
}

pub fn clap_commands() -> Vec<clap::Command> {
    Cli::command()
        .find_subcommand("lexical-quarantine")
        .cloned()
        .map(|command| command.after_help("Also available as: cass doctor quarantine [OPTIONS]."))
        .into_iter()
        .collect()
}

fn failure(error: io::Error) -> CliError {
    let code = match error.kind() {
        io::ErrorKind::NotFound => 3,
        io::ErrorKind::InvalidInput => 2,
        _ => 9,
    };
    CliError {
        code, kind: "lexical-quarantine", message: error.to_string(),
        hint: Some("Use an existing, non-symlink --data-dir; this command never opens or repairs the archive".into()),
        retryable: false,
    }
}

fn render(inventory: &Inventory, json: bool, output: &mut impl Write) -> io::Result<()> {
    if json {
        // Serialize before publication: unrepresentable paths cannot leave half
        // a JSON document on stdout. The bounded inventory limits this allocation.
        let mut bytes = serde_json::to_vec_pretty(inventory).map_err(io::Error::other)?;
        bytes.push(b'\n');
        output.write_all(&bytes)?;
    } else {
        writeln!(
            output,
            "Lexical rebuild quarantines: {} (complete: {})",
            inventory.artifacts.len(),
            inventory.complete
        )?;
        let byte_label = if inventory.complete {
            "Logical bytes retained"
        } else {
            "Observed logical bytes (incomplete; not a total)"
        };
        writeln!(
            output,
            "{byte_label}: {}; eligible under index-run lock: {}",
            inventory.total_bytes, inventory.eligible_bytes
        )?;
        for artifact in &inventory.artifacts {
            let age = artifact.age_seconds.map_or_else(
                || "unknown/future".to_owned(),
                |seconds| format!("{seconds}s"),
            );
            let size = if artifact.size_complete {
                format!("{} bytes", artifact.size_bytes)
            } else {
                "unknown (scan incomplete)".to_owned()
            };
            // Debug formatting escapes control characters in paths and reasons.
            writeln!(
                output,
                "{:?}\t{size}\tage={age}\t{:?}\t{:?}",
                artifact.path, artifact.disposition, artifact.reason
            )?;
            for evidence in &artifact.failure_evidence {
                writeln!(
                    output,
                    "  evidence: {:?}\t{:?}\t{} bytes (contents not inspected)",
                    evidence.kind, evidence.relative_path, evidence.size_bytes
                )?;
            }
            if !artifact.size_complete {
                writeln!(
                    output,
                    "  evidence inventory incomplete; absence is not established"
                )?;
            }
        }
        for warning in &inventory.warnings {
            writeln!(output, "Warning: {warning:?}")?;
        }
        if inventory
            .artifacts
            .iter()
            .filter(|artifact| artifact.has_evidence && !artifact.interrupted_reclaim)
            .take(2)
            .count()
            > 1
        {
            writeln!(
                output,
                "Repeated failed rebuild evidence is present; retention does not repair rebuild certification."
            )?;
        }
        writeln!(
            output,
            "Read-only inspection. The newest bundle and evidence newer than six hours are retained."
        )?;
    }
    output.flush()
}

pub fn run(args: Vec<String>) -> CliResult<()> {
    if is_doctor_quarantine(&args) {
        return doctor::run(args);
    }
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if code != 0 && crate::is_robot_mode_args() {
                return Err(CliError::recovery_usage(
                    error.kind(),
                    "cass lexical-quarantine",
                ));
            }
            error.print().map_err(failure)?;
            return if code == 0 {
                Ok(())
            } else {
                Err(CliError::already_reported(code, "argument_parsing", false))
            };
        }
    };
    let Command::LexicalQuarantine {
        data_dir,
        json,
        plan,
        apply,
    } = cli.command;
    execute(data_dir, json, plan, apply)
}

// Both command spellings use this executor and the same inventory/approval API.
fn execute(data_dir: PathBuf, json: bool, plan: bool, apply: Option<String>) -> CliResult<()> {
    if let Some(approval) = apply {
        return cleanup::apply(&data_dir, &approval, json, &mut io::stdout().lock());
    }
    if plan {
        return cleanup::plan(&data_dir, json, &mut io::stdout().lock());
    }
    let inventory = lexical_quarantine::inspect(&data_dir).map_err(failure)?;
    render(&inventory, json, &mut io::stdout().lock()).map_err(failure)?;
    if !inventory.complete {
        return Err(CliError::already_reported(8, "quarantine-incomplete", true));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_requires_explicit_scope_and_has_no_mutating_flags() {
        assert!(Cli::try_parse_from(["cass", "lexical-quarantine"]).is_err());
        assert!(
            Cli::try_parse_from(["cass", "lexical-quarantine", "--data-dir", ".", "--apply"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["cass", "lexical-quarantine", "--data-dir", ".", "--robot"])
                .is_ok()
        );
        let command = Cli::command();
        command.debug_assert();
        assert_eq!(clap_commands()[0].get_name(), "lexical-quarantine");
    }
}

#[cfg(test)]
mod evidence_tests;
