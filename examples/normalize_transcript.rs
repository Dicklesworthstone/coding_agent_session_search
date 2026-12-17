//! Decode explicitly supplied session bytes without an archive or discovery.
//!
//! `source_path` is an opaque provenance label, never a file to open. Input is
//! read only from stdin, with a byte ceiling before any JSON is parsed. This
//! example deliberately preserves private transcript content; it is a decoder,
//! not a redacted sharing/export command.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use coding_agent_search::model::conversation_packet::ConversationPacketProvenance;
use coding_agent_search::transcript::{
    TailPolicy, TranscriptDecoder, TranscriptFormat, TranscriptFormatVersion, TranscriptLimits,
    TranscriptSource, decode_jsonl_with_version,
};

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
    /// Explicit provider-native format version (for example, 1..=3 for Pi/OMP).
    #[arg(long)]
    provider_version: Option<u32>,
    /// Keep an unterminated final record pending even if it is valid JSON.
    #[arg(long)]
    stable_prefix: bool,
    /// When nonzero, stream stdin through TranscriptDecoder in chunks of this many bytes.
    #[arg(long, default_value_t = 0)]
    chunk_size: usize,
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
    let limits = TranscriptLimits {
        max_input_bytes: args.max_input_bytes,
        max_record_bytes: args.max_record_bytes,
        max_records: args.max_records,
    };
    let tail_policy = if args.stable_prefix {
        TailPolicy::StablePrefix
    } else {
        TailPolicy::CompleteSnapshot
    };
    let version = match args.provider_version {
        Some(provider_version) => TranscriptFormatVersion::with_provider_version(provider_version),
        None => TranscriptFormatVersion::v1(),
    };

    let decoded = if args.chunk_size > 0 {
        let mut decoder = TranscriptDecoder::new_with_version(
            source,
            args.format.transcript_format(),
            version,
            limits,
            tail_policy,
        )?;
        let mut reader = io::stdin().lock().take(read_limit);
        let buf_len = args
            .chunk_size
            .min(args.max_input_bytes.max(1))
            .min(64 * 1024);
        let mut chunk = vec![0_u8; buf_len];
        let mut total = 0_usize;
        loop {
            let n = reader.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n);
            if total > args.max_input_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "input byte limit exceeded",
                )
                .into());
            }
            decoder.feed(&chunk[..n]);
        }
        decoder.finish()
    } else {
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
        decode_jsonl_with_version(
            source,
            args.format.transcript_format(),
            version,
            &bytes,
            limits,
            tail_policy,
        )?
    };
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
