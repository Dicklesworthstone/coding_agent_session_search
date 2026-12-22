//! cass-tool.com's live demos: cass's own code, compiled to WebAssembly so the page runs it on the
//! visitor's machine.
//!
//! Nothing here re-implements what the page shows. Two kinds of code run:
//!
//! - **cass's own source files**, compiled from the repository's `src/` in place through `#[path]`
//!   (never copied, never edited): `indexer/redact_secrets.rs` with
//!   `indexer/redact_secrets/unparsed_json.rs` and `indexer/memoization.rs`,
//!   `search/canonicalize.rs`, `search/embedder.rs`, `search/hash_embedder.rs` with
//!   `search/hash_embedder/identity.rs`, and `ui/ranking.rs`.
//! - **the engines cass links**, from git revisions: franken-agent-detection (the session connectors)
//!   at the revision cass's `Cargo.toml` pins, and frankensearch (Quill bound to cass's schema and
//!   query parser, the FNV-1a hash embedder's core, the f16 vector index, reciprocal rank fusion, the
//!   query classifier) at the first commit that builds for wasm32, since cass's pinned revision does
//!   not (Cargo.toml says why and what differs).
//!
//! What the bridge adds is glue. It composes those calls in the order `src/search/query.rs` does
//! (candidate budgets per query class, RRF with k = 60, the sparse-result wildcard retry, snippet
//! terms), and each restated rule cites the line it follows. `ui/ranking.rs` reads three items from
//! modules too large to compile here (`SearchHit`, `MatchType`, `RankingMode`, `ts_to_secs`); the
//! [`search::query`] and [`ui::app`] shims below restate exactly those items.
//!
//! **Calling convention.** Every export takes and returns scalars. Text travels through two
//! module-owned buffers: `cs_input(len)` sizes the input buffer and returns its address, JavaScript
//! writes UTF-8 there, the call reads it; the reply (always JSON) sits at `cs_output_ptr()` for
//! `cs_output_len()` bytes until the next call. A call returns 0, or -1 when it failed, in which case
//! the reply is `{"error": "..."}`.
//!
//! **Why wasm32-wasip1, not wasm32-unknown-unknown.** Quill's writer reads `std::time::Instant` on
//! every indexed batch (frankensearch-quill `index.rs`, `unpublished_since`), and its query spans time
//! themselves; on wasm32-unknown-unknown the standard library panics on the first clock read. The
//! connectors only read sessions from a filesystem. WASI answers both: the page supplies a clock and an
//! in-memory filesystem (`@bjorn3/browser_wasi_shim`), and the module imports nothing else. (The async
//! runtime under Quill falls back to JavaScript's `Date.now` for its own clock on wasm32; the engine
//! hands it a virtual clock instead, see `engine::context`.)

#![deny(unsafe_code)]

mod engine;
mod parse;
mod rank;
mod redact;

use std::sync::{Mutex, MutexGuard, PoisonError};

/// cass's indexer sources, compiled in place.
#[path = "../../../src/indexer"]
#[allow(dead_code, unused_imports, clippy::all, clippy::pedantic)]
mod indexer {
    pub mod memoization;
    pub mod redact_secrets;
}

/// cass's search sources, compiled in place, plus the two items of `query.rs` that `ui/ranking.rs` reads.
#[path = "../../../src/search"]
#[allow(dead_code, unused_imports, clippy::all, clippy::pedantic)]
mod search {
    pub mod canonicalize;
    pub mod embedder;
    pub mod hash_embedder;

    /// Shim, not cass's file: `src/search/query.rs` is 29,000 lines bound to SQLite and the daemon.
    /// These are the parts of its `SearchHit` (query.rs:2249) and `MatchType` (query.rs:2058-2091) that
    /// `ui/ranking.rs` reads, with the same names, variants and quality factors.
    pub mod query {
        /// The fields of cass's `SearchHit` that ranking reads, plus the caller's position.
        #[derive(Debug, Clone)]
        pub struct SearchHit {
            pub score: f32,
            pub created_at: Option<i64>,
            pub match_type: MatchType,
            /// The hit's position in the caller's list (not a cass field).
            pub position: usize,
        }

        /// How a hit matched, as cass names it (query.rs:2058).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
        pub enum MatchType {
            #[default]
            Exact,
            Prefix,
            Suffix,
            Substring,
            Wildcard,
            ImplicitWildcard,
            SemanticTitle,
            SemanticTitleBody,
        }

        impl MatchType {
            /// query.rs:2080-2090, unchanged.
            pub fn quality_factor(self) -> f32 {
                match self {
                    MatchType::Exact | MatchType::SemanticTitle | MatchType::SemanticTitleBody => 1.0,
                    MatchType::Prefix => 0.9,
                    MatchType::Suffix => 0.8,
                    MatchType::Substring => 0.7,
                    MatchType::Wildcard => 0.65,
                    MatchType::ImplicitWildcard => 0.6,
                }
            }

