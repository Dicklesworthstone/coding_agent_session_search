//! cass's secret redaction (`src/indexer/redact_secrets.rs`), with the evidence behind each marker.
//!
//! The redacted text is `redact_content`, the function cass's indexer applies to every message and
//! title before anything is stored or indexed: it inspects JSON content field by field (a
//! `"password"` key redacts its value whatever the value looks like) and runs the plain-text patterns
//! over everything else. The spans come from the plain-text pass itself
//! (`redact_text_with_additional_patterns`, which hands each merged span to a callback as a slice of
//! the input), and each span names the patterns that match inside it.
//!
//! cass keeps its compiled pattern table private, so this module lists the sixteen public pattern
//! constants under their names, and proves the list complete and in cass's order: it recomputes
//! `redaction_algorithm_fingerprint` (blake3 over the pattern sources and the marker) from this list,
//! and the reply says whether the two agree.

use std::cell::RefCell;
use std::time::Instant;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::indexer::redact_secrets::{
    self as rs, redact_content, redact_text_with_additional_patterns, redaction_algorithm_fingerprint,
};
use crate::{ms, utf16_at};

/// cass's marker (redact_secrets.rs:24).
const REDACTED: &str = "[REDACTED]";

/// cass's patterns in `SECRET_PATTERNS` order (redact_secrets.rs:229-316).
pub const PATTERNS: [(&str, &str); 16] = [
    ("aws_access_key", rs::AWS_ACCESS_KEY_PATTERN),
    ("aws_secret_key", rs::AWS_SECRET_KEY_PATTERN),
    ("aws_session_token", rs::AWS_SESSION_TOKEN_PATTERN),
    ("github_token", rs::GITHUB_TOKEN_PATTERN),
    ("openai_api_key", rs::OPENAI_API_KEY_PATTERN),
    ("anthropic_api_key", rs::ANTHROPIC_API_KEY_PATTERN),
    ("bearer_token", rs::BEARER_TOKEN_PATTERN),
    ("http_authorization", rs::HTTP_AUTHORIZATION_PATTERN),
    ("http_cookie", rs::HTTP_COOKIE_PATTERN),
    ("jwt", rs::JWT_PATTERN),
    ("private_key_block", rs::PRIVATE_KEY_BLOCK_PATTERN),
    ("database_url", rs::DATABASE_URL_PATTERN),
    ("url_userinfo", rs::URL_USERINFO_PATTERN),
    ("generic_secret_assignment", rs::GENERIC_SECRET_ASSIGNMENT_PATTERN),
    ("slack_token", rs::SLACK_TOKEN_PATTERN),
    ("stripe_key", rs::STRIPE_KEY_PATTERN),
];

static COMPILED: Lazy<Vec<Regex>> =
    Lazy::new(|| PATTERNS.iter().map(|(_, source)| Regex::new(source).expect("cass's pattern compiles")).collect());

/// `redaction_algorithm_fingerprint`'s construction (redact_secrets.rs:1147) over [`PATTERNS`].
fn fingerprint_of_this_list() -> String {
    let mut hasher = blake3::Hasher::new();
    for (_, source) in PATTERNS {
        hasher.update(source.as_bytes());
        hasher.update(&[0]);
    }
    hasher.update(REDACTED.as_bytes());
    format!("redact-v5:{}", hasher.finalize().to_hex())
}

#[derive(Deserialize)]
struct Input {
    text: String,
    /// Also return each pattern's source.
    #[serde(default)]
    sources: bool,
}

pub fn redact(input: &str) -> Result<Value, String> {
    let request: Input = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let text = request.text.as_str();
    let started = Instant::now();

    // The plain-text pass, recording each span it replaces.
    let spans: RefCell<Vec<(usize, usize)>> = RefCell::new(Vec::new());
    let base = text.as_ptr() as usize;
    let plain = redact_text_with_additional_patterns(text, std::iter::empty::<&Regex>(), |span| {
        let start = span.as_ptr() as usize - base;
        spans.borrow_mut().push((start, start + span.len()));
        REDACTED
    })
    .into_owned();
    // What cass stores: JSON-aware, then the same patterns.
    let stored = redact_content(text);
    let plain_ms = ms(started);

    let mut shift = 0isize;
    let spans: Vec<Value> = spans
        .into_inner()
        .into_iter()
        .map(|(start, end)| {
            let patterns: Vec<&str> = COMPILED
                .iter()
                .zip(PATTERNS)
                .filter(|(regex, _)| regex.find_iter(text).any(|m| m.start() < end && m.end() > start))
                .map(|(_, (name, _))| name)
                .collect();
            let (s16, e16) = (utf16_at(text, start), utf16_at(text, end));
            let out_start = s16 as isize - shift;
            shift += (e16 - s16) as isize - REDACTED.len() as isize;
            json!({
                "start": s16,
                "end": e16,
                "text": &text[start..end],
                "patterns": patterns,
                "output": [out_start, out_start + REDACTED.len() as isize],
            })
        })
        .collect();

    let fingerprint = redaction_algorithm_fingerprint();
    let mut reply = json!({
        "text": stored,
        "changed": stored != text,
        "plain_text": plain,
        // True when the JSON-aware rules redacted more than the patterns alone; span `output` offsets
        // index `plain_text`, which then differs from `text`.
        "structured": stored != plain,
        "spans": spans,
        "fingerprint": fingerprint,
        "fingerprint_matches": fingerprint == fingerprint_of_this_list(),
        "ms": plain_ms,
    });
    if request.sources {
        reply["patterns"] = PATTERNS.iter().map(|(name, source)| json!({ "name": name, "source": source })).collect();
    }
    Ok(reply)
}
