//! Decode explicitly supplied session bytes without an archive or discovery.
//!
//! `source_path` is an opaque provenance label, never a file to open. Input is
//! read only from stdin, with a byte ceiling before any JSON is parsed. This
//! example deliberately preserves private transcript content; it is a decoder,
//! not a redacted sharing/export command.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use coding_agent_search::connectors::transcript::{
    TailPolicy, TranscriptFormat, TranscriptLimits, TranscriptSource, decode_jsonl,
};
use coding_agent_search::model::conversation_packet::ConversationPacketProvenance;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Format {
    MessagesV1,
    ClaudeCode,
    Codex,
    PiAgent,
    Omp,
}

impl Format {
    fn transcript_format(self) -> TranscriptFormat {
        match self {
            Self::MessagesV1 => TranscriptFormat::MessagesV1,
            Self::ClaudeCode => TranscriptFormat::ClaudeCode,
            Self::Codex => TranscriptFormat::Codex,
            Self::PiAgent => TranscriptFormat::PiAgent,
            Self::Omp => TranscriptFormat::Omp,
        }
    }

    fn provider(self) -> &'static str {
        match self {
            Self::MessagesV1 => "messages_v1",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::PiAgent => "pi_agent",
            Self::Omp => "omp",
        }
    }
}

#[derive(Debug, Parser)]
#[command(about = "Normalize supplied JSONL on stdin; no discovery, archive, or daemon")]
struct Args {
    #[arg(long, value_enum)]
    format: Format,
    /// Explicit logical source identity (for example, a host or tenant).
    #[arg(long)]
    source_id: String,
    /// Opaque source label; even a filesystem-looking label is never opened.
    #[arg(long)]
    source_path: String,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long)]
    owner: Option<String>,
    #[arg(long, default_value = "local")]
    origin_kind: String,
    #[arg(long)]
    origin_host: Option<String>,
    /// Caller provider label; defaults to the selected format's provider name.
    #[arg(long)]
    provider: Option<String>,
    /// Keep an unterminated final record pending even if it is valid JSON.
    #[arg(long)]
    stable_prefix: bool,
    #[arg(long, default_value_t = 16 * 1024 * 1024)]
    max_input_bytes: usize,
    #[arg(long, default_value_t = 1024 * 1024)]
    max_record_bytes: usize,
    #[arg(long, default_value_t = 100_000)]
    max_records: usize,
    /// Emit the shared ConversationPacket instead of the positioned record view.
    #[arg(long)]
    packet: bool,
}

fn normalize(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let read_limit = u64::try_from(args.max_input_bytes)?
        .checked_add(1)
        .ok_or(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input byte limit is too large",
        ))?;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(read_limit)
        .read_to_end(&mut bytes)?;
    if bytes.len() > args.max_input_bytes {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "input byte limit exceeded").into(),
        );
    }
    let source = TranscriptSource {
        provider: args
            .provider
            .unwrap_or_else(|| args.format.provider().into()),
        source_path: args.source_path,
        session_id: args.session_id,
        owner: args.owner,
        provenance: ConversationPacketProvenance {
            source_id: args.source_id,
            origin_kind: args.origin_kind,
            origin_host: args.origin_host,
        },
    };
    let decoded = decode_jsonl(
        source,
        args.format.transcript_format(),
        &bytes,
        TranscriptLimits {
            max_input_bytes: args.max_input_bytes,
            max_record_bytes: args.max_record_bytes,
            max_records: args.max_records,
        },
        if args.stable_prefix {
            TailPolicy::StablePrefix
        } else {
            TailPolicy::CompleteSnapshot
        },
    )?;
    let mut output = io::BufWriter::new(io::stdout().lock());
    if args.packet {
        serde_json::to_writer(&mut output, &decoded.conversation_packet())?;
    } else {
        serde_json::to_writer(&mut output, &decoded)?;
    }
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    match normalize(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("transcript normalization failed: {error}");
            ExitCode::FAILURE
        }
    }
}