            /// The snake_case name cass's robot JSON prints (`#[serde(rename_all = "snake_case")]`).
            pub fn name(self) -> &'static str {
                match self {
                    MatchType::Exact => "exact",
                    MatchType::Prefix => "prefix",
                    MatchType::Suffix => "suffix",
                    MatchType::Substring => "substring",
                    MatchType::Wildcard => "wildcard",
                    MatchType::ImplicitWildcard => "implicit_wildcard",
                    MatchType::SemanticTitle => "semantic_title",
                    MatchType::SemanticTitleBody => "semantic_title_body",
                }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                [
                    MatchType::Exact,
                    MatchType::Prefix,
                    MatchType::Suffix,
                    MatchType::Substring,
                    MatchType::Wildcard,
                    MatchType::ImplicitWildcard,
                    MatchType::SemanticTitle,
                    MatchType::SemanticTitleBody,
                ]
                .into_iter()
                .find(|m| m.name() == name)
            }
        }
    }
}

/// cass's TUI ranking source, compiled in place, plus the two items of `ui/app.rs` it reads.
#[path = "../../../src/ui"]
#[allow(dead_code, clippy::all, clippy::pedantic)]
mod ui {
    pub mod ranking;

    /// Shim, not cass's file: `src/ui/app.rs` is the whole terminal UI. `RankingMode` (app.rs:977) and
    /// `ts_to_secs` (app.rs:3204), unchanged.
    pub mod app {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
        pub enum RankingMode {
            RecentHeavy,
            #[default]
            Balanced,
            RelevanceHeavy,
            MatchQualityHeavy,
            DateNewest,
            DateOldest,
        }

        /// Normalize a raw timestamp (seconds or milliseconds) to seconds.
        pub(crate) fn ts_to_secs(ts: i64) -> i64 {
            if ts.unsigned_abs() >= 10_000_000_000 { ts / 1000 } else { ts }
        }
    }
}

static INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs one call over the input text and stores its JSON reply.
fn call(f: impl FnOnce(&str) -> Result<serde_json::Value, String>) -> i32 {
    let input = std::mem::take(&mut *lock(&INPUT));
    let (status, reply) = match std::str::from_utf8(&input).map_err(|e| e.to_string()).and_then(f) {
        Ok(value) => (0, value),
        Err(message) => (-1, serde_json::json!({ "error": message })),
    };
    *lock(&OUTPUT) = serde_json::to_vec(&reply).unwrap_or_default();
    status
}

/// Milliseconds since `started`, for the timings each reply carries.
pub(crate) fn ms(started: std::time::Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

/// UTF-16 offset of byte `at` in `text`, so the page can slice JavaScript strings directly.
pub(crate) fn utf16_at(text: &str, at: usize) -> usize {
    text[..at].encode_utf16().count()
}

/// The named entry points: one-line wrappers, since `#[unsafe(no_mangle)]` counts as unsafe code.
#[allow(unsafe_code)]
mod exports {
    use super::{INPUT, OUTPUT, call, engine, lock, parse, rank, redact};

    #[unsafe(no_mangle)]
    pub extern "C" fn cs_input(len: u32) -> u32 {
        let mut buf = lock(&INPUT);
        buf.clear();
        buf.resize(len as usize, 0);
        buf.as_mut_ptr() as u32
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_output_ptr() -> u32 {
        lock(&OUTPUT).as_ptr() as u32
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_output_len() -> u32 {
        lock(&OUTPUT).len() as u32
    }
    /// `{}`: what this module contains (sources, revisions, patterns, embedder).
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_about(_: u32) -> i32 {
        call(engine::about)
    }
    /// `{"conversations": [...], "redact"?}`: replaces the archive with these conversations.
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_index(_: u32) -> i32 {
        call(engine::index)
    }
    /// `{"q", "mode"?, "limit"?, "agents"?, "workspaces"?}`: one search over the archive.
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_search(_: u32) -> i32 {
        call(engine::search)
    }
    /// `{"text"}`: cass's secret redaction, with every redacted span and the patterns behind it.
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_redact(_: u32) -> i32 {
        call(redact::redact)
    }
    /// `{"mode", "now"?, "hits": [...]}`: the TUI's ranking modes over a list of hits.
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_rank(_: u32) -> i32 {
        call(rank::rank)
    }
    /// `{"files": [{"path", "text"}]}`: the session connectors over these files, as one home directory.
    #[unsafe(no_mangle)]
    pub extern "C" fn cs_parse(_: u32) -> i32 {
        call(parse::parse)
    }
}
