# 🔎 coding-agent-search (cass)

<div align="center">
  <img src="docs/assets/images/cass_illustration.webp" alt="coding-agent-search (cass) illustration">
</div>

![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-blue.svg)
![Rust](https://img.shields.io/badge/Rust-pinned%20nightly-orange.svg)
![Status](https://img.shields.io/badge/status-alpha-purple.svg)
![License](https://img.shields.io/badge/license-MIT%2BOpenAI%2FAnthropic%20Rider-green.svg)

**Unified, high-performance TUI to index and search your local coding agent history.**
Aggregates sessions from Codex, Claude Code, Gemini CLI, Cline, OpenCode, Amp, Cursor, ChatGPT, Aider, Pi-Agent, Pi Durable, Prime Agent, Oh My Pi, GitHub Copilot Chat, Copilot CLI, OpenClaw, Clawdbot, Vibe, Crush, Goose, Hermes, Kimi Code, Muse Code, Qwen Code, Factory (Droid), Antigravity, OpenHands, Grok Build, Grok Bot, Codebuff/Freebuff, Devin CLI, Shelley, Kiro CLI, ZCode, DeepSeek Harness, Craft Agents, MiniMax Code, Alma, Apache Maka, Windsurf Cascade, Bonsai, and Continue into a single, searchable timeline.

<div align="center">

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/coding_agent_session_search/main/install.sh?$(date +%s)" \
  | bash -s -- --easy-mode --verify
```

```powershell
# Windows (PowerShell)
& ([scriptblock]::Create((irm "https://raw.githubusercontent.com/Dicklesworthstone/coding_agent_session_search/main/install.ps1"))) -EasyMode -Verify
```

Installs the latest release by default. Pass `--version <tag>` / `-Version <tag>` to pin a specific version.

**Or via package managers:**

```bash
# Homebrew (Apple Silicon macOS + Linux)
brew install dicklesworthstone/tap/cass

# Windows (Scoop)
scoop bucket add dicklesworthstone https://github.com/Dicklesworthstone/scoop-bucket
scoop install dicklesworthstone/cass
```

The Homebrew tap installs prebuilt release tarballs (not bottles) for Linux and Apple Silicon macOS. On Intel macOS, use the install script with `--from-source`.

</div>

---

**Upgrading an existing archive?** Keep the previous binary and follow the
[database upgrade checklist](#database-schema-migrations) before starting a
watcher or running the first index with the new binary.

## 🤖 Agent Quickstart (Robot Mode)

⚠️ **Never run bare `cass` in an agent context** — it launches the interactive TUI. Always use `--robot` or `--json`.

```bash
# 1) Check the installed interface once per version.
cass --version
cass search --help

# Verify a newly installed executable without opening the configured archive.
cass selftest --json
# `health --binary-only` still reports (and therefore probes) archive readiness.

# 2) For a quick history question, start with scoped read-only lexical retrieval.
#    Hybrid remains the product default; lexical is explicit for this workflow.
cass search "performance regression" --workspace /path/to/project --days 7 \
  --mode lexical --no-maintenance --robot --robot-meta --fields minimal \
  --limit 5 --max-tokens 2000 --timeout 2000

# 3) Find the current or recent session for this workspace
cass sessions --current --json
cass sessions --workspace "$(pwd)" --json --limit 5

# 4) Copy these four values from ONE hit and use the same archive.
cass view "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 3 --json --timeout 2000
cass expand "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 3 --json

# 5) Discover the full machine API
cass capabilities --json
cass robot-docs guide
cass robot-docs schemas

# 6) Inspect exclusions. To stop future indexing while keeping existing history,
# use the optional command below and restart any running watcher.
cass sources agents list --json
# cass sources agents exclude openclaw --keep-indexed-data
```

**Omitting `--keep-indexed-data` also removes archived history for the whole
connector.** See [agent exclusions](#excluding-noisy-agent-harnesses) before
changing a saved preference.

For step 4, take `source_path`, `source_id`, `conversation_id` and `line_number`
from the same result. Pass the one-based `line_number` unchanged to
`--message-index`. A physical file can contain metadata, skipped records
or multiple conversations. Use `-n` only for a known physical line.
If the installed version lacks these selectors or `--no-maintenance`,
report the mismatch and stop. See [message addressing](docs/reference/message-addressing.md).

`--timeout` is in milliseconds, while `--max-tokens` limits
approximate output size. Also set a caller-side deadline (for example, GNU
`timeout 10s`); an externally interrupted command may leave incomplete JSON.
Inspect `budget.timed_out` even after exit 0: timed-out empty hits are not proof
that no history exists. A `maintenance-required` response ends the retrieval
attempt; indexing or repair is a separate mutating task. Use triage/health/status
for readiness diagnosis, not as repeated prerequisites to a short summary.
Broaden scope deliberately, expand useful hits, and preserve source/line citations.
With `--message-index`, `-C` limits neighboring messages. Check excerpt size
before including a long message in an agent prompt.

**Output conventions**
- stdout = data only
- stderr = diagnostics
- exit 0 = success

**Search asset contract**
- SQLite is the source of truth for indexed conversations and messages. All derived assets (lexical index, semantic vectors, analytics rollups, retention backups) can be rebuilt from SQLite; no derived asset is authoritative.
- Lexical search is the required fast path. Missing, stale, or incompatible lexical assets are treated as derived-state problems that cass should rebuild from SQLite instead of asking operators to perform routine manual repair.
- Hybrid is the default search intent. Robot metadata (`--robot --robot-meta`) reports the requested mode, realized mode, semantic refinement status, and any lexical fallback reason when semantic assets are not ready.
- Semantic assets are opportunistic background enrichment. Lexical-only results are expected during first indexing, semantic catch-up, disabled semantic policy, or unavailable local model/vector files.
- Semantic model acquisition is **opt-in**: `cass models install` downloads the default `all-minilm-l6-v2` (alias `minilm`, ~90 MB) only on explicit request; `--model multilingual-minilm` selects the larger multilingual MiniLM L12 model (~480 MB) for CJK/mixed-language archives. Cass never auto-downloads or auto-selects the multilingual space. Air-gapped installs use `--from-file <dir>`. While the selected model is absent, hybrid search uses lexical-only and reports `fallback_mode="lexical"` in health/status.
- `cass triage --json` combines readiness, `next_command`, `recommended_commands[]`, docs/schema pointers, starter workflows, and accepted recoveries for diagnosis. Review recommended mutations before executing them. `cass health --json` and `cass status --json` remain the narrower truth surfaces for readiness, active rebuilds, and recovery.

**Lexical publish durability (atomic-swap)**
- Every lexical publish is an atomic renameat2(RENAME_EXCHANGE) on Linux, or a parked-rename + restore-on-failure dance elsewhere. Readers never see a half-torn index — they see either the old or the new generation, never a mix. See `src/indexer/mod.rs::publish_staged_lexical_index`.
- The prior-live generation is retained under `<data_dir>/index/.lexical-publish-backups/<dated>/` for a bounded retention window. Default cap is `1` (keep just the most-recent prior generation for one-step rollback); override via the `CASS_LEXICAL_PUBLISH_BACKUP_RETENTION` env var (`0` disables retention entirely, higher N keeps deeper history). Pruning runs after every successful publish and emits structured `tracing::info!` events with `freed_bytes` + `retention_limit` for observability.
- Crash recovery is automatic: a crash between the atomic swap and the retain-rename is handled by `recover_or_finalize_interrupted_lexical_publish_backup` at the start of the next lexical publish or rebuild (not at process startup), which moves any orphaned canonical sidecar (`.<name>.publish-in-progress.bak`) into `.lexical-publish-backups/` before the next publish lands.

**Quarantine, GC, and the doctor/diag surface**
- Corrupt or failed-validation assets are quarantined rather than auto-deleted. `cass diag --json --quarantine` enumerates every quarantined derived artifact (failed seed bundles, retained publish backups, quarantined lexical generations; conversations excluded at ingest are listed by `cass quarantine list --json`) with `size_bytes`, `age_seconds`, `safe_to_gc`, and a human-readable `gc_reason`. The `safe_to_gc` flag is **advisory** — it reflects retention policy + cleanup dry-run eligibility and is not wired to any automatic deletion path.
- `cass doctor --json` surfaces the same quarantine summary plus `checks[]` status for every diagnostic the tool runs. Without `--fix`, doctor is read-only (`auto_fix_applied=false`, `auto_fix_actions=[]`, `issues_fixed=0`); with `--fix` it applies only the repairs whose dry-run plans are proven safe (currently: Track A analytics rebuild, Track B rollup rebuild via `rebuild_token_daily_stats` when the `token_usage` ledger is intact).
- Lexical generation cleanup uses a dispositions + inspection-required-first policy. Operators running `cass doctor --fix` never have a generation reclaimed silently — every quarantine stays on disk until an explicit derived-asset rebuild (`cass models backfill` or an index refresh recommended by `cass health --json`) supersedes it.
- A derived (SQLite fallback) FTS repair that fails **identically on 5 consecutive `cass index` runs** escalates from a warning to a non-zero exit ([#434](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/434)): the counter persists in `<data_dir>/index/.fts-repair-failure-streak.json`, watch daemons log the escalation instead of exiting, and any run whose repair succeeds — or fails differently — resets it. Canonical rows and the Tantivy index are unaffected; run `cass doctor --rebuild-canonical-fts --yes --json` for the explicit repair.

**Schema stability guarantees**
- JSON contract surfaces are pinned by golden-file regression tests under `tests/golden/robot/`: `capabilities`, `selftest`, `health`, `status`, `diag`, `models status`/`verify`/`check-update`, `introspect`, `doctor`, `api-version`, `stats`, `search`, `export-html`, `onboarding`, the `quarantine` and `dedup` commands and `analytics incidents`, plus `sessions` and `pack` on their missing-database and error paths only. `swarm status` scenarios are pinned under `tests/golden/swarm_status/`. `triage`, `swarm work-packet` and `swarm lint` have no golden files; their shape is covered only by assertion tests. A change to any field name, type, or nullability fails the golden test suite and requires a deliberate regeneration pass (`UPDATE_GOLDENS=1 rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-golden-target cargo test --test golden_robot_json --test golden_robot_docs`).
- `cass introspect --json`'s `response_schemas` block enumerates every schema in a stable alphabetical order (`BTreeMap`-backed — see bead coding_agent_session_search-8sl73).
- Error envelopes (`{error: {code, kind, message, hint, retryable}}`) have a fixed shape. `kind` values are kebab-case; branch on `err.kind`, not on the numeric code, for codes ≥ 10 (see the Error Handling section below).

### Companion skill

The [cass skill](https://jeffreys-skills.md/skills/cass?utm_source=github&utm_campaign=coding_agent_session_search) on Jeffrey's Skills.md teaches Claude Code, Codex and other coding
agents to search their past sessions for prompts, decisions and patterns.
It needs a paid subscription; cass works without it.

## 📬 Agent Mail Fallback (When MCP Tools Are Not Exposed)

If your runtime does not expose built-in `mcp-agent-mail` tools (for example, `list_mcp_resources` is empty), you can still coordinate via direct MCP HTTP calls.

### 1) Start the local Agent Mail server

```bash
~/.local/pipx/venvs/mcp-agent-mail/bin/python -m mcp_agent_mail.cli serve-http --host 127.0.0.1 --port 8765
```

### 2) Use the Streamable HTTP MCP endpoint (`/mcp`)

```bash
curl -sS -X POST http://127.0.0.1:8765/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":"health","method":"tools/call","params":{"name":"health_check","arguments":{}}}'
```

### 3) Minimal coordination flow (project -> agent -> message -> inbox -> ack)

```bash
# Ensure project
curl -sS -X POST http://127.0.0.1:8765/mcp -H 'Content-Type: application/json' -d \
'{"jsonrpc":"2.0","id":"ensure","method":"tools/call","params":{"name":"ensure_project","arguments":{"human_key":"/data/projects/coding_agent_session_search"}}}'

# Register agent
curl -sS -X POST http://127.0.0.1:8765/mcp -H 'Content-Type: application/json' -d \
'{"jsonrpc":"2.0","id":"register","method":"tools/call","params":{"name":"register_agent","arguments":{"project_key":"/data/projects/coding_agent_session_search","program":"codex","model":"gpt-5","name":"YourAgentName"}}}'

# Send message
curl -sS -X POST http://127.0.0.1:8765/mcp -H 'Content-Type: application/json' -d \
'{"jsonrpc":"2.0","id":"send","method":"tools/call","params":{"name":"send_message","arguments":{"project_key":"/data/projects/coding_agent_session_search","sender_name":"YourAgentName","to":["PeerAgent"],"subject":"[coord] hello","thread_id":"coord-2026-02-13","ack_required":true,"body_md":"Online and starting work."}}}'

# Fetch inbox
curl -sS -X POST http://127.0.0.1:8765/mcp -H 'Content-Type: application/json' -d \
'{"jsonrpc":"2.0","id":"inbox","method":"tools/call","params":{"name":"fetch_inbox","arguments":{"project_key":"/data/projects/coding_agent_session_search","agent_name":"YourAgentName","limit":50,"include_bodies":true}}}'

# Acknowledge message id 42
curl -sS -X POST http://127.0.0.1:8765/mcp -H 'Content-Type: application/json' -d \
'{"jsonrpc":"2.0","id":"ack","method":"tools/call","params":{"name":"call_extended_tool","arguments":{"tool_name":"acknowledge_message","arguments":{"project_key":"/data/projects/coding_agent_session_search","agent_name":"YourAgentName","message_id":42}}}}'
```

### Important caveat

`mcp_agent_mail` defaults to `sqlite+aiosqlite:///./storage.sqlite3`. That means the server working directory determines which mailbox database you are using. To avoid "project not found" confusion, start the server from the same directory your team expects for mailbox state.

## 📸 Screenshots

<div align="center">

### Search Results Across All Your Agents
*Three-pane layout with semantic styling: filter bar with pills, results list with color-coded agents and score tiers, and syntax-highlighted detail preview with tab navigation*

<img src="docs/assets/screenshots/screenshot_01.webp" alt="Main TUI showing search results across multiple coding agents" width="800">

---

### Rich Conversation Detail View
*Full conversation rendering with markdown formatting, code blocks, headers, and structured content*

<img src="docs/assets/screenshots/screenshot_02.webp" alt="Detail view showing formatted conversation content" width="800">

---

### Quick Start & Keyboard Reference
*Built-in help screen (press `F1` or `?`) with all shortcuts, filters, modes, and navigation tips*

<img src="docs/assets/screenshots/screenshot_03.webp" alt="Help screen showing keyboard shortcuts and features" width="500">

</div>

---

## 💡 Why This Exists

### The Problem

AI coding agents are transforming how we write software. Claude Code, Codex, Cursor, Copilot, Aider, Pi-Agent; each creates a trail of conversations, debugging sessions, and problem-solving attempts. But this wealth of knowledge is **scattered and unsearchable**:

- **Fragmented storage**: Each agent stores data differently—JSONL files, SQLite databases, markdown logs, proprietary JSON formats
- **No cross-agent visibility**: Solutions discovered in Cursor are invisible when you're using Claude Code
- **Lost context**: That brilliant debugging session from two weeks ago? Good luck finding it by scrolling through files
- **No semantic search by default**: File-based grep doesn't understand natural language queries; cass can add optional local ML search when model files are installed

### The Solution

`cass` treats your coding agent history as a **unified knowledge base**. It:

1. **Normalizes** disparate formats into a common schema
2. **Indexes** everything with a purpose-built full-text search engine
3. **Surfaces** relevant past conversations in milliseconds
4. **Searches locally** by default. The TUI checks GitHub for releases unless you set `CASS_SKIP_UPDATE=1`. Remote sync and external embeddings require configuration.

### Who Benefits

- **Individual developers**: Find that solution you know you've seen before
- **Teams**: Share institutional knowledge across different tool preferences
- **AI agents themselves**: Let your current agent learn from all your past agents (via robot mode)
- **Power users**: Build workflows that leverage your complete coding history

---

## ✨ Key Features

### ⚡ Instant Search (Sub-60ms Latency)
- **"Search-as-you-type"**: Results update instantly with every keystroke.
- **Edge N-Gram Indexing**: We frontload the work by pre-computing prefix matches (e.g., "cal" -> "calculate") during indexing: 2–20 character prefixes of every word in titles and in the first 4 KiB of each message, trading disk space for fast lookup at query time.
- **Smart Tokenization**: Handles `snake_case` ("my_var" matches "my" and "var"), hyphenated terms, and code symbols (`c++`, `foo.bar`) correctly.
- **Zero-Stall Updates**: The background indexer commits changes atomically; `reader.reload()` ensures new messages appear in the search bar immediately without restarting.
- **One-shot CLI overhead**: the sub-60ms figure is the engine query. A one-shot `cass search --robot` currently spends roughly a second in archive open and integrity preflight on a ~10 GB archive; `--robot-meta` reports that separately as `_meta.timing.other_ms`, while `search_ms` stays in the tens of milliseconds.

### 🧠 Optional Semantic Search (Local by Default)
- **Local inference**: Uses frankensearch's pure-Rust native MiniLM implementation with local safetensors weights. Once MiniLM is installed, no network traffic is required to answer queries.
- **Warm-daemon reuse**: Semantic and hybrid CLI searches automatically use an
  already-running local embedding daemon (including a socket selected with
  `CASS_DAEMON_SOCKET`) and only initialize the installed in-process model if
  daemon inference fails. Pass `--daemon` to permit auto-spawning a missing
  daemon in human-mode searches (robot/JSON searches never spawn one, even
  with `--daemon`, because their bounded budget cannot wait for a daemon to
  start; start `cass daemon` yourself first; `_meta.effective.daemon` shows
  the request and what applied), or `--no-daemon` to force
  direct inference. `--fast-only` stays in
  the deterministic hash-vector space. Each data directory gets a distinct
  default socket and owner-private pinned key; fresh handshake, health,
  embedding, batch, and rerank challenges authenticate the exact response and
  immutable Frankensearch embedding identity before any daemon output is used.
  `--two-tier` progressive refinement (fast results refined in place by the
  quality tier) is experimental and currently inactive: the one-shot CLI
  collapses it to a single-tier quality search and the TUI's progressive lanes
  are disabled at HEAD, so hybrid search today is lexical plus one MiniLM
  refinement pass when the model is installed.
- **Opt-in acquisition**: `cass models install` downloads `all-minilm-l6-v2` from Hugging Face on explicit request and verifies SHA256 checksums. `cass models install --model multilingual-minilm` explicitly selects `paraphrase-multilingual-MiniLM-L12-v2` for CJK and mixed-language retrieval. Nothing is fetched until an install command runs, and merely installing the multilingual model never changes the active space.

- **Air-gapped install**: `cass models install --model <minilm|multilingual-minilm> --from-file <dir>` accepts a pre-downloaded model directory so you can bring the assets in yourself.
- **Switching spaces**: both models output 384 values, but their identities and vectors are incompatible. Set `CASS_SEMANTIC_EMBEDDER=multilingual-minilm`, then run `cass models backfill --tier quality --embedder multilingual-minilm`; cass keeps lexical fail-open active until the complete new generation is atomically published.
- **Required files** (all must be present after install; `cass models verify --model <minilm|multilingual-minilm>` checks the selected model):
  - `model.safetensors`
  - `tokenizer.json`
  - `config.json`
  - `special_tokens_map.json`
  - `tokenizer_config.json`
- **Vector index**: Stored as `vector_index/index-<embedder>.fsvi` in the data directory.
- **Lexical fail-open**: While the model is absent, `cass` returns lexical-only results and reports `fallback_mode="lexical"` in health/status; search never blocks on semantic assets.
- **After an ingest**: on Unix (Linux, macOS), a completed backfill also writes a coverage certificate, so the published generation keeps answering after new messages arrive, over the conversations it can still prove, and results report `semantic_coverage.status` as `partial` until the new messages are published. Windows has no coverage certificates yet: from an ingest until the catch-up republishes the tier, `--mode semantic` is refused (exit 15) and hybrid search returns lexical results.

#### Opt-In Conversation Title Search

Conversation titles can provide useful evidence when the messages themselves
contain generic discussion. Enable `CASS_SEMANTIC_TITLES=1` during indexing and
search to combine a separate title vector with each conversation's best body
match. The default remains the existing body search.

```bash
# Uses the selected installed native model; this does not install a model.
CASS_SEMANTIC_TITLES=1 cass index --semantic

CASS_SEMANTIC_TITLES=1 cass search 'PostgreSQL query planner' --mode semantic --json
CASS_SEMANTIC_TITLES=1 cass search 'PostgreSQL query planner' --mode hybrid --robot

# Resume bounded title maintenance alongside the selected body backfill.
CASS_SEMANTIC_TITLES=1 cass models backfill --tier quality --max-batches 4 --json
```

Titles use the same selected native MiniLM, multilingual MiniLM, or explicit
hash model as their body space. External embedding providers are not supported
for titles. A title-only edit updates the title artifact without re-embedding
unchanged message bodies. Explicit semantic indexing prepares the required
SQLite scope index; scheduled work reports `needs_setup` until that foreground
setup has completed. Enabled background indexing subsequently maintains a
bounded batch of up to 64 conversations when title artifacts already exist.

The semantic leg combines title and body evidence per conversation. Its results
still cite real archived messages, including an alternative message when the
stored representative falls outside a requested role or time range. Agent,
workspace, source, session-path and time filters apply before title top-k
selection. Canonical edits, deletions and the durable forget fence invalidate
stale title evidence. Searching never builds or repairs title artifacts.

| Setting | Default | Effect |
|---------|---------|--------|
| `CASS_TITLE_FUSION` | `weighted` | Choose `weighted` cosine scores, `rrf` ranks, or `max` over active channels |
| `CASS_TITLE_WEIGHT` | `0.25` | Title contribution from `0` (body only) through `1` (title only); changes do not require re-embedding |
| `CASS_TITLE_BODY_CANDIDATES` | `1000` | Body candidate budget, from 1 to 1000 |
| `CASS_TITLE_CANDIDATES` | `1000` | Title candidate budget, from 1 to 1000 |
| `CASS_TITLE_TOTAL_CANDIDATES` | `2000` | Combined conversation budget, from 1 to 2000 |
| `CASS_TITLE_MAX_ADMISSION_TITLES` | `100000` | Maximum titles admitted against canonical history per request; maximum 1000000 |

Opted-in robot results include request-local `title_search` metadata with the
policy, indexed and eligible title counts, stale exclusions, candidate bounds,
and timings. `semantic_title` and `semantic_title_body` identify results with
title evidence. This metadata establishes candidate validity and does not claim
that every current conversation has an indexed title. Title and body artifacts
have independent coverage. The offline hash regressions verify routing,
filtering and lifecycle behavior; they do not measure neural relevance gains.

#### Opt-In External Embeddings

An OpenAI-compatible embedding service can own inference, including any GPU it supports. Select `external` explicitly and set `CASS_EXTERNAL_EMBEDDINGS=1` to consent to sending selected archive text during backfill and query text during semantic search. Configuring a URL alone sends nothing. Local models and hash embeddings keep their existing behavior.

Configure the endpoint's actual model name, output dimension and a stable model revision before backfilling. This example assumes a loopback service producing 384-dimensional vectors:

```bash
export CASS_EXTERNAL_EMBEDDINGS=1
export CASS_EXTERNAL_EMBEDDING_URL='http://127.0.0.1:8000/v1/embeddings'
export CASS_EXTERNAL_EMBEDDING_MODEL='your-model-name'
export CASS_EXTERNAL_EMBEDDING_DIMENSION=384
export CASS_EXTERNAL_EMBEDDING_REVISION='model-revision-1'
# Set CASS_EXTERNAL_EMBEDDING_API_KEY separately if the service requires it.

cass models backfill --tier quality --embedder external --data-dir /path/to/cass-data --json
CASS_SEMANTIC_EMBEDDER=external cass search 'your query' --mode semantic --data-dir /path/to/cass-data --json
```

Use HTTPS for a non-loopback endpoint. Redirects and URLs containing credentials, a query or a fragment are refused. Responses must name the configured model and supply finite, unit-normalized vectors of the declared dimension. Fixed public probes check dimensions, normalization and repeatability before archive/query text is sent. Endpoint, model, dimension and revision identify a separate vector space; changing them requires its own completed backfill, while credential rotation preserves the space. Provider errors retain durable backfill checkpoints. A blocking request remains bounded by `CASS_EXTERNAL_EMBEDDING_TIMEOUT_MS` when cancellation occurs.

The persistent service also accepts `--semantic-embedder external` with `--data-dir` and `--db`; it uses the same consent and publication admission. `cass capabilities --json` and `cass robot-docs env` list every provider setting and default without printing configured values or contacting the endpoint. External protocol tests use a synthetic loopback service; they establish neither GPU performance nor a provider's retrieval quality.

#### Explicit Hash Vector Tier

The deterministic hash embedder is available only when explicitly selected, such as with `--fast-only`, `--embedder hash`, or `CASS_SEMANTIC_EMBEDDER=hash`. It is a separate lexical-feature vector space, not a silent substitute for missing MiniLM vectors:

| Feature | ML Model (MiniLM) | Hash Embedder (FNV-1a) |
|---------|-------------------|------------------------|
| **Meaning Understanding** | ✅ "car" ≈ "automobile" | ❌ Exact tokens only |
| **Initialization Time** | ~500ms (model loading) | <1ms (instant) |
| **Network Dependency** | None (after install) | None |
| **Disk Footprint** | ~90MB model files | 0 bytes |
| **Deterministic** | ✅ Same input = same output | ✅ Same input = same output |

**Algorithm**:
1. **Tokenize**: Lowercase, split on non-alphanumeric, filter tokens <2 characters
2. **Hash**: Apply FNV-1a to each token
3. **Project**: Use hash to determine dimension index and sign (+1 or -1) in a 384-dimensional vector
4. **Normalize**: L2 normalize to unit length for cosine similarity

For single-tier hybrid searches over message bodies, only positive hash
similarities contribute to rank fusion. Otherwise an unrelated message with
zero overlap could earn a vote solely from its position in the vector results.
Lexical matches keep their own votes. Standalone vector search still returns
nearest neighbors, including ties at zero.

**When to Use**:
- Quick setup without downloading model files
- Environments where ML inference overhead is unwanted
- Fast-tier testing or an explicitly chosen degraded mode

**Override**: Set `CASS_SEMANTIC_EMBEDDER=hash` to force hash mode even when ML model is available.

#### FSVI Vector Index Format

`cass` uses the **frankensearch FSVI** vector index format (`.fsvi`) for storing semantic embeddings.

**Features**:
- **Memory-mappable**: large indexes open without copying into RAM
- **Quantization**: supports `f32` and `f16` storage for smaller on-disk size
- **Fast search**: exact brute-force vector search by default; HNSW approximate search runs only when `--approximate` is passed and the HNSW sidecar file exists. In `status --json`, `hnsw_present` and `hnsw_state` (`present_unverified` when a sidecar file exists) report the sidecar; `hnsw_ready` is currently always `false`, because status does not verify native ANN admission

**Index Location**: `~/.local/share/coding-agent-search/vector_index/index-<embedder>.fsvi`

#### Search Modes

`cass` supports three search modes, selectable via `--mode` flag or `Alt+S` in the TUI:

| Mode | Algorithm | Best For |
|------|-----------|----------|
| **Lexical** | BM25 full-text | Exact term matching, code searches |
| **Semantic** | Vector similarity | Conceptual queries, "find similar" |
| **Hybrid** (default) | Lexical + single-tier semantic refinement fused with RRF; lexical fail-open | Balanced precision and recall |

**Lexical Search**: Uses Quill's BM25 implementation with prefix matching. Best when you know the exact terms you're looking for. The lexical index is derived from SQLite; if it is missing, stale, or incompatible, cass reports the state and rebuilds through the normal indexing path from the canonical database.

**Semantic Search**: Computes vector similarity between query and indexed MiniLM embeddings. Finds conceptually related content even without exact term overlap. Explicit semantic mode requires the MiniLM model and a compatible MiniLM vector index; it never substitutes same-dimensional hash vectors.

**Hybrid Search**: The default. It combines lexical and semantic results using Reciprocal Rank Fusion (RRF) when semantic assets are ready, and it fails open to lexical when semantic enrichment is still catching up or disabled:
```
RRF_score = Σ 1 / (K + rank_i)
```
Where K=60 (tuning constant) and rank_i is the position in each result list. This balances the precision of lexical search with the recall of semantic search. Semantic refinement is a single pass over the installed MiniLM index; progressive two-tier refinement (`--two-tier`) is experimental and currently inactive.

```bash
# CLI examples
cass search "authentication" --mode lexical --robot
cass search "how to handle user login" --mode semantic --robot
cass search "auth error handling" --mode hybrid --robot
```

### 🎯 Advanced Search Features
- **Wildcard Patterns**: Full glob-style pattern support:
  - `foo*` - Prefix match (finds "foobar", "foo123")
  - `*foo` - Suffix match (finds "barfoo", "configfoo")
  - `*foo*` - Substring match (finds "afoob", "configuration")
- **Auto-Fuzzy Fallback**: On small indexes (up to 10,000 documents by default), an exact search with sparse results is retried with `*term*` wildcards to broaden matches. A visual indicator shows when the fallback is active.
- **Query History Deduplication**: Recent searches deduplicated to show unique queries; navigate with `Up`/`Down` arrows.
- **Match Quality Ranking**: New ranking mode (cycle with `F12`) that prioritizes exact matches over wildcard/fuzzy results.
- **Match Highlighting**: Snippets mark the terms the engine matched with `**bold**`, in human-readable and robot/JSON output alike; `--highlight` also marks the query terms' other occurrences, never marking a term twice.

### 🖥️ Rich Terminal UI (TUI)

Powered by [FrankenTUI (ftui)](https://github.com/Dicklesworthstone/frankentui) — a high-performance Elm-architecture TUI framework with adaptive frame budgets, Bayesian diff selection, and spring-based animations.

- **Three-Pane Layout**: Filter bar (top), scrollable results (left), and syntax-highlighted details (right).
- **Multi-Line Result Display**: Each result shows location and up to 3 lines of context; alternating stripes improve scanability.
- **Live Status**: Footer shows real-time indexing progress—agent discovery count during scanning, then item progress as a progress bar labelled `Indexing 150/2000 (7%)`—plus active filters.
- **Multi-Open Queue**: Queue multiple results with `Ctrl+Enter`, then open all in your editor with `Ctrl+O`. Confirmation prompt for large batches (≥12 items).
- **Find-in-Detail**: Press `/` to search within the detail pane; matches highlighted with `n`/`N` navigation.
- **Mouse Support**: Click to select results, scroll panes, or clear filters.
- **Theming**: Adaptive Dark/Light modes with role-colored messages (User/Assistant/System). Presets include dark, light, high-contrast, and accessible variants.
- **Ranking Modes**: Cycle through `recent`/`balanced`/`relevance`/`quality` with `F12`; quality mode penalizes fuzzy matches.
- **Analytics Dashboard**: 7 views (Dashboard, Explorer, Heatmap, Breakdowns, Tools, Plans, Coverage) with interactive charts, KPI tiles, and drill-down filtering. Open with `Alt+A`; `Esc` returns to search.
- **Inline Mode**: Run `cass tui --inline` to keep terminal scrollback intact. The UI anchors to a region of the terminal while logs scroll normally. Configure with `--ui-height <rows>` and `--anchor top|bottom`.
- **Macro Recording**: Capture input sessions with `cass tui --record-macro session.macro` for reproducible bug reports and workflow automation. Events are saved as human-readable JSONL with full timing data.
- **Asciicast Recording**: Capture reproducible TUI demos and bug repro artifacts with `cass tui --asciicast demo.cast`.
  - Security default: recording captures terminal output only (input keystrokes are not serialized by default).

### 📄 HTML Session Export

Export conversations as styled, portable HTML files with optional encryption:

- **Mostly Self-Contained**: All layout CSS and the export payload are inlined directly; the file opens without a local web server and references no Tailwind CDN (Tailwind is not used at runtime). Only the Prism.js syntax-highlighting assets are loaded from `cdn.jsdelivr.net`, pinned with SRI hashes.
- **Progressive Enhancement / Graceful Degradation**: Prism.js resources fall back via `onerror="...no-prism"` — code blocks remain readable offline in plain monospace, and the page layout never depends on a network resource.
- **Password Protection**: AES-256-GCM encryption with PBKDF2 key derivation (600,000 iterations)—opens directly in any browser
- **Rich Styling**: Dark/light themes, syntax-highlighted code blocks, collapsible tool calls
- **Print-Friendly**: Optimized print styles with page breaks and footers
- **Searchable**: Built-in search functionality within the exported document
- **Credential redaction**: HTML and generic conversation exports redact recognized credentials by default, including raw source files and archives indexed with redaction disabled. `--include-secrets` explicitly preserves source credentials and marks the output as sensitive. Encryption uses the same sharing policy.

**Review the actual content before sharing.** On v0.12.0, HTML exports
can retain multiline YAML secrets even when the receipt reports successful
redaction. Search and view can also expose credentials in older archives
after a successful full index. Treat these outputs as sensitive.

**TUI Usage**: Press `Ctrl+E` in the detail view to open the export modal, or `Ctrl+Shift+E` to export Markdown immediately with defaults. On the detail pane's Export tab, `e`/`h` open the HTML export modal and `m` runs the Markdown export.

**CLI Usage**:
```bash
# Basic export
cass export-html /path/to/session.jsonl

# With encryption
printf '%s\n' "secret" | cass export-html /path/to/session.jsonl --encrypt --password-stdin

# Explicit raw-fidelity export (contains credentials; handle as sensitive)
cass export-html /path/to/session.jsonl --include-secrets --json

# Custom output location
cass export-html session.jsonl --output-dir ~/exports --filename "my-session"

# Open in browser after export
cass export-html session.jsonl --open

# Robot mode (JSON output)
cass export-html session.jsonl --json
```

### 🔗 Universal Connectors
Ingests history from 42 local agent connectors, normalizing them into a unified `Conversation -> Message -> Snippet` model. `cass capabilities --json | jq .connectors` is the canonical machine-readable inventory (kept in lockstep with the runtime registry):
- **Codex**: `~/.codex/sessions` and `~/.codex/archived_sessions` (Rollout JSONL, plain or zstd-compressed `.jsonl.zst`), plus explicitly requested partial recovery from SQLite-only history
- **Cline**: VS Code global storage (Task directories)
- **Gemini CLI**: `~/.gemini/tmp` (Chat JSON)
- **Claude Code**: `~/.claude/projects` (Session JSONL), plus macOS Desktop metadata sidecars under
  `~/Library/Application Support/Claude/claude-code-sessions` and
  `~/Library/Application Support/Claude/local-agent-mode-sessions`
- **Clawdbot**: `~/.clawdbot/sessions` (Session JSONL)
- **Vibe (Mistral)**: `~/.vibe/logs/session/*/messages.jsonl` (Session JSONL)
- **OpenCode**: `.opencode` directories (SQLite)
- **Amp**: `~/.local/share/amp` & VS Code storage
- **Cursor**: `~/Library/Application Support/Cursor/User/` global + workspace storage (SQLite `state.vscdb`)
- **ChatGPT**: `~/Library/Application Support/com.openai.chat` (v1 unencrypted JSON; v2/v3 encrypted—see Environment)
- **Aider**: `~/.aider.chat.history.md` and per-project `.aider.chat.history.md` files (Markdown)
- **Pi-Agent**: `~/.pi/agent/sessions` (Session JSONL with thinking content; `pi_agent_rust` SQLite sessions too)
- **Pi Durable (`pi_durable`)**: Pi's experimental durable harness (`@earendil-works/pi-durable`). SQLite stores (schema versions 1 to 3) at `<agent dir>/experimental/durable-sessions/<cwd-hash>/<ms>-<uuid>/session.sqlite` (agent dir `PI_CODING_AGENT_DIR` or `~/.pi/agent`); JSONL commit-log stores under explicit roots. Each conversation in a store (lead, forks, task-owned children) is its own conversation. System prompts, task checkpoints and application documents are never indexed, and the stores are not raw-mirrored
- **Prime Agent (`prime_agent`)**: `~/.prime/agent/sessions/<session-id>.jsonl` (versions 1–3). Indexes the active branch with omission counts for abandoned siblings; preserves thinking, tool results and context summaries. Overrides, in precedence order: `PRIME_AGENT_SESSION_DIR`, legacy `PRIME_AGENT_CODING_AGENT_SESSION_DIR`, then `PRIME_AGENT_CODING_AGENT_DIR` (with `/sessions` appended). Prime retains its own agent identity.
- **Oh My Pi (`omp`)**: OMP v18's default `~/.omp/agent/sessions`, named profiles under `~/.omp/profiles/<name>/agent/sessions`, XDG stores under `$XDG_DATA_HOME/omp`, and explicit OMP-only archive roots via `CASS_OMP_DATA_ROOT` (pi-family JSONL, including per-session sub-agent transcripts)
- **GitHub Copilot Chat**: VS Code global storage under `github.copilot-chat` (JSON)
- **Copilot CLI**: `~/.copilot/session-state`, legacy `~/.copilot/history-session-state`, and `gh copilot` config paths (JSONL/JSON)
- **OpenClaw**: `~/.openclaw/agents/*/agent/openclaw-agent.sqlite` (native SQLite transcripts) and `~/.openclaw/agents/*/sessions` (legacy JSONL). `OPENCLAW_STATE_DIR` selects a different state directory. Watch mode polls database/WAL/SHM bundles under selected database files, state directories, and remote mirrors, and enrolls native stores created after startup. Discovery checks supported paths and immediate agent directories without walking session logs. Mirrors of `.openclaw` or `.openclaw/agents` support both retained-basename and contents-copy layouts. Native history suppresses a legacy migration copy only within the same physical agent directory, so another mirror's same-named session remains searchable.
- **Goose**: `~/.local/share/goose/sessions/sessions.db` (SQLite, v1.20+), plus the earlier per-session `*.jsonl` layout under `~/.goose/sessions`
- **Crush**: `~/.crush/crush.db` and per-project `.crush/crush.db` (SQLite)
- **Hermes**: the default `~/.hermes/state.db` plus each named profile's `~/.hermes/profiles/<name>/state.db` (SQLite), including homes with only profile stores. `HERMES_HOME` selects one literal home directory and includes its profiles; `HERMES_SQLITE_DB` selects one existing database. Explicit project-local `.hermes` homes and profile directories are supported too. Conversations retain their native `session_id` and record `profile` (`default` for the root); named-profile identities are scoped to their store so equal session IDs do not merge. Plain `cass index` discovers existing profile history, and watch mode follows profile databases and their WAL sidecars. Selecting an individual database or sidecar refreshes only that store.
- **Devin CLI**: `~/.local/share/devin/cli/sessions.db` (SQLite; override with `CASS_DEVIN_DATA_ROOT`). Indexes visible local sessions along their active parent chain, preserving tool messages and excluding abandoned branches and inline image payloads. Cloud-only sessions are outside this connector's scope.
- **Shelley**: reads the local SQLite conversation database directly. Set `CASS_SHELLEY_DB=/absolute/path/to/shelley.db`, or add that file to the `paths` of a `type = "local"` source in `sources.toml`. Any filename is accepted after schema validation. Defaults include `~/.config/shelley/shelley.db` and `shelley.db` in the current directory. Live indexing watches the database and its WAL/SHM sidecars; metadata changes refresh existing sessions. `CASS_SKIP_SUBAGENTS=1` excludes conversations with a Shelley parent ID. The database can also contain credentials and application settings, so raw mirroring and remote database ingestion are disabled; keep the database on its original machine.
- **Grok Bot**: indexes the desktop application's local rolling chat replica. Set `CASS_GROK_BOT_DATA_ROOT` to its persistence directory. Native message IDs preserve already indexed history as older messages leave the application's window; repeat scans do not duplicate retained messages. CASS reads only chat content. Raw mirroring and automatic fleet copying are disabled because the replica also holds secret and approval fields. This connector is separate from the Grok CLI connector and does not fetch cloud history.
- **Kimi Code**: `$KIMI_CODE_HOME/sessions/*/*/agents/*/wire.jsonl` (default `~/.kimi-code`; sub-agents index as `<sessionId>:<agentId>`), plus the legacy `~/.kimi/sessions/*/*/wire.jsonl` layout (Session JSONL)
- **Muse Code**: `~/.local/share/muse/sessions/<YYYY>/<MM>/<DD>/<session-id>/session.jsonl`, including nested `subagent/*/session.jsonl` transcripts (override with `CASS_MUSE_DATA_ROOT`)
- **Qwen Code**: `~/.qwen/tmp/*/chats/session-*.json` (Chat JSON)
- **Factory (Droid)**: `~/.factory/sessions` (JSONL files organized by workspace slug)
- **Antigravity (IDE + agy CLI)**: both stores are probed by default — the IDE's `~/.gemini/antigravity/` and the CLI's `~/.gemini/antigravity-cli/` — each holding `brain/<uuid>/.system_generated/logs/transcript.jsonl` (clean JSONL transcript) with the durable per-conversation `conversations/<uuid>.db` (SQLite) mirrored alongside. IDE conversations are keyed `ide/<uuid>` so the two stores never collide; `CASS_ANTIGRAVITY_DATA_ROOT` replaces both with one explicit base. Resume with `cass resume <transcript> --agent agy` (`agy --conversation <uuid>`).
- **OpenHands (OpenDevin)**: `~/.openhands/conversations/<id>/` — `base_state.json` metadata plus an `events/event-NNNNN-<uuid>.json` event stream (JSON)
- **Grok Build (xAI `grok`)**: `~/.grok/sessions/<percent-encoded-cwd>/<session-uuid>/` — `updates.jsonl` (authoritative ACP session-update stream) with `summary.json` metadata and `chat_history.jsonl` fallback (override the base dir with `GROK_HOME`). Resume with `grok --resume <session-id>`.
- **Codebuff / Freebuff (`codebuff`)**: `~/.config/manicode/projects/<project>/chats/<chat-id>/chat-messages.json` with its `run-state.json` (override with `CASS_CODEBUFF_DATA_ROOT`). Both products write the same Manicode store and no chat records which binary wrote it, so their sessions share one lineage identity, `codebuff` (filter with `--agent codebuff`). Messages are reconciled by their native IDs, so an edited message updates in place instead of duplicating.
- **Kiro CLI (`kiro`)**: `~/.kiro/sessions/cli/<session-uuid>.jsonl` (append-only event log: prompts, assistant messages, tool results) with the matching `<session-uuid>.json` snapshot read for session ID, working directory, title, timestamps and model.
- **Continue (`continue`)**: `~/.continue/sessions/<id>.json`, one JSON snapshot per session holding its current ordered history (IDE extension and CLI). `CONTINUE_GLOBAL_DIR` moves the store, as it does for Continue itself.
- **Craft Agents (`craft_agent`)**: `sessions/<id>/session.jsonl` in every workspace that `~/.craft-agent/config.json` registers, wherever it is, and in `workspaces/` and `workspaces.noindex/` beside it (`CRAFT_CONFIG_DIR` moves that folder). Indexes messages, tool calls and results, plans, titles and working directories. Attachments are indexed by name, and `{{SESSION_PATH}}` is expanded to the session's folder. Hidden sessions, unsent drafts, sign-in requests and files evicted to the cloud are skipped, and `CASS_SKIP_SUBAGENTS=1` skips sessions with a parent. The configuration folder also holds credentials, so remote setup does not offer it: name a workspace or a `sessions` folder to sync one.
- **DeepSeek Harness (`dsh`)**: `$DSH_HOME/sessions/<project>/<session>/session*.jsonl` and `.jsonl.zstd` (default `~/.dsh`; log formats 0 to 4). Each session directory is one conversation, read from its newest format file; a file in a format newer than cass knows is not read, nor replaced by an older one beside it. Indexes the prompts you typed, replies, reasoning, tool calls and results, titles and token usage, and leaves out context the harness injected. Only complete zstd frames are read, so a session in use is indexed up to its last finished write. Credentials, profiles and everything else outside `sessions/` are not read or synced.
- **MiniMax Code (`mcode`)**: `$MINIMAX_DATA_DIR/v2/sessions/<YYYY>/<MM>/<DD>/<time>-session_<id>/messages.jsonl` (default `~/.minimax`; the older `MAVIS_DATA_DIR` is used when `MINIMAX_DATA_DIR` is unset). Each session folder whose `manifest.json` names a local-runtime v2 session is one conversation. When `v2/sqlite/runtime-state.sqlite` is present it decides which sessions are visible, and hidden ones are left out; it also supplies titles, working directories and session times. Indexes prompts, replies, reasoning, tool calls and results; runtime reminders, system prompts, raw model calls, snapshots and spilled tool output are not read. Local only: the folder is not offered for remote sync, and no other connector may index a transcript inside it.
- **Windsurf Cascade (`windsurf`)**: the plaintext hook transcripts in `~/.windsurf/transcripts/<trajectory-id>.jsonl`, one conversation per trajectory, with user prompts, planner replies, command output, file actions and recorded MCP tool calls. To index a conversation saved with **Download Trajectory**, add the exported `.md` file to the `paths` of a `type = "local"` source in `sources.toml`. A remote source copies only the transcript folder. Cascade's encrypted trajectory database is not read.
- **Bonsai (`bonsai`)**: the Bonsai desktop app's per-session Pi durable SQLite databases, schema versions 1 to 3, in `Bonsai/config/agent/sessions/<session-dir>/` under the platform configuration folder (`~/Library/Application Support` on macOS, `$XDG_CONFIG_HOME` or `~/.config` on Linux). Prompts and injected context are indexed as user and system messages, titles follow renames, and live WAL changes refresh the session. The databases are not raw-mirrored or offered for remote sync, and older Bonsai `.jsonl` files without a migrated database are not read.
- **Alma (`alma`)**: the desktop app's `chat_threads.db`, on macOS in `~/Library/Application Support/alma` (elsewhere, add the folder that holds it to the `paths` of a `type = "local"` source in `sources.toml`). Indexes non-incognito threads along their saved active path, tool calls, and attachments by name; scheduled threads and deliveries are skipped unless `CASS_ALMA_INCLUDE_CRON=1`. The database also holds provider credentials, so it is never raw-mirrored or synced from a remote host.
- **Apache Maka (`maka`)**: `Maka/workspaces/<workspace>/runtime.sqlite` in the platform's configuration folder (macOS: `~/Library/Application Support`). Indexes prompts, reasoning, replies, tool calls and linked results in journal order, checks chunked records against their SHA-256 digests, and leaves deleted sessions out; `CASS_SKIP_SUBAGENTS` filters child sessions. A workspace database also holds capability grants, so it is never raw-mirrored or synced from a remote host.
- **ZCode CLI / Desktop (`zcode`)**: reads `~/.zcode/cli/db/db.sqlite` (Windows: `%USERPROFILE%\.zcode\cli\db\db.sqlite`) with structural validation that distinguishes ZCode from OpenCode. Overrides, in precedence order: `ZCODE_SESSION_DB_PATH`, `ZCODE_SESSION_DB`, `storage.sessionDbPath` in `<storage>/cli/config.json`, then `<storage>/cli/db/db.sqlite`; `<storage>` is `ZCODE_STORAGE_DIR` or `~/.zcode`. Indexes visible prompts, assistant text, reasoning and tool calls in recorded sequence, preserves direct token usage, excludes soft-deleted sessions and injected system reminders, and honors `CASS_SKIP_SUBAGENTS=1`. Watch mode follows database, WAL, SHM and rollback-journal changes. Raw mirroring and automatic remote copying are disabled because the database also contains local settings and internal prompt snapshots. Rollout logs, desktop logs, credentials, provider configuration and certificates are never indexed. `cass resume` is not supported for ZCode.

Claude Code Desktop sidecars preserve title, workspace, model, and session IDs,
but not necessarily the full conversation body. If Claude Code has culled an old
CLI JSONL body, cass can still index searchable sidecar metadata while reporting
that the conversation body is unavailable.

#### Connector Details

**Codex SQLite-only recovery** is disabled by default. To recover projected
history for threads whose plain and compressed rollouts are both missing:

```bash
CASS_CODEX_SQLITE_RECOVERY=1 cass index --full
```

This reads `state_5.sqlite` and `thread_history_1.sqlite` in the selected local
Codex home (`CODEX_HOME`, default `~/.codex`) using read-only FrankenSQLite
connections. It recovers user text and agent responses in rollout order,
preserves the native thread, turn and item IDs, and records `partial: true`
plus `recovery.kind: "codex_sqlite"` in conversation metadata. Projected items
are not complete rollout logs: tool events, reasoning, images, and missing
fork/revert ancestry are not reconstructed.

Recovered conversation titles begin with `[Partial SQLite recovery]`. When
the real rollout returns, its proved transcript replaces the partial projection
under the same CASS conversation identity, including when recovery is now off.
Repeated recovery scans reconcile native item IDs: distinct identical prompts
remain separate and edited replies update in place. Items absent from a later
partial SQLite snapshot remain archived until a real rollout replaces it.

A present plain or compressed rollout always takes precedence, including an
empty, malformed, unreadable, or excluded file. Missing-path exclusions and
database/sidecar exclusions also block recovery. Narrow file or session-directory
selections are not expanded to a whole home. Remote mirrors are not recovered:
their stored absolute rollout paths describe another machine, whose missing
files cannot be established locally. Shared source databases are not copied
into the raw mirror.

Opt-in is necessary because Codex can remove a rollout before clearing SQLite;
leftover rows can therefore belong to an intentionally deleted thread. Unsetting
the variable stops future recovery. History already recovered remains in the
CASS archive, subject to the usual `cass forget` controls. Recovery is bounded
to 1 MiB per projected item, 100 MiB and 100,000 items per thread; exceeding a
bound returns an error instead of silently certifying truncated history.

**Pi-Agent** parses JSONL session files with rich event structure:
- **Location**: `~/.pi/agent/sessions/` (override the agent home with `PI_CODING_AGENT_DIR`, or the sessions directory directly with `PI_SESSIONS_DIR`)
- **Format**: Typed events—`session_start`, `message`, `model_change`, `thinking_level_change`
- **Features**: Extracts extended thinking content, flattens tool calls with arguments, tracks model changes
- **Detection**: Scans for `*_*.jsonl` pattern in sessions directory

**Oh My Pi (`omp`)** uses the same pi-family wire format but remains a separate
agent identity throughout search, analytics, resume, TUI, and HTML export:
- **Default and profiles**: `~/.omp/agent/sessions/` and `~/.omp/profiles/<name>/agent/sessions/`; `OMP_PROFILE` selects a profile and takes precedence over legacy `PI_PROFILE`
- **XDG**: `$XDG_DATA_HOME/omp/sessions/` and `$XDG_DATA_HOME/omp/profiles/<name>/sessions/` when the OMP XDG root exists
- **Overrides and ownership**: `PI_CODING_AGENT_SESSION_DIR` names the exact OMP sessions directory. `CASS_OMP_DATA_ROOT` declares an OMP-only archive/store root and is the right choice for copied, mounted, or custom OMP data. `PI_CODING_AGENT_DIR` is shared by both pi-family programs, so CASS conservatively keeps otherwise-ambiguous paths under that root owned by Pi-Agent; use one of the OMP-specific variables when OMP identity matters. `PI_CONFIG_DIR` changes the home-relative `.omp` config directory name.
- **Resume**: results in the current live home/config store use `omp [--profile <name>] --resume <id>`; copied profiles, XDG archives, remote mirrors, and explicit roots also carry `--session-dir <dir>` so a canonical-looking archive cannot reopen a different live store
- **Upgrade behavior**: archives created by older cass versions are reclassified from `pi_agent` to `omp` using the same conservative canonical/XDG/remote-mirror ownership policy as live discovery, then the derived lexical index and analytics are rebuilt so a transcript cannot remain attributed to both agents. The conventional `~/.local/share/omp` shape is durable path evidence; an arbitrary historical custom `$XDG_DATA_HOME/omp` path is reclassified only while that root is currently configured and resolvable. Without provider-qualified evidence, ambiguous historical paths fail closed as Pi-Agent rather than letting a generic `.../omp/sessions` directory steal ownership.

**OpenCode** reads SQLite databases from workspace directories:
- **Location**: `.opencode/` directories (scans recursively from home)
- **Format**: SQLite database with sessions table
- **Detection**: Finds directories named `.opencode` containing database files

### 🌐 Remote Sources (Multi-Machine Search)

Search across agent sessions from multiple machines—your laptop, desktop, and remote servers—all from a single unified index. `cass` uses SSH/rsync to efficiently sync session data, tracking provenance so you know where each conversation originated.

#### Interactive Setup Wizard (Recommended)

The easiest way to configure multi-machine search is the interactive setup wizard:

```bash
cass sources setup
```

**What the wizard does:**

1. **Discovers** SSH hosts from your `~/.ssh/config`
2. **Probes** each host to check for:
   - Existing cass installation (and version)
   - Agent session data (Claude, Codex, Cursor, Gemini, etc.)
   - System resources (disk space, memory)
3. **Lets you select** which hosts to configure
4. **Installs cass** on remotes that don't have it (optional)
5. **Indexes** existing sessions on remotes (optional)
6. **Configures** `sources.toml` with correct paths and mappings
7. **Syncs** the configured remotes by running `cass sources sync` right after configuration (skipped with `--skip-sync` or `--dry-run`; `--json` setup defers it and reports the command to run)

**Wizard options:**

| Flag | Purpose |
|------|---------|
| `--hosts <names>` | Configure only specific hosts (comma-separated) |
| `--dry-run` | Preview changes without applying them |
| `--non-interactive` | Use auto-detected defaults for scripting |
| `--skip-install` | Don't install cass on remotes |
| `--skip-index` | Don't run indexing on remotes |
| `--skip-sync` | Skip the final `cass sources sync`. Interactive setup runs that sync after the hosts are configured and records it as complete only once it has actually finished; `--json` setup always defers it and reports `sync.status = "pending"` with the command to run |
| `--resume` | Resume an interrupted setup |
| `--json` | Output progress as JSON (for automation) |

**Examples:**

```bash
# Full interactive wizard
cass sources setup

# Configure specific hosts only
cass sources setup --hosts laptop,workstation,build-server

# Preview without making changes
cass sources setup --dry-run

# Resume interrupted setup
cass sources setup --resume

# Non-interactive for CI/CD
cass sources setup --non-interactive --hosts myserver --skip-install
```

**Resumable state:** If setup is interrupted (Ctrl+C, connection lost), state is saved to the cache directory (`~/.cache/cass/setup_state.json` on Linux). Resume with `--resume`.

#### Testing your real fleet

Tailscale discovery is optional: `cass sources discover --tailscale --json` adds
online tailnet peers to SSH-config discovery, and `cass sources setup --tailscale`
offers them in setup. It reads local `tailscale status --json` with a five-second
deadline; a missing CLI, stopped daemon, or login failure produces a warning and
leaves SSH-config discovery available. Explicit `setup --hosts` skips discovery.
Connections use ordinary SSH over assigned Tailscale IPv4 addresses, so MagicDNS
is not required. Matching SSH aliases retain their user/key configuration;
otherwise SSH uses its normal defaults. IPv6-only peers are currently omitted.
Tailscale ACLs, SSH authorization and host-key checks still apply; discovery does
not log in, install Tailscale, or change either SSH or tailnet configuration.

The local fixture and Docker tests do not prove that your machines can sync and
search each other's sessions. The opt-in live harness uses actual SSH connections
and `cass sources discover`, `sources add`, `sources sync`, and `search`. It creates isolated synthetic
Codex sessions on each machine, checks source provenance and filters, repeats a
sync to detect duplicates, and appends messages. It checks both lexical and default
hybrid search, requires one JSON response per sync, holds the real indexing lock to
test busy refusal, and recovers transferred sessions through `sources reingest`.
A refused SSH connection must leave the other sources searchable.

Keep the inventory and SSH configuration **outside this repository**. For example,
create a mode-0600 JSON file containing:

```json
{
  "ssh_config": "/private/path/to/ssh_config",
  "hosts": [{"ssh": "workstation"}, {"ssh": "laptop"}]
}
```

Then run with an explicit binary:

```bash
python3 scripts/e2e/live_fleet_search.py \
  --inventory /private/path/to/fleet.json \
  --cass-bin /path/to/cass
```

Python 3 and authenticated SSH access are required on the remote machines.
The Unix runner needs Python 3.9+, rsync, and a CASS binary supporting the tested
commands. Each inventory alias must appear in the supplied SSH configuration;
included configuration files are supported. Host-key verification stays enabled.
To exercise actual tailnet discovery and transport, add `--tailscale` to the
harness command and use tailnet IPv4 addresses as the private inventory targets.
Keep any required SSH users, keys and trusted host-key aliases in the private SSH
configuration. For a discovery test independent of explicit aliases, use SSH
`Match originalhost` entries rather than literal `Host` entries for those addresses.
The harness retains fresh test directories and raw
receipts privately outside git; it never changes existing session archives or
deletes test data. Console results use ordinal labels. An unreachable machine
keeps the overall result failed, even if the other machines pass. Do not attach
raw receipts or inventories to public issues: they contain machine identities.

#### Remote Installation Methods

When the wizard installs `cass` on remote machines, it tries every viable method in this priority order, falling through to the next when one fails; setup fails only when all of them do, and the error lists each attempt:

| Priority | Method | Speed | Requirements |
|----------|--------|-------|--------------|
| 1 | **Pre-built binary** | ~10s | curl/wget, GitHub access, compatible release binary |
| 2 | **Source build** | ~30 min | rustup and cargo, curl/wget, 6GB free disk in `$HOME`, 10GB RAM |
| 3 | **Full bootstrap** | ~30 min | curl, 6GB free disk in `$HOME`, 10GB RAM (installs rustup, then builds as in 2) |

The source build does what `install.sh --from-source` does: it downloads the
release tag's source archive into `$HOME`, installs the Rust toolchain that
tag's `rust-toolchain.toml` pins (a dated nightly; cass does not build on
stable), and runs `cargo install --locked --path . --bin cass` inside it, so the
binary lands in `~/.cargo/bin/cass`. The unpacked tree is removed afterwards. It
does not use crates.io. It builds with thin LTO instead of the release
profile's fat LTO, so the binary is somewhat larger and slower than the
published one. Measured building v0.10.0 on a fresh account (two build jobs):
28 minutes, 8.6 GB peak compiler memory (10.9 GB and 36 minutes with fat LTO),
1.5 GB toolchain, 0.8 GB cargo cache and a 2.6 GB build tree. The wizard
offers it only to hosts above those floors.

> **crates.io lags the releases:** the newest version on crates.io is 0.7.0
> (2026-08-25), so `cargo install coding-agent-search` builds 0.7.0. Later
> versions depend on `franken-agent-detection` and `frankensearch` at exact git
> revisions. Their required APIs must be published before CASS can return to
> registry-only dependencies (bead zztql; GH #548). Use the installer or the
> GitHub Release binaries for a
> current version.

**Resource Requirements**:
- Minimum 1GB free disk in `$HOME` for the pre-built binary
- 6GB free disk in `$HOME` and 10GB RAM for a source build
- Linux pre-built binaries require glibc 2.28+ on conventional FHS-style distributions (see *System Requirements*); older glibc, musl-only, and NixOS hosts fall back to source installation when possible.
- SSH access with key-based authentication

**What Gets Installed**:
- The `cass` binary (location depends on method: `~/.cargo/bin/cass` for cargo-based, `~/.local/bin/cass` for pre-built binary)
- No daemon, no background services—just the binary

**Installation Progress**: The wizard shows real-time progress for each stage:
```
Installing cass on laptop...
  [1/4] Checking environment...     ✓
  [2/4] Downloading binary...       ████████░░ 80%
  [3/4] Verifying checksum...       ✓
  [4/4] Setting up PATH...          ✓
```

Use `--skip-install` if you prefer to install manually on remotes.

#### Host Discovery & Probing

The setup wizard automatically discovers SSH hosts from your configuration:

**Discovery Sources**:
- `~/.ssh/config` (parses Host entries)
- Hosts with wildcards (`*`, `?`) are automatically excluded

**Probe Results** (for each discovered host):
| Check | Purpose |
|-------|---------|
| **Connectivity** | Can we establish SSH connection? |
| **cass Version** | Is cass already installed? What version? |
| **Agent Data** | Which agents have session data? |
| **Session Count** | How many conversations exist? |
| **System Info** | OS, architecture, disk space, memory |

Each setup run probes every selected host afresh; probe results are not cached between runs.

For Clawdbot, Kimi, and Kiro CLI, the wizard checks `~/.clawdbot/sessions`, `~/.kimi/sessions`, `~/.kimi-code/sessions`, and `~/.kiro/sessions/cli`. Sync preserves those directory names inside each source mirror so the native reader can index the transcripts. A previously synced transcript-only source acquires this layout on its next successful sync. For Continue, DeepSeek Harness, Factory, and Vibe, the wizard checks the transcript directories `~/.continue/sessions`, `~/.dsh/sessions`, `~/.factory/sessions`, and `~/.vibe/logs/session` before suggesting them for sync. Settings and authentication files elsewhere in those homes stay outside the suggested paths.

#### Manual Setup

For manual configuration without the wizard:

```bash
# Add a remote machine using platform presets
cass sources add user@laptop.local --preset macos-defaults

# Or specify paths explicitly
cass sources add dev@workstation --path ~/.claude/projects --path ~/.codex/sessions

# Sync sessions from all configured sources
cass sources sync

# Check source health and connectivity
cass sources doctor
```

#### Remote Archive Safety

Remote source diagnostics are intentionally local-only. `cass triage --json`,
`cass doctor --json`, `cass health --json`, and `cass status --json` report the
`remote_source_sync` summary from cass-owned evidence: `sources.toml`,
`sync_status.json`, the local `remotes/<source>/mirror/` copy, and archive DB
provenance rows. They do not open SSH sessions, mutate remote machines, or
rewrite provider session logs while classifying source gaps.

`cass sources doctor` is the explicit networked exception: it performs bounded,
read-only probes of configured source hosts. Its per-source human summary keeps
the same native reachability, binary-health, and mirror/sync state codes and
safe command as the JSON report. It intentionally does not claim local search
readiness, because a remote host probe cannot establish the controller's local
SQLite, lexical, or semantic asset state.

This matters because agent harnesses can prune their own logs. If a laptop is
retired, a remote path disappears, or a provider truncates older sessions, the
cass archive DB and cass-owned local mirror may be the only remaining evidence
for those conversations. Treat gap names such as `remote_source_unavailable`,
`remote_source_pruned`, `local_archive_ahead_of_remote`, and
`remote_copy_ahead_verified` as preservation signals first: keep the archive and
mirror intact, then run the recommended `cass sources sync --json` (all configured remote sources; `--source <name>` narrows it) or
source-specific sync command after reviewing the reported evidence.

To review a manual raw-mirror retention plan, use `cass mirror prune
--older-than 90d --json` or `cass mirror prune --max-size 100GB --json`. Add
`--apply` after reviewing the scope and totals. Preview
`entries` contain at most 1,000 manifest/blob details; `omitted_entry_count`
reports additional candidates. Planned counts and bytes cover the entire plan,
including omitted details. Use provider/path selectors to inspect a narrower
scope. Previews do not append audit records. Add
`--keep-tag <tag>` to pin captures linked to tagged conversations. `prune`
holds down blobs referenced by captures from the last 7 days by default, writes
complete intent/result records to `raw-mirror/v1/pruned.jsonl` for non-empty
applied plans, and refuses apply mode
while an index/watch job is active.
Applied pruning syncs the audit independently of the optional capture setting
`CASS_RAW_MIRROR_FSYNC`. Each completed result is recorded before the next
removal; a later failure preserves those earlier results. An abrupt crash
between a removal and its result record can still leave an intent without a
confirmed result.

Use `--provider opencode` and/or `--source-path '*/opencode.db'` with an age
or size rule to target one source without retiring unrelated captures.
Repeated providers are alternatives; a source-path glob further narrows them.

`--keep-latest N` retires every capture of a source file except its newest N
(a source file is one provider, source and original path) and keeps those N
out of reach of `--older-than` and `--max-size`. Use it for a prune that runs
on a timer: `cass mirror prune --keep-latest 1 --safety-hold-down 6h --apply`
keeps the mirror to the newest capture of each source file plus whatever was
captured inside the hold-down window, and never retires the only copy of a
session whose provider has since deleted it. Older captures of an appended
transcript share their complete chunks with the newest one, so retiring them
frees only their superseded tail chunks; for a file that was rewritten rather
than appended to, it also drops the earlier versions.

Indexing also runs automatic retention for the default archive. It keeps the
latest two captures per source file, honors a six-hour hold-down and the
`keep`, `pinned`, and `recovery` tags, and only retires an older capture when a
protected capture contains its verified byte-for-byte prefix. Automatic
retirement uses the same audit log. Set `CASS_RAW_MIRROR_AUTO_PRUNE=0` to leave
retention to manual commands.

A capture stages its copy under `raw-mirror/v1/tmp/capture.<pid>.<ts>.<n>` and
holds the mirror lock until it publishes. A capture that is killed, for example
by a `timeout` around `cass index`, leaves that directory behind. An unscoped
`cass mirror prune` (no `--provider` or `--source-path`) takes the same lock, so
any staging directory it finds is abandoned. The preview lists each one that
has not been written for an hour, with its size, as a `staging` entry, and
`--apply` removes it. Staging-named symlinks are not followed.

A pruned capture of a source that is still on disk is copied again by the next
index run. On a machine whose providers never delete their session files, set
`CASS_RAW_MIRROR=0` (or `false`, `no`, `off`) to stop capturing altogether.
Indexing and search are unchanged, and existing captures stay until you prune
them. `cass doctor` reports `raw_mirror_capture_disabled` and warns about what is
given up: a session file its provider later deletes survives only in the
archive DB.
With a selector, `--max-size` measures unique blobs in that selection. Shared
blobs still referenced outside it and orphan blobs without source provenance
remain protected. The JSON plan records the selectors and `scope_blob_bytes`.

Large mutable sources are stored as content-addressed chunks: JSONL and
NDJSON transcripts of 256 KiB or more in 256 KiB chunks, and other sources of
8 MiB or more, such as SQLite stores, in 4 MiB chunks. A growing transcript
reuses every unchanged complete chunk, so an index run after an append stores
only its changed tail chunk and a manifest, and SQLite sources reuse unchanged
4 MiB byte regions. New chunks use zstd when it reduces their stored size.
Chunks that do not shrink are stored as-is. Existing whole-blob and plain
chunked captures remain readable. `cass doctor --json` reports `storage_kind`,
`chunk_count` and the full-source digest, and verifies every referenced chunk
before treating a snapshot as recovery authority.

`CASS_RAW_MIRROR_MAX_BYTES` defaults to 8 GiB and counts stored file bytes,
including manifests and capture caches. `CASS_RAW_MIRROR_MIN_FREE_BYTES`
defaults to 2 GiB of free disk space. A searchable archive can still lack raw
copies. Check `raw_mirror_capture` in `cass status --json`, `cass health --json`
or `cass doctor check --json`. The current configuration and the last recorded
run are separate. Raising the limit leaves the previous pause visible until
a later run updates the receipt.

`last_run.skipped_sources` counts distinct sources refused at least once.
`skipped_source_bytes` sums their logical sizes at first refusal, using only
the admitted prefix for a growing transcript. A null total is unknown.
Incomplete observations give lower bounds. `requested_reservation_bytes`
includes retries and allocation overhead. A later retry can succeed, so use
doctor's coverage report to check which sources still lack recovery copies.
Size the mirror for protected captures plus expected changes between retention
runs. When the latest protected copies alone exceed the cap, pruning older
copies may still leave capture paused. Verify recovery coverage before
removing any original transcripts.

#### Configuration File

Sources are configured in the platform config directory (Linux: `~/.config/cass/sources.toml`, macOS: `~/Library/Application Support/cass/sources.toml`):

```toml
[[sources]]
name = "laptop"
type = "ssh"
host = "user@laptop.local"
paths = ["~/.claude/projects", "~/.codex/sessions"]
sync_schedule = "manual"

[[sources]]
name = "workstation"
type = "ssh"
host = "dev@work.example.com"
paths = ["~/.claude/projects"]
sync_schedule = "daily"

# Path mappings rewrite remote paths to local equivalents
[[sources.path_mappings]]
from = "/home/dev/projects"
to = "/Users/me/projects"

# Agent-specific mappings
[[sources.path_mappings]]
from = "/opt/work"
to = "/Volumes/Work"
agents = ["claude_code"]
```

**Configuration Fields:**
| Field | Description |
|-------|-------------|
| `name` | Friendly identifier (becomes `source_id`) |
| `type` | Connection type: `ssh` or `local` |
| `host` | SSH host (`user@hostname`) |
| `paths` | Paths to sync (supports `~` expansion) |
| `sync_schedule` | `manual`, `hourly`, or `daily`. Only the jobs installed by `cass schedule install` run it; without them it is a label and syncs happen when you run `cass sources sync` |
| `path_mappings` | Rewrite remote paths to local equivalents |

#### CLI Commands

```bash
# List configured sources
cass sources list [--verbose] [--json]

# Add a new source
cass sources add <user@host> [--name <name>] [--preset macos-defaults|linux-defaults] [--path <path>...] [--no-test] [--json]

# Set how often `cass schedule install` jobs sync a remote source (default: manual)
cass sources schedule <name> <manual|hourly|daily> [--json]

# Remove a source
cass sources remove <name> [--purge] [-y]

# Check connectivity and config
cass sources doctor [--source <name>] [--json]

# Sync sessions
cass sources sync [--source <name>] [--no-index] [--verbose] [--dry-run] [--json]
```

#### Read-Only (rrsync) Remotes

A key restricted in the remote's `authorized_keys` to `command="rrsync -ro /home/user",restrict` works: `cass sources sync` retries without `--secluded-args` (which rrsync refuses), and the connectivity check in `sources add` and `sources doctor` runs `true`, the one non-rsync command rrsync allows. Three things differ from an unrestricted key:

- Write remote paths without `~`. cass expands `~` by asking the remote shell for `$HOME`, and rrsync refuses that.
- rrsync anchors every path at its directory. With `rrsync -ro /home/user`, configure `/.claude/projects` (served as `/home/user/.claude/projects`); `/home/user/.claude/projects` would be served as `/home/user/home/user/.claude/projects`. Paths containing `..` are refused.
- Tailscale SSH authenticates through the tailnet, not `authorized_keys`, so a forced command does not restrict a Tailscale SSH session. Use a regular sshd for a read-only key.

#### Excluding Noisy Agent Harnesses

If one harness is generating mostly junk or looped output, you can disable it persistently even if its files remain on disk:

```bash
# Inspect current include/exclude state
cass sources agents list --json

# Stop future indexing and retain the conversations already archived
cass sources agents exclude openclaw --keep-indexed-data

# To re-enable it later, run this separately
# cass sources agents include openclaw
```

`cass` stores this preference in `sources.toml` (`~/.config/cass/sources.toml` on Linux, `~/Library/Application Support/cass/sources.toml` on macOS). New scans, syncs, and watcher processes read the saved exclusion.

By default, `cass sources agents exclude <agent>` also removes already archived local data for that agent and rebuilds the lexical index so the exclusion frees space instead of only blocking future imports.

A purging exclusion requires exclusive access to the selected archive and search data. If an indexer, watcher, or maintenance operation already holds that access, the command exits with code 7 and leaves configuration and archive data unchanged. Stop the active process, then retry the exclusion. Once admitted, the command retains exclusive access through deletion and publication of the rebuilt lexical index.

The scope is the entire connector, including named agents such as
`openclaw/alice` and `openclaw/bob`. Re-enabling the connector allows future
imports. It cannot recover a purged conversation whose source is gone.
`exclude` rejects qualified names. On v0.12.0, `forget --agent` alone
cannot preview a named-agent deletion. If you need to preserve other
agents in a shared store, leave the connector and its archive intact.

`--keep-indexed-data` saves only the configuration change and can run while
indexing is active. Restart any running watcher for the change to take effect.

#### Sync Engine Internals

The sync engine uses rsync over SSH for efficient delta transfers and falls back to other transports when rsync is unavailable:

**Transfer Methods** (auto-detected):
| Method | When Used | Characteristics |
|--------|-----------|-----------------|
| **rsync** | rsync available on both ends | Delta transfers, compression, progress stats |
| **WSL rsync** | Windows without native rsync, WSL with rsync installed | Runs `wsl rsync` |
| **scp** | rsync unavailable | Full file copies through the system `scp`, inheriting the OpenSSH agent, keys and `~/.ssh/config` |
| **SFTP** | the fallbacks above unavailable | Full file transfers via the SSH native protocol |

**Safety Guarantees**:
- **Additive-only syncs**: rsync runs WITHOUT `--delete`, so remote deletions never propagate locally.
- **Local copies follow the remote**: rsync runs with `-a` and without `-u`, so a local mirror file that differs from the remote is overwritten, even when the local copy is newer. The mirror is a copy of the remote, not a place to edit sessions.
- **Interrupted transfers resume**: `--partial` keeps a partly transferred file under its final name so the next sync continues it. A failed sync can therefore leave a truncated file until the next sync completes.

**Transfer Configuration**:
| Setting | Default | Purpose |
|---------|---------|---------|
| Connection timeout | 10s | Fail fast on unreachable hosts |
| Transfer timeout | 300 s of I/O inactivity | rsync `--timeout` aborts a transfer that stalls this long; there is no wall-clock limit on a transfer that keeps moving |
| Compression | Enabled | Reduce bandwidth for text-heavy sessions |
| Partial transfers | Enabled | Resume interrupted syncs |

**rsync Flags Used**:
```
-avz --links --safe-links --stats --partial [--protect-args | --secluded-args] --timeout 300 \
  -e "ssh [-F $CASS_SSH_CONFIG] -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o StrictHostKeyChecking=yes"
```
Where `-avz` = archive mode + verbose + compression. `--protect-args`/`--secluded-args` is auto-detected per remote rsync version (omitted when the remote rejects it), and `--timeout` carries the transfer timeout in seconds. `StrictHostKeyChecking=yes` means a host whose key is not already in `known_hosts` fails with "Host key verification failed". Connect once with plain `ssh <host>` and accept the key, or add it with `ssh-keyscan`, before the first sync.

**Data Flow**:
```
Remote: ~/.claude/projects/
    ↓ (rsync over SSH)
Local: ~/.local/share/coding-agent-search/remotes/<source>/mirror/<path>_<hash>/
    ↓ (connector scan)
Index: agent_search.db + index/v9-quill/
```

Where `<path>` is a filesystem-safe version of the remote path (e.g. `.claude_projects`), and `<hash>` is an FNV-1a hash of the original path in hex, so `foo/bar` and `foo_bar` never collide.

Sessions from remotes are indexed alongside local sessions, with provenance tracking to identify origin.

#### Path Mappings

When viewing sessions from remote machines, workspace paths may not exist locally. Path mappings rewrite these paths so file links work on your local machine:

```bash
# List current mappings
cass sources mappings list laptop

# Add a mapping
cass sources mappings add laptop --from /home/user/projects --to /Users/me/projects

# Test how a path would be rewritten
cass sources mappings test laptop /home/user/projects/myapp/src/main.rs
# Output: /Users/me/projects/myapp/src/main.rs

# Agent-specific mappings (only apply for certain agents)
cass sources mappings add laptop --from /opt/work --to /Volumes/Work --agents claude_code,codex

# Remove a mapping by index
cass sources mappings remove laptop 0
```

#### TUI Source Filtering

In the TUI, filter sessions by origin:
- **F11**: Cycle source filter (all → local → remote → all)
- **Shift+F11**: Open source filter menu to select specific sources

Remote sessions display with a source indicator (e.g., `[laptop]`) in the results list.

#### Provenance Tracking

Each conversation tracks its origin:
- `source_id`: Machine identifier (e.g., "laptop", "workstation")
- `origin_kind`: `local` or `remote`
- `origin_host`: the remote host label, absent for local sessions
- `workspace_original`: Original path on the remote machine (before path mapping)

`--fields provenance` selects exactly `source_id`, `origin_kind` and `origin_host`.

These fields appear in JSON/robot output and enable filtering:
```bash
cass search "auth error" --source laptop --json
cass timeline --since 7d --source remote
cass stats --by-source
```

## 🤖 AI / Automation Mode

`cass` is purpose-built for consumption by AI coding agents—not just as an afterthought, but as a first-class design goal. When you're an AI agent working on a codebase, your own session history and those of other agents become an invaluable knowledge base: solutions to similar problems, context about design decisions, debugging approaches that worked, and institutional memory that would otherwise be lost.

### Why Cross-Agent Search Matters

Imagine you're Claude Code working on a React authentication bug. With `cass`, you can instantly search across:
- Your own previous sessions where you solved similar auth issues
- Codex sessions where someone debugged OAuth flows
- Cursor conversations about token refresh patterns
- Aider chats about security best practices

This cross-pollination of knowledge across different AI agents is transformative. Each agent has different strengths, different context windows, and encounters different problems. `cass` unifies all this collective intelligence into a single, searchable index.

### Self-Documenting API

`cass` teaches agents how to use it—no external documentation required:

```bash
# First-stop capability contract for agents
cass triage --json
cass capabilities --json
# → {"version": "...", "workflows": [...], "mistake_recoveries": [...], "commands": [...], "exit_codes": [...], "env_vars": [...]}

# Full API schema with argument types, defaults, and response shapes
cass introspect --json

# Topic-based help optimized for LLM consumption
cass robot-docs commands # All commands and flags
cass robot-docs schemas # Response JSON schemas
cass robot-docs examples # Copy-paste invocations
cass robot-docs exit-codes # Error handling guide
cass robot-docs guide # Quick-start walkthrough
```

### Forgiving Syntax (Agent-Friendly Parsing)

AI agents sometimes make syntax mistakes. `cass` aggressively normalizes input to maximize acceptance when intent is clear:

| What you type | What `cass` understands | Correction note |
|---------------|------------------------|-----------------|
| `cass -robot --limit=5` | `cass --robot --limit=5` | Single-dash long flags normalized |
| `cass --Robot --LIMIT 5` | `cass --robot --limit 5` | Case normalized |
| `cass search "auth" --max_results 5` | `cass search "auth" --limit 5` | Snake-case long flag normalized before alias recovery |
| `cass find "auth"` | `cass search "auth"` | `find`/`query`/`q` → `search` via alias table |
| `cass --robot-docs` | `cass robot-docs` | Flag-as-subcommand detected |
| `cass commands --json` | `cass robot-docs commands` | Robot-docs topic shorthand detected |
| `cass schemas --json` | `cass robot-docs schemas` | Robot-docs topic shorthand detected |
| `cass ready --json` | `cass triage --json` | One-shot triage alias |
| `cass preflight --json` | `cass triage --json` | One-shot triage alias |
| `cass --json` | `cass triage --json` | Top-level robot request defaults to safe preflight |
| `cass --robot` | `cass triage --json` | Top-level robot request defaults to safe preflight |
| `cass --json search "auth"` | `cass search "auth" --json` | Leading structured flag moved to the robot-capable subcommand |
| `cass --robot status` | `cass status --json` | Leading robot flag canonicalized to JSON output |
| `cass answer "auth" --json` | `cass pack "auth" --json` | Cited-handoff aliases normalized to answer pack |
| `cass why auth failed --json --max-evidence 3` | `cass pack "auth failed" --json --max-evidence 3` | Question/RC prompt aliases normalized to answer pack |
| `cass auth failed --json --max-evidence 3` | `cass pack "auth failed" --json --max-evidence 3` | Bare robot queries with pack-only flags become answer packs |
| `cass search auth failed --json --max-evidence 3` | `cass pack "auth failed" --json --max-evidence 3` | Explicit robot search with pack-only flags becomes an answer pack |
| `cass html-export session.jsonl --json` | `cass export-html session.jsonl --json` | Reversed HTML export aliases normalized to the archive exporter |
| `cass current --json` | `cass sessions --current --json` | Current-session shorthand normalized to session discovery |
| `cass sessions current --json` | `cass sessions --current --json` | Positional `current` accepted as the sessions current flag |
| `cass search --query "auth" --json` | `cass search "auth" --json` | Named query option converted to required positional query |
| `cass search --q "auth" --json` | `cass search "auth" --json` | Short/familiar query aliases converted to required positional query |
| `cass search auth error --json` | `cass search "auth error" --json` | Adjacent unquoted query words folded into one search |
| `cass auth error --json` | `cass search "auth error" --json` | Unquoted robot-mode query words folded into search |
| `cass search --agent codex --limit 5 auth error --json` | `cass search "auth error" --agent codex --limit 5 --json` | Query moved before leading search filters |
| `cass view --path session.jsonl --line 42 --json` | `cass view session.jsonl --line 42 --json` | Named path option converted to required positional path |
| `cass view session.jsonl --line-number 42 --json` | `cass view session.jsonl --line 42 --json` | Legacy alias for `--line`; still reads raw file line 42 |
| `cass view session.jsonl line_number=42 --json` | `cass view session.jsonl --message-index 42 --json` | A pasted search-hit field selects canonical message 42, not raw line 42 |
| `cass view source_path=session.jsonl source_id=local line_number=42 --json` | `cass view session.jsonl --source local --message-index 42 --json` | Search hit field bundle accepted as a follow-up command (add `conversation_id` when the file holds several conversations) |
| `cass search "auth" --format json` | `cass search "auth" --robot-format json` | Familiar format spelling converted to robot format |
| `cass search "auth" --output json` | `cass search "auth" --robot-format json` | Familiar output spelling converted to robot format |
| `cass help search --json` | `cass robot-docs commands` | Structured help intent routed to the machine-readable command reference |
| `cass --format json status` | `cass status --robot-format json` | Leading format request moved to the target subcommand |
| `cass search "auth" --max-results 5` | `cass search "auth" --limit 5` | Result-count alias converted to canonical limit |
| `cass search "auth" -n 5` | `cass search "auth" --limit 5` | Familiar short count flag converted to canonical limit |
| `cass search "auth" --last 7 --before now` | `cass search "auth" --since -7d --until now` | Familiar time-window aliases converted to canonical filters |
| `cass search "auth" last=7d before=now` | `cass search "auth" --since -7d --until now` | Bare time-window assignments converted to canonical filters |
| `cass search "auth" --provider codex` | `cass search "auth" --agent codex` | Provider/tool/connector aliases converted to canonical agent filter |
| `cass search "auth" provider=codex` | `cass search "auth" --agent codex` | Bare provider assignment converted to canonical agent filter |
| `cass search auth provider codex limit 5` | `cass search auth --agent codex --limit 5` | Bare filter key/value pairs after a query converted to canonical flags |
| `cass search --limt 5` | `cass search --limit 5` | Flag typos within Levenshtein distance ≤2 corrected |

The CLI applies multiple normalization layers:
1. **Typo correction**: when parsing fails, long flag names within Levenshtein distance 2 of a known flag are corrected (e.g. `--limt` → `--limit`), and a first word within distance 2 of a subcommand is corrected to it (e.g. `serach` → `search`). A word that already names a subcommand is never changed, so `cass status --jsn` runs `status --json`. `forget` and `upgrade` are reached only by exact spelling.
2. **Case normalization**: `--Robot`, `--LIMIT` → `--robot`, `--limit`
3. **Snake-case flag recovery**: `--max_results`, `--data_dir`, and other known snake_case long flags become canonical kebab-case before alias recovery runs
4. **Single-dash recovery**: `-robot` → `--robot` (common LLM mistake)
5. **Subcommand aliases**: `ready`/`preflight` → `triage`; `find`/`query`/`q`/`grep`/`lookup` → `search`; `session` → `sessions`; `answer`/`evidence`/`bundle`/`handoff`/`why`/`explain`/`rca`/`root-cause`/`rootcause`/`summarize`/`summarise` → `pack`; `html-export`/`html_export`/`exporthtml` → `export-html`; `ls`/`list`/`info`/`summary` → `stats`; `st`/`state` → `status`; `reindex`/`idx`/`rebuild` → `index`; `show`/`get`/`read` → `view`; `diagnose`/`debug`/`check` → `diag`; `caps`/`cap` → `capabilities`; `inspect`/`intro` → `introspect`; `docs`/`help-robot`/`robotdocs` → `robot-docs`
6. **Robot-docs topic shorthands**: non-command topics such as `commands`, `schemas`, `examples`, `exit-codes`, and `quickstart` become `robot-docs <topic>` instead of falling through to search; command topics such as `doctor` and `sources` use structured help (`cass help doctor --json`, `cass sources --help --json`). Bare `cass guide` is reserved for the guided-operations planner; use `cass robot-docs guide` for the robot-docs walkthrough.
7. **Root robot default**: `cass --json`, `cass --robot`, or `cass --robot-format json` with no subcommand runs read-only `triage`
8. **Leading structured flag recovery**: `--json`/`--robot` before a robot-capable subcommand is moved onto that subcommand
9. **Named positional recovery**: `--query`/`--q`/`--text`/`--pattern` for search/pack and `--path`/`--source-path`/`--file`/`--session` for drill-down/export commands become the required positional argument
10. **Multi-word query recovery**: adjacent unquoted query words after `search`/`pack` become one query positional
11. **Structured format recovery**: `--format json|jsonl|compact|sessions|toon`, `--output json|jsonl|compact|sessions|toon`, and `--output-format ...` are accepted as `--robot-format ...` on robot-capable commands; `export --format ...` and `export --output <file>` keep their export meanings
12. **Structured help recovery**: `help --json`, `help commands --json`, and `search --help --json` route to `robot-docs guide` / `robot-docs commands`; plain `--help` stays native clap help
13. **Result-count aliases**: `--max-results`, `--num-results`, `--results`, `--count`, `--top-k`, and `-n` become `--limit` on commands with result limits
14. **Time-window aliases**: `--last 7`, `--before now`, `last=7d`, and `before=now` become canonical `--since`/`--until` filters
15. **Provider aliases**: `--provider`, `--tool`, `--connector`, and matching assignments become canonical `--agent` filters on search-like commands
16. **Bare option pairs**: after at least one search/pack query word, `provider codex`, `limit 5`, and `last 7d` become canonical filter flags before the remaining words are folded into the query
17. **Pack-intent recovery**: a bare robot query or explicit structured-output `search` with pack-only flags such as `--max-evidence`, `--max-sessions`, or `--freshness-policy` becomes `pack`, not implicit or explicit `search`
18. **Drill-down line aliases**: `--line-number`, `--line_number` and `line=42` become `--line` (a raw file line)
19. **Search-hit fields**: `line_number=42` pasted from a search hit becomes `--message-index 42` (the canonical message ordinal the hit names), and a `source_path=... source_id=... line_number=...` bundle becomes the canonical path, `--source` and `--message-index` form for follow-up `view`/`expand` commands
20. **Leading-filter query recovery**: if a search/pack query comes after leading options, the query is moved back to the required positional slot
21. **Implicit robot search**: unquoted top-level words with an explicit robot/JSON output request become a `search` query unless they look like a subcommand typo
22. **Current-session shorthand**: `current`, `current-session`, and `sessions current` become `sessions --current`
23. **Global flag hoisting**: Position-independent flag handling

When corrections are applied, `cass` emits a teaching note to stderr so agents learn the canonical syntax. In robot/JSON mode the same information is emitted as one `note: auto-corrected: <note>` line per correction on stderr (at most two: the normalization note and the typo-recovery note), so stdout stays data-only. Robot-mode notes are printed only when the command succeeds; a failing command's stderr is its single JSON error envelope. The same notes appear in search output under `_meta.effective.auto_corrections` with `--robot-meta`.

### Structured Output Formats

Every command supports machine-readable output:

```bash
# Pretty-printed JSON (default robot mode)
cass search "error" --robot

# Streaming JSONL: one hit per line. Add --robot-meta to prepend a
# {budget, _meta} header line (elapsed_ms, next_cursor, state, index_freshness).
# The header also appears without --robot-meta when the search timed out
# (budget.timed_out), returned did-you-mean suggestions, --aggregate or --explain.
cass search "error" --robot-format jsonl               # hits only
cass search "error" --robot-format jsonl --robot-meta  # 1 _meta header + hits

# Compact single-line JSON (minimal bytes)
cass search "error" --robot-format compact

# Include performance metadata
cass search "error" --robot --robot-meta
# → { "hits": [...], "_meta": { "elapsed_ms": 12, "cache_hit": true, "wildcard_fallback": false, "lexical_degrade_reason": null, ... } }
#   lexical_degrade_reason is "query_fuel_exhausted" when a hybrid search dropped its
#   lexical leg because Quill's query fuel ran out (see CASS_QUILL_QUERY_FUEL_BUDGET)

# What the search actually ran (--robot-meta): check this instead of trusting the flags
cass search "error" --robot --robot-meta --days 7 | jq '._meta.effective'
# → { "command": "search", "query": "error",
#     "query_structure": "error",           // how the engine groups operands: `a OR b c` -> "a OR (b AND c)"
#     "query_recoveries": [],               // e.g. "1 unclosed '(' closed at the end of the query"
#     "db_path": "/home/you/.local/share/coding-agent-search/agent_search.db",
#     "db_path_source": "default",          // --db | env:CASS_DB_PATH | --data-dir | env:CASS_DATA_DIR | env:XDG_DATA_HOME | default
#     "time_window": { "since_ms": 1758067200000, "since_from": "--days 7", "until_ms": null, "until_from": null },
#     "filters": { "agents": [], "workspaces": [], "source": "all", "sessions_from_paths": null },
#     "rerank_requested": false,
#     "auto_corrections": [] }              // each argv correction, worded like its stderr note
#   Search adds reranker_id only after applying the complete score set.
#   A missing model or an expired budget can leave rerank_requested true
#   without reranker_id. Timing includes failed attempts.
#   For completed semantic work, embedder_id and embedding_fingerprint
#   identify the query embedder and SHA-256 of its identity bundle when available.
#   `cass pack "error" --json` carries the shared interpretation in
#   `_meta.effective` ("command": "pack", without search-only model or daemon fields),
#   with home-directory paths, private hosts and secrets redacted like the rest
#   of the pack (the db_path above reads "[REDACTED_PATH]/agent_search.db").

# Per-hit trust verdict (advisory; --robot-meta only)
cass search "error" --robot --robot-meta
# Each hit then carries a metadata-only `trust` block:
#   "trust": {
#     "schema_version": 1,
#     "trust_tier": "unverified",     // trusted | likely | unverified | stale | failed
#     "confidence": "medium",         // low | medium | high
#     "provenance_refs": [],          // e.g. ["commit:ab0d12ef90ab", "bead:xyz", "release:v0.6.15"]
#     "stale_reason": "aged_out",     // present only when not fully trusted
#     "recommended_followup": "..."   // advisory next step (never a destructive command)
#   }
```

**How agents should branch on `trust_tier`** (relevance is not correctness — a
hit can be a landed fix or a failed attempt):

| `trust_tier` | Meaning | What to do |
|--------------|---------|------------|
| `trusted` | Landed and backed by claim-specific proof (schema-defined in `trust_scoring`; live search/pack correlation retains `proof_debt` -> `likely` until claim-specific proof is supplied) | Safe to reuse |
| `likely` | Has provenance (commit/closed bead/release) with `proof_debt` (not claim-proof-pinned) | Confirm via the cited ref first |
| `unverified` | Relevant but no provenance link, or lexical-only corroboration | Corroborate before reuse |
| `stale` | Aged out (`aged_out` in live search; `superseded_by_newer` is schema-defined when supersession markers are supplied) | Prefer a newer result |
| `failed` | A failed/reverted attempt (`failed_attempt`, schema-defined when explicit failure markers are supplied) | Do not reuse |

The verdict is **advisory metadata only** — it never changes result ordering.
It is derived from metadata-only signals (recency, source health, realized
search mode, cwd-relative workspace match, and — opportunistically — linked
commit/bead/release provenance); it carries no raw session text. Live `cass search`
and `cass pack` correlation currently emits `likely`, `unverified`, and `stale`
(with `stale_reason` values `aged_out`, `source_unhealthy`, `workspace_mismatch`,
`proof_debt`, `lexical_only`, or `corroboration_needed`), while `trusted` and
`failed` remain in the schema v1 `TrustTier` vocabulary for explicit proof or
failure inputs. The same `trust` block is attached to `cass pack` evidence.
Branch on `trust_tier` and `stale_reason`, not on `confidence` alone.

Provenance correlation is **project-scoped and explicit-reference anchored**:
for a hit from the project you are running `cass` in now, cass links it to a
closed bead or commit only when the hit's own indexed text references a known
identifier (`bead:<id>` or `commit:<sha>`), joined against that project's local
beads and git history. A linked commit's containing release is resolved from
Git. Release containment preserves provenance but does not establish proof of
the excerpt's claim: a landed commit remains `proof_debt` and cannot become
`trusted` from this correlation alone. A temporal or
workspace coincidence is never enough, so an unrelated conversation never
inherits another's trust. Off-project hits report `workspace_mismatch`, and a
hit whose local source file no longer exists on disk reports `source_unhealthy`
(archive-only) instead of overtrusting a dead path.

```bash
# Deterministic answer pack for handoff prompts
cass pack "why did checkout fail" --robot --max-tokens 12000 --limit 40

# Freshness-sensitive pack: fail if selected evidence is outside the window
cass pack "checkout timeout after redirect" --robot \
  --freshness-policy strict --freshness-window-seconds 604800 \
  --max-tokens 12000 --require-evidence

# Token-budgeted pack for pasting into another agent
cass pack "checkout timeout after redirect" --robot \
  --max-tokens 4000 --max-evidence 8 --max-sessions 3 --max-excerpt-chars 600

# Pipeline from broad search to a bounded cited handoff
cass search "checkout timeout" --robot-format sessions \
  | cass pack "checkout timeout root cause" --robot --sessions-from -
```

**Design principle**: stdout contains only parseable JSON data; all diagnostics, warnings, and progress go to stderr.

Use `search` when you are still exploring candidate sessions. Use `pack` when
you need a compact, cited, extractive artifact to hand to another agent or a
human operator. Use `status`/`health` before trusting freshness-sensitive output,
and use `doctor` only for diagnostics or safe repair workflows. Use
`export-html` when you need a full browsable session archive; packs are
token-budgeted evidence bundles, not full exports and not external
summarization.

When the top hit is a decision question, `pack` checks for an explicit, on-topic
decision immediately following that question. It also checks sessions containing
the identical question. The question's own answer takes precedence. When other
sessions give conflicting answers, their replies do not displace the question.
A qualifying reply keeps its original citation. This works with
`--max-evidence 1` and recognizes English decision language.

For up to 32 retrieved messages, `pack` can read the immediately following
canonical message even when a quoted query matched only the question. It verifies
the original message and conversation, keeps every search filter, and excludes
context bodies larger than 128 KiB. These additional candidates do not displace
the original retrieval slots or compete as ordinary search hits: only a qualifying
decision reply can be selected, with citation `match_type: "answer_context"`.
If this optional archive read fails, the pack keeps its ranked search evidence and
reports `answer_context_unavailable`; privacy refusals still stop output.

Pack robot output includes `health`, `freshness`, `privacy`, and `warnings`.
Warnings such as `privacy_redactions_applied`, `semantic_fallback_lexical`,
or `no_evidence_found` are data, not prose; branch on the JSON fields before
copying the pack into another tool. Stale selected evidence is structural:
inspect `freshness.stale_evidence_count`.

Packs exclude injected skill payloads by default. Add `--include-skill-content`
to include them explicitly; credential redaction still applies.
`privacy.skill_content_included` reports whether the selected evidence includes
skill payloads, including after token-budget trimming.

### Swarm Operations Workflow

Use the swarm surfaces when multiple agents are sharing one repo and you need a
single read-only view before claiming work:

```bash
# Current shared-work snapshot; does not claim, reopen, release, or run builds
cass swarm status --json

# Advisory packet for one bead; still create real reservations and Beads updates yourself
cass swarm work-packet --json --bead coding_agent_session_search-example

# Find prior messages that mention this exact Bead in the indexed workspace
cass swarm context-pack --json --bead coding_agent_session_search-example \
  --workspace "$(pwd)" --source local --max-tokens 1200 --timeout 5000

# Coordination hygiene check before closeout or takeover review
cass swarm lint --json --bead coding_agent_session_search-example

# Read-only sibling dependency drift sentinel
cass swarm dependency-drift --json
```

`context-pack` requires both a Bead ID and an exact workspace for a live
search. The default source ID is `local`. It checks up to 32 lexical hits
against the current archive, excluding child IDs and messages flagged by
the redaction policy. It never refreshes an index or loads a semantic model.
Each selected `citation` identifies a source, conversation and one-based
message. To reopen it, match those fields against `source_id`,
`conversation_id` and `line_number` in a local search of the same archive,
then use that hit's source path and `view --message-index`. The shared
context pack omits filesystem paths.

A successful search with no exact mentions reports zero candidates.
Missing scope, unavailable data or an expired deadline returns `partial`
with a null candidate count and a reason in `degradation.reason`.
An unverified hit or reaching the 32-hit limit makes the result partial
even when other citations pass. In those cases the count covers only
verified matches in the bounded search.

`swarm status`, `swarm work-packet`, `swarm lint`, `swarm evidence`,
`swarm proof-debt` and `swarm failure-patterns` collect the same bounded
read-only Git state and Beads exports when run from the repository root
without a fixture. Git uses
porcelain-v2 with optional locks disabled. Beads uses `br --no-db` (0.6.x or 0.7.x), so its
JSONL snapshot is explicitly partial: unexported database changes may exist.
Recheck Beads and reservations before claiming work. Child commands share a
single 15-second request budget and each has an 8 MiB output cap; Beads categories
cap at 512 issues.
Failures report unavailable providers and unknown summary counts, not zero work.
RCH contributes aggregate active/queued job counts, fleet slots and posture from
`rch status --json` (API 1.0, schema 1.0.0). Responses older than 60 seconds or
more than 5 seconds in the future are unavailable. Worker addresses, commands
and job details are omitted. This provider remains partial: local Cargo/CPU
state and build admission are unknown, even when RCH reports no active jobs.
Agent Mail roster and reservation reads are opt-in: set `CASS_SWARM_AGENT_MAIL_URL`
to the server's HTTP MCP endpoint and, if required, `CASS_SWARM_AGENT_MAIL_TOKEN`.
The reader uses only `resources/read`, never a local database fallback or inbox
read. Mail shares the total request budget with a 3-second cap of its own;
responses are capped at 8 MiB, rosters at 512 agents, and full 250-row reservation
pages are refused. The total reservation count remains unknown; source metadata
reports only the observed active count. Activity and expiry use
the observation time. Task descriptions, reservation reasons and message bodies
are omitted. These observations do not authorize claims or establish proof.
CASS evidence remains unwired. Live lint marks itself partial and adds an
`agent-mail-unavailable` advisory whenever Agent Mail messages are not
collected. Fixture selection (`--fixture <file>` or `--fixture-dir <dir>
--fixture-id <id>`) retains deterministic behavior; `swarm dependency-drift`
also has a live path.

`swarm status` composes Beads, Agent Mail metadata, git state, rch/build
pressure, cass health/status, and proof references. Stale candidates are
advisory only: coordinate through Beads and Agent Mail before reopening,
force-releasing, or taking over work. Suggested commands are robot-safe
templates, not automatic actions.

The TUI's Swarm tab shows the same live payload for the directory the TUI was
started in. Open it from the command palette (`Ctrl+P`, "Swarm operations
cockpit") or by clicking its tab; it has no direct key. Entering the tab
starts one background read with this collector;
until it lands, every count shows as `?`. Counts of providers that could not
be read stay `?`, never zero. `r` reads again. Rendering never runs a provider
read.

`swarm dependency-drift` reads `Cargo.toml` and optional sibling checkouts to
report manifest pins, local HEAD/dirty state, strict validation commands, and
release-risk recommendations. It does not fetch remotes, edit manifests, run
builds, update Beads, send Agent Mail, delete files, or mutate git state.

When status points at prior evidence, use `cass pack "query" --robot` to create
a bounded cited handoff for another agent. Packs complement the cockpit; they do
not replace Beads for ownership, Agent Mail for coordination, or rch for proof
commands.

### Token Budget Management

LLMs have context limits. `cass` provides multiple levers to control output size:

| Flag | Effect |
|------|--------|
| `--fields minimal` | Only `source_path`, `line_number`, `agent`, `source_id`, `conversation_id` |
| `--fields summary` | `minimal` plus `title`, `score` |
| `--fields score,title,snippet` | Custom field selection |
| `--max-content-length 500` | Truncate long fields (UTF-8 safe, adds "...") |
| `--max-tokens 2000` | Soft budget (~4 chars/token); adjusts truncation dynamically |
| `--limit 5` | Cap number of results |
| `cass pack "query" --robot` | Build a cited handoff pack from selected search evidence |
| `pack --max-tokens N` | Set the pack planner's soft budget |
| `pack --max-evidence N` | Cap evidence items selected into the pack |
| `pack --max-sessions N` | Limit how many sessions can contribute evidence |
| `pack --max-excerpt-chars N` | Shorten each cited excerpt before token estimation |
| `pack --fields summary` | Return top-level summary fields for a smaller JSON envelope |
| `pack --field-mask minimal\|standard\|full` | Select a documented pack projection; `--fields` accepts the same presets |
| `pack --freshness-policy strict --freshness-window-seconds N` | Reject stale evidence instead of silently mixing it into a pack |
| `pack --sessions-from FILE` | Restrict pack evidence to newline-delimited session paths; use `-` for stdin |

Truncated fields include a `*_truncated: true` indicator so agents know when they're seeing partial content.

Contributor verification for docs or contract changes should use `rch`, for example:

```bash
rch exec -- env CARGO_TARGET_DIR=${TMPDIR:-/tmp}/rch_target_cass_answer_pack_docs \
  cargo test --test golden_robot_docs
```

### Error Handling for Agents

Errors are structured, actionable, and include recovery hints. A real sample from `cass search foo --robot` against a fresh data dir:

```json
{
  "error": {
    "code": 3,
    "kind": "missing-index",
    "message": "cass has not been initialized in <data_dir> yet, so search cannot run until the first index completes.",
    "hint": "Run 'cass index --full' once to discover local sessions and build the initial archive.",
    "retryable": true
  }
}
```

**Kind names** are kebab-case (e.g. `missing-index`, `missing-db`, `semantic-unavailable`, `embedder-unavailable`, `ambiguous-source`, `timeout`, `config`, `lock-busy`). Agents that branch on `err.kind` should treat them as stable identifiers. The full set (about 90 kinds) is defined in `src/model/cli_error_kind.rs`; the canonical way to discover a kind programmatically is to trigger the condition and inspect `err.kind` from the JSON envelope.

**Exit codes** follow a semantic convention:
| Code | Meaning | Typical action |
|------|---------|----------------|
| 0 | Success | Parse stdout |
| 1 | Health check failed | Run `cass index --full` |
| 2 | Usage error | Fix syntax (hint provided) |
| 3 | Index/DB missing | Run `cass index --full` (retryable: true) |
| 4 | I/O failure or unsafe operation refused (not a network code) | Branch on `err.kind`: fix path/permissions/space for `io`/`output-not-writable`; follow the hint for `refused-unsafe` |
| 5 | Data corruption, or maintenance required | Inspect `cass health --json` / `cass status --json` / `cass doctor --json` and follow `recommended_action`: usually rebuild derived assets (`maintenance-required`, `checkpoint_incomplete` start that rebuild themselves); only a canonical-archive failure needs repair or restore |
| 6 | Required input missing (password, resume command) | Supply the input (e.g. `--password-stdin`) and rerun |
| 7 | Lock/busy | Retry later |
| 8 | Partial result (`sources sync` only: some sources had path failures) | Inspect per-path errors in the JSON output and retry the failed sources |
| 9 | Unknown error | Check `retryable` flag |
| 10 | Config / timeout | Depends on `err.kind` |
| 11 | Config validation | Fix config |
| 12 | Source / SSH | Check remote host |
| 13 | Mapping / not-found | Depends on `err.kind` |
| 14 | I/O / mapping | Retry or inspect path |
| 15 | Semantic / embedder unavailable | Install model or `--mode lexical` |
| 20-21 | Model acquisition | Check `err.kind`, `err.hint` |
| 22 | I/O during model handling | Retry |
| 23 | Model download | Retry or use `--from-file` |
| 24 | I/O during model verify/install | Retry |
| 70 | `cass index` stalled and aborted (kind `index-stalled` envelope on stderr) | Inspect `cass status --json`, then rerun `cass index` |
| 130 | Interrupted (SIGINT) | Rerun; `cass sources setup --resume` continues an interrupted setup |

Structured search/pack timeouts are not exit 8: on expiry `search` and `pack` exit 0 with `{"hits": [], "budget": {"timed_out": true, "skipped_sections": [...], "recommended_next_probe": "<command>", ...}}`, and `--robot-format sessions` instead fails with exit 10, kind `timeout`. Human-readable `search --no-maintenance` and Markdown `pack` return exit 10 with timeout guidance and no result output when their configured deadline expires. Explicit `--mode semantic` also fails with exit 10, kind `timeout`, `retryable: true`, and a `semantic_budget checkpoint=...` message when the remaining budget cannot admit semantic setup or dispatch, rather than returning an empty or lexical result. Hybrid (explicit or default) instead falls back to lexical and reports `semantic_budget_limited`.

**Codes ≥ 10 are domain-specific** and the numeric value alone is ambiguous (e.g. code 10 maps to either `config` or `timeout` kinds depending on context). Agents should branch on `err.kind` from the JSON error envelope — not on the numeric code — when handling codes ≥ 10. See the Error Handling section above for the canonical `kind` list.

The `retryable` field tells agents whether a retry might succeed (e.g., transient I/O) vs. guaranteed failure (e.g., invalid path). A lexical query the engine refuses with `posting cursor invariant failed` (kind `search`, exit 9) is `retryable: false`: the same query fails the same way on the same index generation. The hint names the remedy, `cass index --full --force-rebuild`. Date-filtered searches over an index segment that holds deleted rows triggered it before frankensearch-quill 0.3.2 (GH #499).

### Session Analysis Commands

Beyond search, `cass` provides commands for deep-diving into specific sessions:

```bash
# Discover the current session for this workspace
cass sessions --current --json

# List recent sessions for a specific project
cass sessions --workspace /path/to/project --json --limit 5

# Export full conversation to shareable format
cass export /path/to/session.jsonl --format markdown -o conversation.md
cass export /path/to/session.jsonl --format json --include-tools

# Export just user prompts and assistant replies
cass export /path/to/session.jsonl --messages-only --format json
cass export /path/to/session.jsonl --messages-only -o conversation.md
cass export-html /path/to/session.jsonl --messages-only --json

# Export as self-contained HTML with encryption (recommended for sharing)
cass export-html /path/to/session.jsonl                     # To Downloads folder
printf '%s\n' "pwd" | cass export-html session.jsonl --encrypt --password-stdin
cass export-html session.jsonl --open --json                # Open in browser, JSON output

# Common agent flow: find current session, then export it
cass export-html "$(cass sessions --current --json | jq -r '.sessions[0].path')" --json

# Expand a search hit using the four values from that result
cass expand "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 5 --json
# Shows up to five stored messages on each side of the hit

# Activity timeline: when were agents active?
cass timeline --today --json --group-by hour
cass timeline --since 7d --agent claude --json
# → Grouped activity counts, useful for understanding work patterns
```

`--messages-only` is an optional export projection for Markdown, text, JSON and
HTML, including `export-html`. It keeps user prompts and assistant prose while
omitting system turns, tool calls/results, reasoning blocks and non-text
attachments. Mixed messages retain their text blocks in source order. This
option does not change canonical rows, raw mirrors, source logs or indexing
policy; it also works from an indexed conversation whose source file is gone.
It conflicts with explicit `--include-tools`, `--include-skills` and
`--include-system-reminders`. Credential redaction still applies unless
`--include-secrets` is explicitly requested.

Messages-only JSON uses an envelope with `messages` and `projection`. The
projection reports `input_records`, `retained_messages`, `omitted_records` and
`canonical_history_preserved: true`; these counts describe records, so removing
tool blocks from a retained mixed message does not add an omitted record.
Ordinary JSON exports keep their existing array shape. Every retained message
has its original zero-based `source_index`; archived messages also have their
one-based canonical `message_index` for `view --message-index` and
`expand --message-index`. Available source IDs and timestamps are preserved.
HTML JSON receipts, dry runs and explain plans include the same projection
counts, and other formats report them on stderr. A transcript containing only
omitted records produces an empty messages-only export with explicit counts.

Legacy archives sometimes retain only flattened text rather than the original
mixed content blocks. In that case the projection conservatively keeps text
before the first recognized tool or reasoning marker. This also applies to
direct OpenCode SQLite exports, whose connector supplies flattened content.
Direct OpenCode file exports preserve part boundaries and retain prose after
tool or reasoning parts. Retained JSON prefixes
carry `content_projection: "legacy-visible-prefix"`; prose interleaved after
that marker cannot be reconstructed safely. Explicit text blocks in preserved
source records are kept as written, including ordinary discussion of such
markers. Known Cline SDK archive rows without a preserved source envelope are
omitted because their flattened text has no reliable boundaries between prose,
reasoning, attachments and tool results. The omission count includes these
rows. Export titles are derived from retained prompts so an omitted tool
result cannot reappear in the title or generated filename.

### Aggregation & Analytics

Aggregate search results server-side to get counts and distributions without transferring full result data:

```bash
# Count results by agent
cass search "error" --robot --aggregate agent
# → { "aggregations": { "agent": { "buckets": [{"key": "claude_code", "count": 45}, ...] } } }

# Multi-field aggregation
cass search "bug" --robot --aggregate agent,workspace,date

# Combine with filters
cass search "TODO" --agent claude --robot --aggregate workspace
```

**Aggregation Fields**:
| Field | Description |
|-------|-------------|
| `agent` | Group by agent type (claude_code, codex, cursor, etc.) |
| `workspace` | Group by workspace/project path |
| `date` | Group by date (YYYY-MM-DD) |
| `match_type` | Group by match type (`exact`, `prefix`, `suffix`, `substring`, `wildcard`, `implicit_wildcard`); one search has one type, so this shows a single bucket unless the wildcard fallback replaced the hits |

**Response Format**:
```json
{
  "aggregations": {
    "agent": {
      "buckets": [
        {"key": "claude_code", "count": 120},
        {"key": "codex", "count": 85}
      ],
      "other_count": 15
    }
  }
}
```

Top 10 buckets are returned per field, with `other_count` for remaining items.

#### Bounded incident mining

Mine recurrent CASS operational incidents from the canonical archive without
dumping raw session text:

```bash
cass analytics incidents --limit 10 --json

# Tighten the bounded scan for automation or a very large archive
cass analytics incidents --max-sessions 500 --max-messages 50000 \
  --max-bytes 67108864 --budget-ms 5000 --json
```

The response ranks `top_sessions[]` by hit count and category breadth and keeps
the exact `conversation_id`, agent, host, `source_id`, `source_path`,
live/archive state, dominant categories, and a structured `cass view` argv.
That argv carries the effective `--db` path plus `--conversation-id`, so it
opens the exact ranked archive row even when multiple sessions share a source
path or the report used a non-default database.
`total_sessions`, `total_hits`, and `top_sessions_truncated` distinguish the
bounded ranked result from the totals observed inside the scan scope.
`discovery.partial` and `stop_reason` explicitly distinguish a bounded partial
scan from a complete scan. Counts are scoped to scanned candidates whenever the
scan is partial. `--budget-ms` is a hard wall-clock result guard around the
independently row-bounded read-only worker. If it expires before a verified
result arrives, `count_scope="no_verified_results_hard_timeout"` returns an
empty partial report instead of overstating in-flight observations. Candidate
discovery is descending archive-row keyset paging;
`--max-sessions` bounds that newest-row window before dimensional filters, so a
selective filter can truthfully return a partial empty result instead of scanning
an unbounded archive. Individual messages are inspected through a bounded 4,096-char
fragment; an oversized message returns `message-fragment-capped` rather than
claiming a complete corpus scan. Raw prompt/tool content is always suppressed; evidence carries
only BLAKE3 fingerprints and basename-redacted paths. The actionable
`source_path` remains visible solely so the returned view command works.

### Chained Search (Pipeline Mode)

Chain multiple searches together by piping session paths from one search to another:

```bash
# Find sessions mentioning "auth", then search within those for "token"
cass search "authentication" --robot-format sessions | \
  cass search "refresh token" --sessions-from - --robot

# Build a filtered corpus from today's work
cass search --today --robot-format sessions > today_sessions.txt
cass search "bug fix" --sessions-from today_sessions.txt --robot
```

**How It Works**:
1. First search with `--robot-format sessions` outputs one session path per line
2. Second search with `--sessions-from <file>` restricts search to those sessions
3. Use `-` to read from stdin for true piping

**Use Cases**:
- **Drill-down**: Broad search → narrow within results
- **Cross-reference**: Find sessions with term A, then find term B within them
- **Corpus building**: Save session lists for repeated searches

### Match Highlighting

Snippets always mark the terms the search engine matched with `**bold**`, in human-readable output and in robot/JSON output alike. The `--highlight` flag also marks the query terms' remaining literal occurrences and leaves already-marked text alone, so no term gets two pairs of marks. Only the `snippet` field is marked; `content` stays verbatim:

```bash
cass search "authentication error" --robot --highlight
# "snippet": "... **authentication** failed with **error** ..."
```

Highlighting is query-aware: quoted phrases like `"auth error"` highlight as a unit; individual terms highlight separately.

### Pagination & Cursors

For large result sets, use cursor-based pagination:

```bash
# First page
cass search "TODO" --robot --robot-meta --limit 20
# → { "hits": [...], "_meta": { "next_cursor": "eyJ..." } }

# Next page
cass search "TODO" --robot --robot-meta --limit 20 --cursor "eyJ..."
```

A cursor is base64 JSON `{"offset": N, "limit": M}`: a plain page position, not a snapshot. Any index change between pages (a new session indexed, a rebuild, a `forget`) shifts the ranking, so the next page can skip or repeat hits. Page quickly, or fix the window with `--until` when you need stable pages.

### Match Counts: Exact or Lower Bound

`total_matches` answers "how many messages match?", but it is exact only when
cass can afford to count. Every search fetches one hit beyond `--limit` to learn
whether another page exists. When the page is full and the index is larger than
`CASS_SEARCH_EXACT_TOTAL_COUNT_MAX_DOCS` documents, cass skips the full count
and reports that `limit + 1` as a lower bound. Below the threshold it counts
every match.

| Build | Threshold | `stale lock` with `--limit 10` on a 1,034,219-document index |
|-------|-----------|---------------------------------------------------------------|
| v0.9.0 and earlier | 50,000 documents | `total_matches: 11` |
| v0.10.0 and later | 5,000,000 documents | `total_matches: 11915` |

`--robot-meta` says which kind of number you got:

```bash
cass search "stale lock" --robot --robot-meta --limit 10 \
  | jq '{total_matches, precision: ._meta.cursor_manifest.count_precision, why: ._meta.cursor_manifest.count_reason}'
# → {"total_matches": 11915, "precision": "exact", "why": "total_matches is exact; no extra recount was needed"}
# A lower bound reads "precision": "lower_bound".
```

**Why the threshold moved.** The 50,000 cap dates from the Tantivy engine,
where counting a common term over millions of documents could dominate the
query. The Quill engine counts cheaply. Paired runs on that 1,034,219-document
archive, capped against exact (`--limit 10`, read-only, CPU time):

| Query | Exact total | Extra CPU for the exact count |
|-------|-------------|-------------------------------|
| `stale lock` | 11,915 | ~0.00-0.04 s |
| `cargo build` | 24,944 | ~0.01-0.03 s |
| `the` | 439,461 | ~0.03-0.05 s |
| `AGENTS.md` | 867,087 | ~0.06-0.11 s |

Each search cost about 0.8 s of CPU either way. The capped answer, meanwhile,
was wrong by up to five orders of magnitude, and agents read `total_matches` as
a count. The default now covers five times that archive; set
`CASS_SEARCH_EXACT_TOTAL_COUNT_MAX_DOCS=0` to never count exactly, or raise it
for a larger archive.

**Aggregations have their own window.** `--aggregate` buckets are computed over
the top `max(1000, limit + offset)` hits, so bucket counts on a large archive
describe the best-ranked thousand matches, not the whole corpus. Use an exact
`total_matches` for "how many", and aggregations for "how are the top hits
distributed".

### Request Correlation

For debugging and logging, attach a request ID:

```bash
cass search "bug" --robot --request-id "req-12345"
# → { "request_id": "req-12345", "hits": [...], ... }
#   (top level always; also under _meta.request_id with --robot-meta)
```

### Idempotent Operations

For safe retries (e.g., in CI pipelines or flaky networks):

```bash
cass index --full --idempotency-key "build-$(date +%Y%m%d)"
# If same key + params were used in last 24h, returns cached result
```

### Query Analysis

Debug why a search returned unexpected results:

```bash
cass search "auth*" --robot --explain
# → Adds "explanation": the sanitized query, flat lists of its terms, phrases and
#   operators (not a tree), the query type and index strategy, a low/medium/high cost
#   class, a filter summary and warnings. Wildcards are reported, not expanded.

cass search "auth error" --robot --dry-run
# → Validates query syntax without executing
```

### Traceability

For debugging agent pipelines:

```bash
cass search "error" --robot --trace-file /tmp/cass-trace.json
# Appends execution span with timing, exit code, and command details

cass index --full --json --robot-trace-ingest 2>/tmp/cass-ingest-trace.jsonl
# Streams one NDJSON record per ingest batch with wall_ms, batch_msgs,
# inserted_messages, and duplicate-lookup counters for perf bisects
```

### Search Flags Reference

| Flag | Purpose |
|------|---------|
| `--robot` / `--json` | JSON output (pretty-printed) |
| `--robot-format jsonl\|compact` | Streaming or single-line JSON |
| `--robot-meta` | Include `_meta` block (elapsed_ms, cache stats, index freshness, `lexical_degrade_reason`: `"query_fuel_exhausted"` or null, `wildcard_fallback_skipped`: why a sparse result got no automatic wildcard retry, and `effective`: the database, time window, filters, auto-corrections and query grouping the search actually used) |
| `--fields minimal\|summary\|<list>` | Reduce payload size |
| `--max-content-length N` | Truncate content fields to N chars |
| `--max-tokens N` | Apply an approximate token budget to robot output |
| `--timeout N` | Timeout in milliseconds. Structured `search`/`pack` emit a partial result with `budget.timed_out: true`; human `search --no-maintenance`, Markdown `pack`, and `--robot-format sessions` fail with exit 10, kind `timeout`. `0` disables an explicit timeout |
| `--cursor <token>` | Cursor-based pagination (from `_meta.next_cursor`) |
| `--request-id ID` | Echoed in response for correlation |
| `--aggregate agent,workspace,date` | Server-side aggregations |
| `--explain` | Include query analysis (parsed query, cost estimate) |
| `--dry-run` | Validate query without executing |
| `--no-maintenance` | Strict read-only search: never refresh, join, or spawn lexical maintenance, never auto-repair the archive while opening it, and never auto-spawn the daemon (conflicts with `--refresh` and `--daemon`) |
| `--source <source>` | Filter by source: `local`, `remote`, `all`, or specific source ID |
| `--highlight` | Also mark query-term occurrences the engine left unmarked (snippets always mark matched terms with `**`) |

### Index Flags Reference

| Flag | Purpose |
|------|---------|
| `--idempotency-key KEY` | Safe retries: same key + params returns cached result (24h TTL) |
| `--json` | JSON output with stats |
| `--reconcile-sources` | Replace deferred archive rows with the current complete, inactive transcript. Use `--full` or select paths with `--watch-once`. |
| `--dry-run` | With `--reconcile-sources`, compare archived and parsed messages without writing rows, source receipts, scan watermarks or search indexes. |
| `--gc` | Reclaim merge-retired lexical segment files and exit: runs the engine's grace-period garbage sweep (a folded segment file is unlinked only once no published MANIFEST generation has referenced it for 300 s) and reports files/bytes reclaimed. Every incremental `cass index` performs the same sweep at open; `doctor --json` reports the reclaimable bytes under `storage_pressure.full_rebuild_readiness` (GH #453) |
| `--rebuild-profile bounded` | Run any lexical rebuild in this invocation as a single-core, low-memory rebuild for a wedged or memory-starved archive: one rebuild worker, one page-prep thread, a one-page pipeline, 64 conversations per fetch and a durable commit every 64 MiB of text (the *Lexical Rebuild Tuning* recipe below under one name). An explicit `CASS_TANTIVY_REBUILD_*` value still wins over the preset, and the responsiveness governor can still lower it. `--json` reports `rebuild_profile`: each preset knob with `source` `profile` or `env`, and the effective settings. It never changes what is indexed. Default: `default` (host-sized) (GH #483) |

Before replacing archived messages, preview the differences for all sources or just one file.

```bash
cass index --full --reconcile-sources --dry-run --json
cass index --watch-once "$HOME/.claude/projects/example/session.jsonl" --reconcile-sources --dry-run
```

Each entry in `sources` includes the connector, source path, conversation ID,
archived and parsed row counts, and proof kind. `unmatched_archived_messages`
counts archived rows whose exact text is missing from the parsed messages. A row
that differs only by what an older version had hidden counts as a match if its
message is still at the same position. Moving a message whose text is unchanged
preserves a match. Two identical archived messages need two parsed copies. The preview omits message text and conversations without a
projection conflict. Replacement needs proof that the whole file was read: a
complete `stable_prefix` receipt, or `codex_compressed_rollout` for a
`.jsonl.zst` rollout whose plain file is gone. Check `would_reconcile` before
removing `--dry-run`. The actual run checks the current files again.

A message that differs only because an older cass version hid more or less of it
needs none of this. The next run that reads its session replaces the message in
place, and `cass index --full` reads every session. The session file must still
contain what the archived message shows.

omp removes old tool results from its session files to save context. cass keeps
the archived text of such a message and counts it as a match, and a replacement
keeps it too.

A session that is still being written is left out of the replacement, and until
it is replaced, ordinary runs keep deferring it and exit 9. If a session stays
open for days, run `--watch-once` with its file and `--reconcile-sources` during
a pause. The file must have been quiet for
`CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS` (default 120 seconds), which you
can lower for that one command.

When `health --json` or `status --json` reports `index.status: "hollow"`, the
live Quill generation serves fewer than half the documents certified by its
completed rebuild checkpoint. `index.live_documents` reports the served count.
Run `cass index` to let its pre-scan repair rebuild from the canonical archive;
`cass index --full` also rescans the session sources. A missing count provides
no hollow-generation verdict.

`index.manifest_source` (also under search `--robot-meta`
`_meta.index_freshness` and in `cass serve`'s `snapshot`) names the MANIFEST
slot readers serve: `current`,
`previous_after_missing_current` or `previous_after_corrupt_current`. A corrupt
current MANIFEST is read through `MANIFEST.prev`, the generation before the
newest publish, so the index reports `stale` and `health` reports it as an
error; `cass index` rebuilds the generation from the canonical archive.

### Recovering an Interrupted Lexical Rebuild

Rerun `cass index --full --rebuild-profile bounded --json` after an interrupted
rebuild. A saved scratch generation can retain its committed documents when
new conversations or messages have entered the canonical archive, including
messages appended to conversations it already processed. Recovery streams the
canonical archive again to verify those documents and adds only missing
document identities. Final segment maintenance can still rewrite retained
segments. Verification progress therefore starts at the first conversation;
that does not mean the committed index work was discarded.

A run that only finishes an interrupted rebuild reads no session files. Its
JSON report then has `"sources_scanned": false` and a `hint`; run the same
command again to index new and changed sessions.

Every retained document must match the canonical identity and full projected
content, and every document in the saved generation must be accounted for.
Edits or deletions affecting retained search documents, a replaced archive,
incompatible projection settings, and damaged or inconsistent index evidence
reject reuse. The rejected candidate is retained in a
`.lexical-rebuild-quarantine-*` directory and a fresh replacement is built
off-live. Explicit `--force-rebuild` still requests a fresh pass: it never
reuses a generation from before it started. If that pass is itself
interrupted, rerunning `cass index --force-rebuild` with the same cass build
continues it, provided the archive has not been written since the pass began.
The rerun reads the archive from the start again but indexes only the
conversations the pass had not committed, or only finishes its final merge.
Any archive write, another cass build, or `--full` starts over.

The audit shares the immutable native snapshot admitted by the candidate's
writer. It does not independently open an earlier generation and then assume
the writer received the same one. Publication retains the fingerprint of the
generation verified while that writer was held; a later native generation
change returns a retryable failure without transferring the old content proof.

Recovery checkpoints bind the archive's stable file identity, lexical schema,
packet contract, and per-message content cap. Older version-three checkpoints
that explicitly identify a staged single index can be adopted only through
the complete content audit; their old conversation cursor never authorizes
skipping rows. They cannot establish historical file identity before that
upgrade. Incomplete shared-writer and live-index checkpoints restart off-live,
including checkpoints that carry an archive binding.

Completed generations are also bound to their native manifest and the observed
canonical DB/WAL write epoch. If that evidence has changed, an explicit rebuild
performs a bounded read-only content audit before reusing the live generation.
This includes harmless bookkeeping writes: equal row counts alone never renew
rebuild authority. A matching audit retains the index without rewriting its
documents; a mismatch starts a replacement off-live. Successful verification
refreshes the paired generation and equivalence evidence before recording
completion, while leaving the native index unchanged.

Search and status distinguish a verified current generation from an
`unverified` one. Bookkeeping or WAL changes can make source evidence
unverified while the complete native generation remains readable. Reads keep
serving that generation with the verification reason; the label alone does
not start a full content audit or a rebuild loop. Ordinary count drift,
pending replay work, and source-scan scheduling keep their existing refresh
behavior. A confirmed archive-identity or projection-contract mismatch
requires repair. The archive-fingerprint cache cannot renew an older
checkpoint's authority under a newer database identity.

Plain `cass index` runs that content audit itself, after its own writes, on an
archive up to `CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES`. On
a larger archive it skips the audit to keep routine runs bounded, so even a
run that found nothing new (it still writes its scan watermarks) leaves status
`unverified`. The run reports this in `indexing_stats.lexical_certification`
(`status: "unverified"`, `content_audit: "skipped_size_limit"`, with the
database size and the limit), its plain output says so, and the status reason
names the limit. `cass index --full`, or one `cass index` with
`CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1`, re-audits the archive and
re-certifies the index. Until then `cass health`, `cass status` and
`cass triage` report `healthy: true` with a warning, and the index state has
`content_audit_deferred: true`, as long as nothing has written to the archive
since that run and the counts match. After any other write, `cass health` exits
1 until the next index run.

A resident `cass index --watch` never runs the audit, so its index is
`unverified` as well, and healthy on the same terms. A session that is still
being written does not change that: it is searchable up to its last complete
records, and Codex's newest record follows when the next one is written or the
session has been quiet for two minutes. After a scan that failed or a
publication that was interrupted, `cass health` exits 1 until the watcher has
read those sources again.

Newly indexed batches are committed and checkpointed durably. A further
interruption preserves those batches too. Readers keep the prior published
generation until the candidate, its manifest, and its completed receipt are
ready for the existing atomic swap. A canonical database write detected during
verification or publication returns an error and retains the generation for a
verified retry. Any saved completion evidence remains bound to the source
epoch that was actually audited. CASS's archive writer lease excludes
cooperating canonical writers; external session files can keep growing, and a
later indexing scan ingests those files after canonical recovery finishes.

The bounded profile, per-message cap, responsiveness limits, disk headroom
checks, and bounded merge planner still apply. The audit does not retain an
archive-sized set of message identities. Its source reads and native content
checks still cost time, and the existing controls do not guarantee a fixed
total-process RSS ceiling. See [the recovery design and validation
record](docs/perf/issue-496-lexical-resume.md) for the test matrix and measured
scope.

### Robot Documentation System

For machine-readable documentation, use `cass robot-docs <topic>`:

| Topic | Content |
|-------|---------|
| `commands` | Full command reference with all flags |
| `env` | Environment variables and defaults |
| `paths` | Data directory locations per platform |
| `guide` | Quick start guide for automation |
| `schemas` | JSON response schemas |
| `exit-codes` | Exit code meanings and retry guidance |
| `examples` | Copy-paste usage examples |
| `contracts` | API contract version and stability |
| `sources` | Remote sources configuration guide |

```bash
# Get documentation programmatically
cass robot-docs guide
cass robot-docs schemas
cass robot-docs exit-codes

# Machine-first help (wide output, no TUI assumptions)
cass --robot-help
```

### API Contract & Versioning

`cass` maintains a stable API contract for automation:

```bash
cass api-version --json
# → { "crate_version": "<cargo version>", "build_commit": "<sha or unknown>", "api_version": 1, "contract_version": "1" }

cass introspect --json
# → Full schema: all commands, arguments, response types
```

**Contract Version**: Currently `1`. Increments only on breaking changes.

**Guaranteed Stable**:
- Exit codes and their meanings
- JSON response structure for `--robot` output
- Flag names and behaviors
- `_meta` block format

### Ready-to-paste blurb for AGENTS.md / CLAUDE.md

```
🔎 cass — Search All Your Agent History

 What: cass indexes conversations from Claude Code, Codex, Cursor, Gemini, Aider, ChatGPT, and more into a unified, searchable index. Before solving a problem from scratch, check if any agent already solved something similar.

 ⚠️ NEVER run bare cass — it launches an interactive TUI. Always use --robot or --json.

 Quick Start

 # One-shot agent triage (read next_command when present)
 cass triage --json

 # Search across all agent histories
 cass search "authentication error" --robot --limit 5

 # Build a cited handoff pack from search evidence
 cass pack "authentication error root cause" --robot --max-tokens 12000 --limit 40

 # Tight handoff budget with freshness and privacy metadata
 cass pack "authentication error root cause" --robot --max-tokens 4000 --max-evidence 8 --fields summary

 # Copy all four values from one hit. Use its one-based line_number unchanged.
 cass view "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" --json
 cass expand "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 3 --json

 # Learn the full API
 cass capabilities --json # Static agent self-description
 cass robot-docs guide # LLM-optimized docs

 Why Use It

 - Cross-agent knowledge: Find solutions from Codex when using Claude, or vice versa
 - Forgiving syntax: Typos and wrong flags are auto-corrected with teaching notes
 - Token-efficient: --fields minimal returns only essential data; pack budgets cite only selected evidence
 - Copy-safe handoffs: pack warnings include freshness and privacy/redaction status

 Key Flags

 | Flag | Purpose |
 |------------------|--------------------------------------------------------|
 | --robot / --json | Machine-readable JSON output (required!) |
 | --fields minimal | Reduce payload: source_path, line_number, agent, source_id, conversation_id |
 | pack --max-tokens N | Budget a cited handoff pack |
 | --limit N | Cap result count |
 | --agent NAME | Filter to specific agent (claude, codex, cursor, etc.) |
 | --days N | Limit to recent N days |

 stdout = data only, stderr = diagnostics. Exit 0 = success.
```

---

## 🔤 Query Language Reference

`cass` supports a rich query syntax designed for both humans and machines.

### Basic Queries

| Query | Matches |
|-------|---------|
| `error` | Messages containing "error" (case-insensitive) |
| `python error` | Messages containing both "python" AND "error" |
| `"authentication failed"` | Exact phrase match |
| `auth fail` | Both terms, in any order |

### Boolean Operators

Combine terms with explicit operators for complex queries:

| Operator | Example | Meaning |
|----------|---------|---------|
| `AND` | `python AND error` | Both terms required (default) |
| `OR` | `error OR warning` | Either term matches |
| `NOT` | `error NOT test` | First term, excluding second |
| `-` | `error -test` | Shorthand for NOT |

**Operator Precedence**: NOT binds tightest, then AND (explicit, `&&`, or implied between words), then OR (`OR`, `||`). Parentheses group, in the TUI and robot mode alike: `a OR b c` means `a OR (b AND c)`, while `(a OR b) c` needs the parentheses. A `(` groups only at the start of a word, so code such as `foo(bar)` stays one term. `NOT NOT x` is `x`. Unbalanced parentheses are recovered rather than rejected. The SQLite fallback lanes, used while no lexical index is available, apply the same grammar.

**Titles count as message text.** Each message is matched together with its conversation's title, which is often the conversation's first prompt. A term that appears only in the title therefore matches every message of that conversation, and `x NOT y` drops every message of a conversation whose title contains `y`. For example, in a conversation titled `fix auth tests`, `error NOT tests` returns none of its messages.

```bash
# Complex boolean query
cass search "authentication AND (error OR failure) NOT test" --robot

# Exclude test files
cass search "bug fix -test -spec" --robot

# Either error type
cass search "TypeError OR ValueError" --robot
```

### Phrase Queries

Wrap terms in double quotes for exact phrase matching:

| Query | Matches |
|-------|---------|
| `"file not found"` | Exact sequence "file not found" |
| `"cannot read property"` | Exact JavaScript error message |
| `"def test_"` | Function definitions starting with test_ |

Phrases match their words adjacent and in order (no slop). Useful for error messages, code patterns, and specific terminology.

### Wildcard Patterns

| Pattern | Type | Matches | Performance |
|---------|------|---------|-------------|
| `auth*` | Prefix | "auth", "authentication", "authorize" | Fast (uses edge n-grams) |
| `*tion` | Suffix | "authentication", "function", "exception" | Slower (term-dictionary expansion) |
| `*config*` | Substring | "reconfigure", "config.json", "misconfigured" | Slowest (term-dictionary expansion) |
| `test_*` | Prefix on `test` | anything whose token starts with "test" | Fast |

**Tip**: Ordinary ASCII prefix wildcards (`foo*`) retain the existing edge n-grams: prefixes of 2–20 characters, taken from titles and from the first 4 KiB of each message. Suffix and substring wildcards expand over the index's term dictionary, at most 16,384 terms per pattern; a pattern matching more terms fails rather than scanning. ASCII punctuation separates terms: `test_*` is a prefix match on `test`, `c++` searches for `c`, and `foo.bar` means `foo` AND `bar` anywhere in the message. Phrases (`"..."`) match adjacent words in order (slop 0).

Lexical indexing recognizes Unicode alphanumeric words, including Cyrillic,
Greek, Arabic, Hebrew and accented Latin. Case is normalized with Unicode
lowercasing: `сервер` and `СЕРВЕР` find the same word, and `серв*` finds its
prefix. Hyphenated words retain both the compound and its parts. CJK text keeps
the existing overlapping bigrams.

Unicode words remain whole: `"kérlek"` matches the exact word rather than the
unrelated adjacent ASCII fragments `k rlek`. Bare words of 2–20 Unicode scalars
retain the existing implicit final-token prefix: `kérlek` also matches
`kérleknek`, while `"kérlek"` does not. Explicit Unicode prefixes such as
`kérl*` and `серв*` search the full term dictionary, including text beyond the
first 4 KiB and prefixes longer than 20 characters. They allow up to 1,024
matching terms per field and immutable index segment; exceeding that budget
returns an error instead of a partial result. `café*` keeps the accent and
does not match `cafeteria`. Unicode suffix, substring and interior wildcards
are supported within a single word, for example `*сервер`, `*серв*` and `се*вер`.

The Unicode schema requires rebuilding older ASCII-only lexical postings:

```bash
cass index --full
```

CASS preserves the `v9-quill` directory and document identities; the new schema
fingerprint rejects old postings and the rebuild uses the canonical archive.
Words are limited to 256 UTF-8 source bytes before lowercasing, which can expand
the normalized text. This is Unicode lowercase matching, not Unicode
normalization or full case folding. Non-alphanumeric combining marks remain
separators, so canonically equivalent spellings can still produce different
terms. Mixed CJK queries require the analyzer's actual terms in one field, with
the existing conjunction behavior for overlapping bigrams. An operand with no
indexed terms, including an oversized source word, refuses the whole nonempty
query under `OR` and `NOT`; it cannot become an empty browse query. A quoted
phrase ignores edge stars under the existing syntax but rejects interior stars.

### Query Modifiers

```bash
# Field-specific search (in robot mode)
cass search "error" --agent claude --workspace /path/to/project

# Time-bounded search
cass search "bug" --since 2024-01-01 --until 2024-01-31
cass search "bug" --today
cass search "bug" --days 7

# Combined filters
cass search "authentication" --agent codex --workspace myproject --week
```

### Flexible Time Input

`cass` accepts a wide variety of time/date formats for filtering:

| Format | Examples | Description |
|--------|----------|-------------|
| **Relative** | `-7d`, `-24h`, `-30m`, `-1w` | Days, hours, minutes, weeks ago |
| **Keywords** | `now`, `today`, `yesterday` | Named reference points |
| **ISO 8601** | `2024-11-25`, `2024-11-25T14:30:00Z` | Standard datetime |
| **US Dates** | `11/25/2024`, `11-25-2024` | Month/Day/Year |
| **Unix Timestamp** | `1732579200`, `-1` | Seconds since epoch (negative before 1970) |
| **Unix Millis** | `1732579200000`, `-315619200000` | Milliseconds (auto-detected) |

**Intelligent Heuristics**:
- Numbers whose absolute value is 100,000,000,000 (10^11) or more are milliseconds; smaller magnitudes are seconds
- Years are written in full (`2024`, not `24`)
- A value that names a whole day (a date without a time, `today`, `yesterday`) starts at local midnight as `--since` and runs through the day's last millisecond as `--until`, so `--until 2024-01-31` includes January 31
- For `search` and `pack`, a `--since`/`--until` value that cannot be parsed, or a `--since` later than `--until`, is a usage error (exit 2, kind `usage`); it is never silently ignored

```bash
# All equivalent for "last week"
cass search "bug" --since -7d
cass search "bug" --since "-1w"
cass search "bug" --days 7

# Date range
cass search "feature" --since 2024-01-01 --until 2024-01-31

# Mix formats
cass search "error" --since yesterday --until now
```

### Match Types

Search results include a `match_type` indicator. It describes the query, not each hit: every hit of a search carries the type of the least precise pattern in the query (e.g. `auth* *tion` stamps `suffix` on all hits).

| Type | Meaning | Match Quality order |
|------|---------|---------------------|
| `exact` | No wildcards: exact terms (and edge n-gram prefixes) | 1 |
| `prefix` | Trailing wildcard (`auth*`) | 2 |
| `suffix` | Leading wildcard (`*tion`) | 3 |
| `substring` | Both sides (`*config*`) | 4 |
| `wildcard` | Inner wildcard (`f*o`) | 5 |
| `implicit_wildcard` | Automatic wildcard fallback on a sparse exact search | 6 |

Relevance scores carry no boost for the match type; only the TUI's Match Quality ranking mode (`F12`) orders by it.

### Auto-Fuzzy Fallback

When an exact query's first page returns fewer than 3 results (or fewer than a smaller `--limit`), `cass` retries with wildcard expansion:
- `auth` → `*auth*`
- It runs only on indexes with at most 10,000 documents (`CASS_AUTOMATIC_WILDCARD_FALLBACK_MAX_DOCS`; `0` disables it), so on a typical real archive it does not run.
- It skips queries that already use wildcards, boolean operators or phrases, and zero-hit queries containing a token longer than 16 characters.
- The wildcard results replace the exact ones only when they find more hits; robot mode then reports `_meta.wildcard_fallback: true`. When a sparse result did not get the retry, `_meta.wildcard_fallback_skipped` says why: `index_over_automatic_limit` (the index is over the document cap), `automatic_retry_disabled` (the cap is `0`) or `long_query_term`; add explicit wildcards to run it anyway. When the retry itself runs out of query fuel, the exact results are returned and the field is `query_fuel_exhausted`
- TUI shows a "fuzzy" indicator in the status bar

---

## ⌨️ Complete Keyboard Reference

### Global Keys

| Key | Action |
|-----|--------|
| `Ctrl+C` | Force quit |
| `Esc` / `F10` | Unwind: close the open modal or surface, otherwise quit |
| `F1` / `Alt+?` | Toggle help screen |
| `F2` / `Alt+T` | Next theme (cycles all 19 presets) |
| `Shift+F2` / `Alt+Shift+T` | Previous theme |
| `Ctrl+B` | Toggle border style (rounded/square) |
| `Ctrl+P` / `Alt+P` | Open the command palette |
| `Ctrl+S` | Toggle the stats bar |
| `Ctrl+Shift+S` | Open the sources management surface |
| `Alt+A` | Open the analytics dashboard |
| `Alt+M` | Toggle macro recording (replay with `cass tui --play-macro FILE`) |
| `Ctrl+Shift+I` | Toggle the inspector overlay |
| `Ctrl+Shift+R` | Force re-index |
| `Ctrl+Shift+Del` | Reset all TUI state |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Undo / redo |

Launch-time flags: `cass tui --refresh` (alias `--catch-up`) runs an incremental index pass before opening; `--record-macro FILE` / `--play-macro FILE` record and replay input events.

### Search Bar (Query Input)

| Key | Action |
|-----|--------|
| Type | Live search as you type; plain characters (including `?`, `y`, `o`, `c`, `1`-`9`, `-`, `=`) go into the query |
| `Enter` | Open the selected hit; with no selected hit, submit the query (if the query is empty, edit the last filter chip) |
| `Backspace` | Delete character; if the query is empty, remove the last filter chip |
| `Left`/`Right`, `Ctrl+Left`/`Ctrl+Right` | Move the cursor by character / by word |
| `Home`/`End` | Jump the cursor to the start / end of the query |
| `Ctrl+L` | Clear the query |
| `Ctrl+U` / `Ctrl+K` / `Ctrl+W` | Kill to line start / to line end / previous word |
| `Ctrl+R` | Cycle through query history |
| `Ctrl+N` / `Ctrl+Shift+N` | Next / previous query-history entry |
| `Ctrl+F` | Toggle wildcard fallback |
| `Ctrl+Shift+Y` | Copy the query |

### Navigation

| Key | Action |
|-----|--------|
| `Up`/`Down` | Move selection in results list |
| `PageUp`/`PageDown` | Scroll by page |
| `Tab` / `Shift+Tab` | Toggle focus between results and detail pane / move focus left |
| `Alt+h/j/k/l` | Vim-style directional focus (left/down/up/right) |
| `Alt+1`..`Alt+9` | Switch to pane N |
| `Alt+-` / `Alt+=` | Shrink / grow the results pane |
| `Alt+D` | Hide / show the detail pane |
| `Alt+[` / `Alt+]` | Timeline jump backward / forward |

### Filtering

| Key | Action |
|-----|--------|
| `F3` / `Alt+G` | Open agent filter palette |
| `Shift+F3` / `Alt+Shift+G` | Clear the agent filter |
| `F4` / `Alt+W` | Open workspace filter palette |
| `Shift+F4` / `Alt+Shift+W` / `Ctrl+Del` | Clear all active filters |
| `F5` | Set "from" time filter |
| `F6` | Set "to" time filter |
| `Shift+F5` | Cycle time presets: 24h → 7d → 30d → all |
| `F11` / `Shift+F11` | Cycle the source filter / open the source filter menu |
| `Alt+/` | Open the pane filter |

### Modes & Display

| Key | Action |
|-----|--------|
| `F7` / `Alt+C` | Cycle context window size: S → M → L → XL |
| `Ctrl+Space` | Momentary "peek" to XL context |
| `F9` | Toggle match mode: standard (default) ↔ prefix, where every bare word of 2+ characters also matches as a prefix (`auth` → `auth*`; phrases, operators and wildcards are left as typed) |
| `F12` / `Alt+R` | Cycle ranking: recent → balanced → relevance → quality → newest → oldest |
| `Alt+F` | Cycle result grouping: agent → conversation → workspace → flat |
| `Alt+S` | Cycle search mode (lexical / semantic / hybrid). Without an installed model or compatible vector index, explicit semantic searches report an error; hybrid keeps lexical results. Recovery guidance names `cass models install` (offline `--from-file <dir>`) or `cass index --semantic`; nothing downloads on its own |
| `Ctrl+D` | Cycle density: Compact → Cozy → Spacious |
| `Ctrl+1`..`Ctrl+9` | Save the current view to slot N |
| `Shift+1`..`Shift+9` | Load the view from slot N |

For one chronological list across agents, select **flat** grouping with `Alt+F`
and **newest** ranking with `F12`. Grouping is also available in the command
palette and is preserved with ranking and filters in saved views.

### Selection & Actions

| Key | Action |
|-----|--------|
| `Enter` / `Ctrl+M` | Open selected result in the detail modal (Messages tab by default) |
| `Ctrl+X` | Toggle selection on current result |
| `Ctrl+A` | Select/deselect all visible results |
| `Alt+B` | Open bulk actions menu (when items selected) |
| `Ctrl+Enter` | Add to multi-open queue |
| `Ctrl+O` | Open all queued items in editor |
| `F8` / `Alt+O` | Open selected hit in `$EDITOR` |
| `Alt+V` | View raw |
| `Alt+Shift+J` | Toggle JSON view |
| `Ctrl+Y` | Copy path |
| `Alt+Y` | Copy snippet |
| `Ctrl+Shift+C` | Copy content |
| `Alt+E` | Bookmark the selected hit (`cass bookmarks list` shows bookmarks) |
| `Ctrl+E` | Open the export modal |
| `Ctrl+Shift+E` | Export Markdown immediately |
| `Alt+U` / `Alt+N` / `Alt+I` | Update banner: upgrade now / show release notes / skip this version |

### Detail Pane

These apply while the detail modal is open:

| Key | Action |
|-----|--------|
| `Esc` | Close the detail modal |
| `Tab` | Cycle detail tabs |
| `/` (or `Ctrl+F`, `Alt+/`) | Start find-in-detail; type to search, `Enter` advances to the next match |
| `n` / `N` | Next / previous contextual search hit within this session |
| `Enter` (Messages tab) | Next contextual search hit |
| `j` / `k`, `Up`/`Down` | Scroll |
| `g` / `G`, `Home`/`End` | Scroll to top / bottom |
| `{` / `}` | Jump to previous / next message |
| `[` / `]` | Jump to previous / next user message |
| `w` | Toggle line wrap |
| `e` / `c` | Expand / collapse all tool and system messages |
| `e`, `h` (Export tab) | Open the HTML export modal; `m` exports Markdown |
| `F7` | Cycle context window size |
| `Ctrl+Space` | Momentary "peek" to XL context |

### Detail Tabs

The detail pane has six tabs, cycled with `Tab`:

| Tab | Content | Best For |
|-----|---------|----------|
| **Messages** | Full conversation with markdown rendering | Reading full context |
| **Snippets** | Keyword-extracted summaries | Quick scanning |
| **Raw** | Unformatted JSON/text | Debugging, copying exact content |
| **Json** | Syntax-highlighted, pretty-printed JSON (static; no collapsible tree) | Inspecting structured payloads |
| **Analytics** | Per-session token timeline, tool calls, message stats | Understanding one session |
| **Export** | Export actions and filename previews (HTML/Markdown) | Sharing a session |

### Context Window Sizing

Control how much content shows in the detail preview. Cycle with `F7`:

| Size | Characters | Use Case |
|------|------------|----------|
| **Small** | ~200 | Quick scanning, narrow terminals |
| **Medium** | ~400 | Default balanced view |
| **Large** | ~800 | Reading longer passages |
| **XLarge** | ~1600 | Full context, code review |

**Peek Mode** (`Ctrl+Space`): Temporarily expand to XL context. Press again to restore previous size. Useful for quick deep-dives without changing your preferred default.

### Mouse Support

- **Click** on result to select
- **Click** on filter chip to edit/remove
- **Scroll** in any pane
- **Double-click** to open result

### Bulk Operations

Efficiently work with multiple search results at once:

**Multi-Select Mode**:
1. Press `Ctrl+X` to toggle selection on current result (checkbox appears)
2. Navigate to other results and press `Ctrl+X` again
3. Press `Ctrl+A` to select/deselect all visible results
4. Selected count shown in footer: "3 selected"

**Bulk Actions Menu** (`Alt+B` when items selected):
| Action | Description |
|--------|-------------|
| **Open All** | Open all selected files in editor |
| **Copy Paths** | Copy all file paths to clipboard |
| **Export** | Export selected results to file |
| **Clear Selection** | Deselect all items |

**Multi-Open Queue**:
For opening many files without navigating away:
1. Press `Ctrl+Enter` to add current result to queue
2. Continue searching and adding more results
3. Press `Ctrl+O` to open all queued items
4. Confirmation prompt appears for 12+ items

**Clipboard Operations**:
- `Ctrl+Y` - Copy the current item's path
- `Alt+Y` - Copy the current item's snippet
- `Ctrl+Shift+C` - Copy the current item's content
- Bulk actions menu → **Copy Paths** for every selected item

---

## 📊 Ranking & Scoring Explained

### The Six Ranking Modes

Cycle through modes with `F12` (or `Alt+R`) in the TUI. The search engine returns hits in its own relevance order; the mode then re-orders the results the TUI has loaded (the first page of up to 250 hits, plus every further page you load), so the whole loaded list always follows one order. Ranking modes are TUI-only; robot search returns engine order.

1. **Recent Heavy**: Score = `relevance × 0.3 + recency × 0.7`. Best for: "What was I working on?"

2. **Balanced** (default): Score = `relevance × 0.5 + recency × 0.5`. Best for general-purpose search.

3. **Relevance**: Score = `relevance × 0.8 + recency × 0.2`. Best for "find the best explanation of X".

4. **Match Quality**: exact matches first, then prefix, suffix, substring, wildcard, and finally automatic wildcard-fallback matches; within each class, the Relevance score. Best for precise technical searches.

5. **Date Newest**: newest first by message time. Best for "show me recent activity".

6. **Date Oldest**: oldest first. Best for "when did I first work on this?"

Undated hits sort last in the date modes. Hits with equal scores keep the engine's order. With an empty query, cass browses by date instead of searching; Date Oldest browses oldest first and every other mode newest first.

### Score Components

- **Relevance**: the engine's score (BM25 for lexical search, fused rank for hybrid), min-max normalized over the loaded hits: the best loaded hit is 1.0 and the weakest 0.0 (all 1.0 when every score ties).

- **Recency**: exponential decay from now with a 14-day half-life, `0.5 ^ (age_days / 14)`: 1.0 today, about 0.71 after a week, 0.5 after two weeks, about 0.23 after a month. Undated hits get 0.

The formulas live in `src/ui/ranking.rs`, and the tests in that file and in `tests/ranking.rs` exercise the same function the TUI calls.

---

## 🔄 The Normalization Pipeline

Each connector transforms agent-specific formats into a unified schema:

```
┌─────────────────┐     ┌──────────────────┐     ┌─────────────────┐
│  Agent Files    │ ──▶ │    Connector     │ ──▶ │  Normalized     │
│  (proprietary)  │     │  (per-agent)     │     │  Conversation   │
└─────────────────┘     └──────────────────┘     └─────────────────┘
     JSONL                   detect()                agent_slug
     SQLite                  scan()                  workspace
     Markdown                                        messages[]
     JSON                                            created_at
```

### Role Normalization

Different agents use different role names:

| Agent | Original | Normalized |
|-------|----------|------------|
| Claude Code | `human`, `assistant` | `user`, `assistant` |
| Codex | `user`, `assistant` | `user`, `assistant` |
| ChatGPT | `user`, `assistant`, `system` | `user`, `assistant`, `system` |
| Cursor | `user`, `assistant` | `user`, `assistant` |
| Aider | (markdown headers) | `user`, `assistant` |

### Timestamp Handling

Agents store timestamps inconsistently:

| Format | Example | Handling |
|--------|---------|----------|
| Unix milliseconds | `1699900000000` | Direct conversion |
| Unix seconds | `1699900000` | Multiply by 1000 |
| ISO 8601 | `2024-01-15T10:30:00Z` | Parse with chrono |
| Missing | `null` | Use file modification time |

### Content Flattening

Tool calls, code blocks, and nested structures are flattened for searchability:

```json
// Original (Claude Code)
{"type": "tool_use", "name": "Read", "input": {"path": "/foo/bar.rs"}}

// Flattened for indexing
"[Tool: Read] path=/foo/bar.rs"
```

---

## 🧹 Deduplication Strategy

The same conversation content can appear multiple times due to:
- Agent file rewrites
- Backup files
- Symlinked directories
- Re-indexing

### Content-Based Deduplication

`cass` uses a multi-layer deduplication strategy:

1. **Message identity**: messages are keyed by `UNIQUE(conversation_id, idx)`. Appends to a known conversation use `INSERT OR IGNORE`, and a new conversation's batched `INSERT` has the same unique index as its backstop, so re-indexing the same file never stores a message twice
   - No content hash is persisted for this; BLAKE3 content hashes are computed in memory only, as merge fingerprints when an updated file is reconciled against stored rows

2. **Conversation identity**: conversations are keyed by `UNIQUE(source_id, agent_id, external_id)`
   - There is no fingerprint built from message hashes; the same external id from the same source and agent is the same conversation

3. **Search-Time Dedup**: hits are deduplicated on an exact key tuple — `(source, source path, conversation id or title, line number, created_at, whitespace-invariant content hash)` — keeping the highest-scored hit
   - Identical content from different sources stays visible as separate results; tool-invocation noise is filtered

### Noise Filtering

Common low-value content is filtered from results:
- Empty messages
- Pure whitespace
- System prompts (unless searching for them)
- Repeated tool acknowledgments

---

## 💼 Use Cases & Workflows

### 1. "I solved this before..."

```bash
# Find past solutions for similar errors
cass search "TypeError: Cannot read property" --days 30

# In TUI: F12 to switch to "relevance" mode for best matches
```

### 2. Cross-Agent Knowledge Transfer

```bash
# What has ANY agent said about authentication in this project?
cass search "authentication" --workspace /path/to/project

# Export findings for a new agent's context
cass export /path/to/relevant/session.jsonl --format markdown
```

### 3. Daily/Weekly Review

```bash
# What did I work on today?
cass timeline --today --json | jq '.groups[].conversations'

# TUI: Press Shift+F5 to cycle through time filters
```

### 4. Debugging Workflow Archaeology

```bash
# Find all debugging sessions for a specific file
cass search "debug src/auth/login.rs" --agent claude

# Expand the matching message using the same archive and hit
cass expand "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 10 --json
```

### 5. Agent-to-Agent Handoff

```bash
# Current agent searches what previous agents learned
cass search "database migration strategy" --robot --fields minimal

# Use the path, source ID, conversation ID and line_number from a single hit
cass view "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" --json
```

### 6. Building Training Data

```bash
# Export high-quality problem-solving sessions
cass search "bug fix" --robot --limit 100 | \
  jq '.hits[] | select(.score > 0.8)' > training_candidates.json
```

---

## 🎯 Command Palette

Press `Ctrl+P` to open the command palette—a fuzzy-searchable menu of all available actions.

### Available Commands

| Command | Description |
|---------|-------------|
| Toggle theme | Switch between dark/light mode |
| Toggle density | Cycle Compact → Cozy → Spacious |
| Toggle help strip | Pin/unpin the contextual help bar |
| Check updates | Show update assistant banner |
| Filter: agent | Open agent filter picker |
| Filter: workspace | Open workspace filter picker |
| Filter: today | Restrict results to today |
| Filter: last 7 days | Restrict results to past week |
| Filter: date range | Prompt for custom since/until |
| Saved views | List and manage saved view slots |
| Save view to slot N | Save current filters to slot 1-9 |
| Load view from slot N | Restore filters from slot 1-9 |
| Bulk actions | Open bulk menu (when items selected) |
| Reload index/view | Refresh the search reader |

### Usage

1. Press `Ctrl+P` to open
2. Type to fuzzy-filter commands
3. Use `Up`/`Down` to navigate
4. Press `Enter` to execute
5. Press `Esc` to close

---

## 💾 Saved Views

Save your current filter configuration to one of 9 slots for instant recall.

### What Gets Saved

- Active filters (agent, workspace, time range)
- Current ranking mode
- The search query

### Keyboard Shortcuts

| Key | Action |
|-----|--------|
| `Ctrl+1` through `Ctrl+9` | Save current view to slot |
| `Shift+1` through `Shift+9` | Load view from slot |

### Via Command Palette

1. `Ctrl+P` → "Save view to slot N"
2. `Ctrl+P` → "Load view from slot N"
3. `Ctrl+P` → "Saved views" to list all slots

### Persistence

Views are stored in `tui_state.json` and persist across sessions. Clear all saved views with `Ctrl+Shift+Del` (resets all TUI state).

---

## 📐 Density Modes

Control how many lines each search result occupies. Cycle with `Ctrl+D` or via the command palette.

| Mode | Lines per Result | Best For |
|------|------------------|----------|
| **Compact** | 2 | Maximum results visible, scanning many items |
| **Cozy** (default) | 5 | Balanced view with context |
| **Spacious** | 6 | Detailed preview, fewer results |

The pane automatically adjusts how many results fit based on terminal height and density mode.

---

## 🎨 Theme System

`cass` includes a sophisticated theming system with multiple presets, accessibility-aware color choices, and adaptive styling.

### Theme Presets

Cycle through 19 built-in theme presets with `F2`:

| Theme | Description | Best For |
|-------|-------------|----------|
| **Tokyo Night** (default) | Deep blues with restrained contrast | Low-light environments, extended sessions |
| **Daylight** | High-contrast light background | Bright environments, presentations |
| **Catppuccin Mocha** | Warm pastels, reduced eye strain | All-day coding, aesthetic preference |
| **Dracula** | Purple-accented dark theme | Popular among developers, familiar feel |
| **Nord** | Arctic-inspired cool tones | Calm, focused work sessions |
| **Solarized Dark** | Precisely tuned low-contrast palette | Long editing sessions, monitor-agnostic |
| **Solarized Light** | Solarized on a cream background | Paper-style readability in bright rooms |
| **Monokai** | Classic warm dark palette | Familiar Sublime/TextMate feel |
| **Gruvbox Dark** | Retro earth tones on dark | Warmer alternative to Tokyo Night |
| **One Dark** | Atom's signature balanced dark | Moderate contrast, friendly defaults |
| **Rosé Pine** | Soho-inspired muted roses | Gentle contrast, boutique look |
| **Everforest** | Forest-inspired green-brown palette | Calm, nature-adjacent mood |
| **Kanagawa** | Japanese ink-and-paper theme | Artistic, quietly distinctive |
| **Ayu Mirage** | Ayu's balanced muted dark | Blue-teal accents, relaxed contrast |
| **Nightfox** | Fox-inspired warm dark | Deep violets with orange highlights |
| **Cyberpunk Aurora** | Neon aurora on obsidian | Showy, high-saturation dark |
| **Synthwave '84** | Retro neon magenta/cyan | 80s aesthetic, fun demos |
| **High Contrast** | Maximum readability | Accessibility needs, bright monitors |
| **Colorblind** | Deuteranopia/protanopia-safe palette | Color-vision-deficient users |

### WCAG Accessibility

Every theme preset is checked in the test suite against WCAG contrast ratios, with these floors:

- **Body text on the background**: at least 3:1, and 2.5:1 on raised surfaces
- **Selected rows, muted text, focused borders**: at least 3:1

These floors are below WCAG AA's 4.5:1 for body text, so cass does not claim AA conformance. At runtime, role and status badges pick whichever candidate foreground has the highest contrast against their background.

### Role-Aware Message Styling

Conversation messages are color-coded by role for quick visual parsing:

| Role | Visual Treatment | Purpose |
|------|------------------|---------|
| **User** | Blue-tinted background, bold | Your input, easy to scan |
| **Assistant** | Green-tinted background | AI responses |
| **System** | Gray/muted background | Context, instructions |
| **Tool** | Orange-tinted background | Tool calls, file operations |

Each agent type (Claude, Codex, Cursor, etc.) also receives a subtle tint, making multi-agent result lists instantly scannable.

### Adaptive Borders

Border decorations adapt to terminal width and to render pressure:

| Condition | Style | Example |
|-----------|-------|---------|
| Narrow (<80 cols) | Square box-drawing | `┌─ content ─┐` |
| 80 cols and wider | Rounded corners | `╭─ content ─╮` |
| Frame budget under pressure | Square, then no borders | `┌─┐`, then none |

There is no double-line tier. `Ctrl+B` toggles between rounded and square Unicode borders; both are box-drawing characters, not ASCII.

---

## 🔖 Bookmark System

Bookmarks are a CLI feature: `cass bookmarks add|list|remove|search|export|import --json` manages user-authored annotations on search results (a source path, optional line number, note, and tags). In the TUI, `Alt+E` bookmarks the selected hit into the same store.

```bash
# Save a path and line reference
cass bookmarks add /path/to/session.jsonl -n 42 --title "JWT refresh fix" \
  --note "Good explanation of the refresh flow" --tags "auth,jwt" --json

# List (optionally by tag), search notes/titles/snippets, remove by id
cass bookmarks list --tag auth --json
cass bookmarks search "refresh" --json
cass bookmarks remove 1 --json          # exit 13 (`bookmark-not-found`) if the id is unknown

# Export annotations. Run the import separately in the intended profile.
cass bookmarks export -o bookmarks.json --json
# cass bookmarks import bookmarks.json --json
```

**Keep the original bookmark export.** On v0.12.0, import can skip an
annotation when another bookmark has the same path and line, even if the
title and note differ. Check the imported and skipped counts and compare
the notes. For a shared store, also retain the source and conversation IDs
from the search hit so you can reopen the correct message.

### Features

- **Persistent storage**: Bookmarks saved to `bookmarks.db` (SQLite), separate from the search index and never pruned by doctor/cleanup flows
- **Notes**: Add annotations explaining why you bookmarked something
- **Tags**: Organize with comma-separated tags (e.g., "rust, important, auth"); `list` can filter by tag
- **Search**: Find bookmarks by title, note, or snippet content
- **Export/Import**: JSON format for backup and sharing

### Bookmark Structure

```json
{
  "id": 1,
  "title": "Auth bug fix discussion",
  "source_path": "/path/to/session.jsonl",
  "line_number": 42,
  "agent": "claude_code",
  "workspace": "/projects/myapp",
  "note": "Good explanation of JWT refresh flow",
  "tags": "auth, jwt, important",
  "snippet": "The token refresh logic should..."
}
```

### Storage Location

Bookmarks are stored separately from the main index:
- Linux: `~/.local/share/coding-agent-search/bookmarks.db`
- macOS: `~/Library/Application Support/coding-agent-search/bookmarks.db`
- Windows: `%APPDATA%\coding-agent-search\bookmarks.db`

---

## 🔔 Toast Notification System

`cass` uses a non-intrusive toast notification system for transient feedback—operations complete, errors occur, or state changes without modal dialogs interrupting your workflow.

### Notification Types

| Type | Icon | Auto-Dismiss | Use Case |
|------|------|--------------|----------|
| **Info** | `i` | 3 seconds | Status updates, tips |
| **Success** | `*` | 2 seconds | Operations completed |
| **Warning** | `!` | 4 seconds | Non-critical issues |
| **Error** | `x` | 6 seconds | Failures requiring attention |

### Behavior

- **Non-Blocking**: Toasts appear in the top-right corner without stealing focus (the position is fixed; there is no setting for it)
- **Auto-Dismiss**: Each type has an appropriate display duration
- **Message Coalescing**: Duplicate messages show a count badge instead of stacking
- **Maximum Visible**: At most 5 toasts at once to prevent screen clutter

### Visual Design

Toasts feature:
- **Color-coded borders**: Matches notification type (blue/green/yellow/red)
- **Theme-aware**: Adapts to current dark/light theme
- **Subtle animation**: Fade in/out for smooth appearance

### Common Toast Messages

| Trigger | Toast |
|---------|-------|
| Bulk copy of selected paths | `*` "Copied 3 paths" |
| Bulk export | `*` "Exported 3 items as JSON" |
| Copy failure | `x` "Copy failed: ..." |
| Slow search | "Slow search: 1840ms" |
| Semantic refinement failure | "Refinement failed: ..." |
| Saved views | `*` "Renamed slot 2", `!` "Slot 4 is empty" |

---

## 🏎️ Performance Engineering: Caching & Warming
To achieve sub-60ms latency on large datasets, `cass` implements a multi-tier caching strategy in `src/search/query.rs`:

1. **Sharded LRU Cache**: The `prefix_cache` is organized into shards (default 256 entries each) that bound per-prefix memory; all shards sit behind one `Mutex`, so the sharding limits size, not lock contention. The cache lives in the searching process: it pays off in the TUI, where each keystroke re-queries, and not for one-shot CLI searches, which start with an empty cache.
2. **Bloom Filter Pre-checks**: Each cached hit stores a 64-bit Bloom filter mask of its content tokens. When a user types more characters, we check the mask first. If the new token isn't in the mask, we reject the cache entry immediately without a string comparison.
3. **Predictive Warming**: In the TUI, a background `WarmJob` thread watches the input. When the user pauses typing, it runs a lightweight query against the lexical reader to pre-load relevant index segments into the OS page cache. One-shot CLI searches run with warming disabled.

## 🔌 The Connector Interface (Polymorphism)
The system is designed for extensibility via the `Connector` trait (`src/connectors/mod.rs`). This allows `cass` to treat disparate log formats as a uniform stream of events.

```mermaid
classDiagram
 class Connector {
 <<interface>>
 +detect() DetectionResult
 +scan(ScanContext) Vec~NormalizedConversation~
 }
 class NormalizedConversation {
 +agent_slug String
 +messages Vec~NormalizedMessage~
 }

 Connector <|-- ClaudeCodeConnector
 Connector <|-- CodexConnector
 Connector <|-- CursorConnector

 ClaudeCodeConnector ..> NormalizedConversation : emits
 CodexConnector ..> NormalizedConversation : emits
 CursorConnector ..> NormalizedConversation : emits

 note "42 connectors are registered at runtime; cass capabilities --json lists them"
```

- **Polymorphic Scanning**: The indexer runs connector factories in parallel via rayon, creating fresh `Box<dyn Connector>` instances that are unaware of each other's underlying file formats (JSONL, SQLite, specialized JSON).
- **Resilient Parsing**: Connectors handle legacy formats (e.g., integer vs ISO timestamps) and flatten complex tool-use blocks into searchable text.

### Normalize caller-supplied transcripts

The library's `connectors::transcript::decode_jsonl` API normalizes supplied
JSONL bytes without discovery, an archive, indexing or a daemon. It preserves
caller-owned source identity, record byte ranges, message ordering and explicit
gaps, and converts directly to the existing `ConversationPacket` representation.
See [the transcript API and stdin example](docs/transcript-normalization.md)
for native formats, resource limits, tail policies and consumer checks.

---

## 🧠 Architecture & Engineering

`cass` uses frankensqlite as the durable source of truth and frankensearch as a derived speed layer, powered by a suite of integrated "franken" libraries.

### The Pipeline
1. **Discovery** uses [franken_agent_detection](https://github.com/Dicklesworthstone/franken_agent_detection) to discover sessions across [42 registered connectors](#-universal-connectors), including ZCode. Run `cass capabilities --json` and inspect `connectors` for the installed inventory.
2. **Storage (frankensqlite)**: The **Source of Truth**. Data is persisted to a normalized SQLite schema (`messages`, `conversations`, `agents`) via [frankensqlite](https://github.com/Dicklesworthstone/frankensqlite) — a pure-Rust SQLite reimplementation. cass turns on the engine's concurrent mode (`PRAGMA fsqlite.concurrent_mode = ON`), so a plain `BEGIN` runs as `BEGIN CONCURRENT`. Indexing still has one writer at a time, because `index-run.lock` admits a single indexer. `BEGIN IMMEDIATE` appears only in the daemon job queue and in logical-archive import/migrate. An experimental opt-in parallel persist path (`CASS_INDEXER_BEGIN_CONCURRENT=1`, off by default) exists but is not the default.
3. **Search Index (frankensearch)**: The **Speed Layer**. New messages are incrementally pushed to a unified search index via [frankensearch](https://github.com/Dicklesworthstone/frankensearch) which provides BM25 lexical search, semantic embeddings, RRF fusion, and cross-encoder reranking in a single library.
 * **Fields**: `title`, `content`, `agent`, `workspace`, `created_at`.
 * **Prefix Fields**: `title_prefix` and `content_prefix` use **Index-Time Edge N-Grams** (not stored on disk to save space) for instant prefix matching.
 * **Deduping**: Search results are deduplicated on an exact key tuple (source, source path, conversation, line number, timestamp, whitespace-invariant content hash) and tool-invocation noise is filtered.

```mermaid
flowchart LR
 classDef pastel fill:#f4f2ff,stroke:#c2b5ff,color:#2e2963;
 classDef pastel2 fill:#e6f7ff,stroke:#9bd5f5,color:#0f3a4d;
 classDef pastel3 fill:#e8fff3,stroke:#9fe3c5,color:#0f3d28;
 classDef pastel4 fill:#fff7e6,stroke:#f2c27f,color:#4d350f;
 classDef pastel5 fill:#ffeef2,stroke:#f5b0c2,color:#4d1f2c;

 subgraph Sources["Local Sources (42 connectors)"]
 A1[Claude Code]:::pastel
 A2[Codex]:::pastel
 A3[Cursor]:::pastel
 A4[Gemini]:::pastel
 A5["… 30 more\n(cass capabilities --json)"]:::pastel
 end

 subgraph Remote["Remote Sources"]
 R1["sources.toml"]:::pastel
 R2["SSH/rsync\nSync Engine"]:::pastel2
 R3["remotes/\nSynced Data"]:::pastel3
 end

 subgraph "Ingestion Layer"
 C1["franken_agent_detection\nAuto-Discover & Scan\nNormalize & Dedupe"]:::pastel2
 end

 subgraph "Storage + Search"
 S1["frankensqlite (WAL)\nSource of Truth\nBEGIN CONCURRENT\nMigrations"]:::pastel3
 T1["frankensearch\nBM25 + Semantic\nRRF Fusion\nReranking"]:::pastel4
 end

 subgraph "Presentation"
 U1["TUI (FrankenTUI)\nElm Architecture\nAnalytics Dashboard\nAsync Search"]:::pastel5
 U2["CLI / Robot\nJSON Output\nAutomation"]:::pastel5
 end

 A1 --> C1
 A2 --> C1
 A3 --> C1
 A4 --> C1
 A5 --> C1
 R1 --> R2
 R2 --> R3
 R3 --> C1
 C1 -->|Persist| S1
 C1 -->|Index| T1
 S1 -.->|Rebuild| T1
 T1 -->|Query| U1
 T1 -->|Query| U2
```

### Background Indexing & Watch Mode
- **Non-Blocking**: The indexer runs in a background thread. You can search while it works.
- **Parallel Discovery**: Connector detection and scanning run in parallel across all CPU cores using rayon, significantly reducing startup time when multiple agents are installed.
- **Watch Mode** (`cass index --watch`, foreground): Uses file system watchers (`notify`) to detect changes in agent logs. When you save a file or an agent replies, `cass` re-indexes just that conversation. The TUI does **not** start a watcher on its own; see *Keeping the Index Fresh* below for what runs automatically.
- **Real-Time Progress**: The TUI footer updates in real-time showing discovered agent count and conversation totals as a progress bar labelled "Indexing 150/2000 (7%)" (a spinner with the phase name while the total is still unknown).

### Keeping the Index Fresh (Automatic)

An index that is always a little behind is the most common complaint about any local search tool, so cass has three cooperating mechanisms. None of them block a search; all of them run `cass index --background`, which lowers its own CPU (`nice 15`) and I/O (`ionice` idle on Linux) priority before touching anything, and all of them respect the single `index-run.lock` — two indexers never run at once.

| Layer | What | When it runs | Enable |
|-------|------|--------------|--------|
| **Read-triggered catch-up** | `search`, `pack`, and TUI launch can request a *detached* incremental `cass index --background` when the index is stale (> 30 min), partial, has pending sessions, or its last successful source scan is at least 5 min old, even when the lexical index is healthy. The current read returns its existing results; later reads see new sessions after the background run publishes them. | On demand, with a separate 5 min spawn cooldown per data dir (`CASS_AUTO_REFRESH_COOLDOWN_SECS`). `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS` changes the source-scan age threshold; `0` disables only that trigger. Never for data dirs under the OS temp dir, and never for `search --no-maintenance`. Failed catch-ups back off for 1 h, then 6 h; three failures trip the breaker until any run completes. | On by default. `CASS_AUTO_REFRESH=0` disables globally. `--robot-meta` reports `index_freshness.auto_refresh.{outcome,trigger,pid,consecutive_failures,detail}`; an overdue source scan uses trigger `source-scan-overdue`. |
| **OS scheduler** (`cass schedule install`) | launchd LaunchAgents (macOS) or systemd user timers (Linux): an **incremental** job every 15 min and a **nightly** job (03:00) that performs a full source census with conditional lexical rebuilding, then one bounded `models backfill --scheduled` worker per tier (fast/hash always; quality/MiniLM when installed). Due remote-source syncs run first. Priority is delegated to the OS: launchd jobs set `Nice=15` and `ProcessType=Interactive`, without `LowPriorityIO`: launchd throttles the I/O of `Background` jobs and of `Standard` ones (an unset `ProcessType`), which starved scheduled indexing on macOS (#538). systemd units set `Nice=19`, `IOSchedulingClass=idle` and `CPUSchedulingPolicy=idle`. | On the timer, even when no cass process is running; survives reboots (`Persistent=true` / launchd). | `cass schedule install [--interval-mins 15] [--nightly-hour 3] [--no-nightly] [--no-semantic] [--dry-run]`; `cass schedule status`; `cass schedule uninstall`. |
| **Resident daemon timer** | The warm-model daemon (`cass daemon`, started by hand or auto-spawned by a human-mode semantic/hybrid search with `--daemon`; robot searches never spawn it) can also kick an incremental background index while it is resident. | Every `CASS_DAEMON_INDEX_INTERVAL_SECS` seconds while the daemon lives (it exits after its idle timeout). | Off by default; `CASS_DAEMON_INDEX_INTERVAL_SECS=900` recommended. |

Idle awareness: scheduled work skips a run when the machine is under severe load (Linux `/proc/loadavg` + PSI; macOS `sysctl vm.loadavg`). On macOS you can additionally require the console to have been idle — `CASS_RESPONSIVENESS_MIN_USER_IDLE_SECS=600` makes the nightly job and scheduled semantic backfill wait until nobody has touched the keyboard for ten minutes (the gate fails open where idle time is unavailable). Foreground `cass index` is never gated.

The source-scan interval is separate from health's 30-minute stale threshold. It checks completed-scan metadata without walking provider directories on the read path. Five minutes is an eligibility threshold, not a timer or a completion guarantee: a read must occur, and the cooldown, archive lock and failed-run breaker still apply. A completed no-op scan resets the cadence too. For continuous updates, run `cass index --watch`; for indexing while no one searches, install the scheduler. Set `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS=0` to keep stale/partial/pending catch-up while disabling periodic source checks on reads; this does not disable the resident daemon timer.

**Semantic catch-up in background runs.** Search refuses a semantic index that is behind the archive, and every ingest moves the archive ahead. Before, semantic search stayed off after any catch-up until someone reran `cass index --semantic`. Now every `cass index --background` run (stale-on-read catch-up, the scheduler's incremental job, the daemon timer) also embeds the messages ingested since the semantic index's embed watermark, then republishes it. Three limits apply:

- It runs only when that index already exists for the configured embedder and carries that embedder's own watermark. `cass index --semantic` sets it, and so does a `cass models backfill` batch that publishes its tier or finds it unchanged. It never starts a full semantic build.
- It never uses the external embedder.
- A semantic failure is logged and never fails the lexical run.

Each embedder keeps its own watermark, so a hash-tier run never vouches for an older MiniLM index. Deleting messages (`forget`, purge, dedup) or changing a conversation's identity clears every watermark: the next `cass index --semantic` then re-embeds in full, while the next backfill batch reconciles the tier against the archive and records a new one. Watermarks written by cass versions before per-embedder watermarks are not trusted, so after upgrading, the first `cass index --semantic` is a full pass, or the next backfill batch records the watermark.

After an upgrade, the storage engine repairs and migrates an existing archive once, on its first writable open; that pass copies and rewrites the whole archive. Background runs (stale-on-read catch-up and scheduled jobs) never start it on an archive larger than `CASS_INDEX_INTEGRITY_PREFLIGHT_MAX_BYTES` (default 2 GiB): they exit 7 with kind `migration-repair-pending`, touch nothing, and `cass schedule status` names the cause. Run `cass index --full` in the foreground at a quiet time to perform it once; it keeps the original as a `.pre-migration-bak` copy, so plan for that much free space.

For a slow hosted disk, start with `cass schedule install --interval-mins 60` and measure before shortening the interval. On Linux, `cass index --json` reports `indexing_stats.bytes_written`: the process block-write counter increase during indexing, including final checkpointing. It measures physical writes across all indexing layers, not just new transcript bytes or lexical segments; a cache-backed filesystem can report zero. The field is omitted when the counter is unavailable, including on other platforms. Check this alongside `elapsed_ms` on both changed-source and unchanged-source runs.

Nightly indexing retains `index --full` source coverage because timestamp-only connectors can miss restored files with old modification times. Connectors with valid durable source observations can reuse unchanged sources. When a completed checkpoint matches the archive and the lexical index passes validation, new messages are indexed inline. Missing or invalid checkpoint evidence, sparse or corrupt lexical assets, deferred lexical updates, and provenance repairs retain authoritative rebuilding from SQLite. Explicit `cass index --full` and `--full --force-rebuild` keep their existing repair behavior.

The nightly census still pays for source discovery and archive integrity, salvage, analytics, and FTS maintenance where required. A run that resumes an interrupted lexical rebuild can finish canonical recovery before returning; source discovery resumes on a later indexing run. Disappearing source files do not erase the preserved canonical history.

Each semantic worker retains its loaded model across its admitted batches and releases the previous batch's messages, vectors, storage handle, and lock at every checkpoint. `CASS_SCHEDULE_MAX_BACKFILL_BATCHES` bounds total attempts across tiers. Standalone `cass models backfill --max-batches N` uses the same worker; its default remains one batch.

Everything a scheduled job did is recorded under `<data_dir>/schedule/` (`state.json`, `runs.jsonl`, per-job logs) and the last stale-on-read spawn under `<data_dir>/auto-refresh-state.json` / `auto-refresh.log`; `cass schedule status --json` reads all of it.

```bash
# See what would be registered, then register it
cass schedule install --dry-run
cass schedule install

# Run a job by hand (what the units invoke); --force ignores load/idle gates
cass schedule run --job incremental --json
cass schedule run --job nightly --force

# Inspect
cass schedule status --json
cass search "auth" --robot --robot-meta | jq '._meta.index_freshness.auto_refresh'
```

### When the Index Is Missing: Repair Without Blocking the Search

Stale-on-read catch-up handles an index that is *behind*. A search can also find
the lexical index *missing or unusable*: a first run, a rebuild that never
finished, a schema change. The search then has three choices: answer from what
exists, rebuild before answering, or refuse. cass picks by the size of the job
and by who is asking.

| Situation | What `cass search` does |
|-----------|------------------------|
| A readable index exists but its checkpoint metadata is stale | Searches the existing index and leaves the heavy repair to an index run |
| No usable index, and the archive is within the inline repair budget (`CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES`, default 1 GiB, database plus WAL) | Rebuilds from SQLite inline, then answers. Robot callers get a bounded refusal instead when the ingest-quarantine circuit breaker is active |
| No usable index, and the archive is over that budget | Refuses with exit 5 `maintenance-required` **and starts a detached run**: `cass index --background` when there is no index at all, which rebuilds it from the archive, or `cass index --full --background` when an index exists but cannot be used. The error hint names its pid |
| Robot caller, existing index whose incomplete checkpoint the cheap metadata refresh cannot reconcile | Refuses with exit 5 `checkpoint_incomplete` and starts the matching background run (`--full` above the size budget, plain `cass index` below it) |
| A rebuild is already running and no searchable generation exists | Robot callers get exit 7 `index-busy` immediately, with `N of M conversations processed` when the rebuild has recorded progress. Human callers wait up to `CASS_SEARCH_ACTIVE_REBUILD_WAIT_MS` (30 s) for it to publish |

**Why the search never runs a large rebuild itself.** A rebuild inside the
search process lives only as long as that process, and an agent's search is
almost always wrapped in a timeout: cass's own robot budget, or the agent
harness's command limit. On a large archive the rebuild commits nothing until
its first batch completes, so a killed rebuild keeps no progress. On one real
11 GB archive, a search-driven rebuild reached 160 of 4,324 conversations in
30 seconds (19 of them spent waiting on the in-flight byte budget) with
`committed_offset` still 0 when the search's budget ended it. The next search
started again from zero. Telling the agent to run `cass index --full` itself
failed the same way, because that command ran under the same timeout. The index
never converged. A detached child in its own process group survives the search,
so the rebuild finishes and the next search answers.

**What the caller sees.** The hint says what cass did and what to do next, so an
agent never has to guess whether to run maintenance itself:

```json
{"error": {"code": 5, "kind": "maintenance-required",
  "message": "Automatic lexical repair was not started after detecting searchable lexical metadata missing: ...",
  "hint": "cass started `cass index --json --background` as a detached process (pid 62704) to rebuild the search index. Retry this search after it finishes; `cass status --json` shows its progress under .rebuild. Do not run `cass index --json` yourself meanwhile: it would exit 7 (index-busy).",
  "retryable": true}}
```

When no child is started, the hint says why: a run already holds the index
lock; a recent spawn is still inside its cooldown (it may still be starting, or
it failed, with the log path); earlier spawns failed and the breaker backed off
or tripped (with the failure detail); `CASS_AUTO_REFRESH=0`; or the spawn itself
failed. Those hints name the foreground command and warn that it needs a process
that is not killed by a short timeout.

**Guard rails.** The handoff reuses the stale-on-read machinery, so the same
limits apply: one spawner at a time (a file lock), the 5-minute cooldown, the
failure breaker (1 h, then 6 h, tripped after three failures), and the
`index-run.lock` that keeps two indexers from ever running together. Data dirs
under the OS temp dir and `TUI_HEADLESS` harnesses never spawn, and
`search --no-maintenance` never spawns anything. Under `--timeout`, a wait for an
active rebuild stops at nine tenths of the time remaining, so the caller
receives the `index-busy` verdict rather than an empty timed-out result.

**Measured end to end** (release build, an isolated data dir with 30 sessions,
lexical index moved aside, inline budget forced to one byte): the search
answered in 0.09 s with the spawned pid in its hint, the background index
published about 10 s later, and the next search reported all 60 matching
messages (50 returned at `--limit 50`). With `CASS_AUTO_REFRESH=0` the same sequence never recovered within
180 s, which is the behaviour every large archive had before.

## 🔍 Deep Dive: Internals

### The TUI Engine (Elm Architecture on FrankenTUI)
The interactive interface (`src/ui/app.rs`) uses **FrankenTUI (ftui)**, a Rust TUI framework implementing the Elm architecture (Model-View-Update). The runtime handles terminal lifecycle, event polling, rendering, and cleanup.

1. **Model (CassApp)**: A monolithic struct tracks the entire UI state (search query, cursor position, scroll offsets, active filters, cached details, animation state).
2. **Update**: Each event (key, mouse, tick, resize) maps to a `CassMsg` variant. The `update()` function produces `Cmd` effects (async tasks, ticks, quit).
3. **View**: The `view()` function renders the current state to an ftui `Frame`. The runtime diff engine minimizes terminal writes using Bayesian strategy selection.
4. **Adaptive Budget**: A 120 ms total frame budget (render 24 ms, present 12 ms, diff 6 ms; frames are never skipped) with PID-controlled degradation automatically simplifies rendering (borders, animations) when frame times exceed budget.
5. **Background Tasks**: Search queries, indexing, and analytics run on background threads via `Cmd::Task`, with results delivered as messages.

```mermaid
graph TD
 Input([User Input]) -->|Key/Mouse/Tick| Runtime
 Runtime -->|CassMsg| Update[Model::update]
 Update -->|Cmd| Runtime
 Update -->|State Change| View[Model::view]
 View -->|Frame| DiffEngine[Bayesian Diff]
 DiffEngine -->|Minimal Writes| Terminal

 Update -->|Cmd::Task| Background[Background Thread]
 Background -->|Result Msg| Runtime
```

### Storage Strategy
Data integrity is paramount. `cass` treats the SQLite database (`src/storage/sqlite.rs`, powered by frankensqlite) as the source of truth for conversations. History grows by insertion, and rows change only where the source changed:

- **Messages are inserted, not rewritten**: when an agent adds a message to a conversation, cass inserts a new row linked to the conversation ID. There are exceptions:
  - A Codebuff/Freebuff message whose content or metadata changed under the same native ID is updated in place.
  - Conversation rows are updated as they grow: end time, last message index, token summaries, title and metadata.
  - Deduplication, `forget` and purge delete rows.
- **Deduplication**: messages are keyed by `UNIQUE(conversation_id, idx)`. New conversations are written with batched plain `INSERT`s, with the unique index as the backstop. Appends to a known conversation use `INSERT OR IGNORE`, so an agent re-writing a file cannot store a message twice. BLAKE3 content hashes are used only in memory, as merge fingerprints.
- **Versioning**. Production creates a fresh database with one combined `full_schema_v13` step and then applies v14–v24. A new database records versions 13–24 in `_schema_migrations`. Each step commits separately. The v1–v12 SQL is compiled only into tests.

---

## 🛡️ Index Resilience & Recovery

`cass` treats search indexes as derived assets. The SQLite archive is authoritative; lexical and semantic search data can be rebuilt from it.

### Schema Version Tracking

Every lexical generation stores a `schema_hash.json` file containing the schema fingerprint:

```json
{"schema_hash":"quill-fslx-schema-v9-unicode-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}
```

### Automatic Recovery Scenarios

| Scenario | Detection | Recovery |
|----------|-----------|----------|
| First run | No SQLite archive and no lexical index | `cass index --full` discovers sessions and creates both |
| Missing lexical index | No readable lexical asset | Rebuild from SQLite into scratch space, then publish |
| Schema mismatch | Hash differs from current | Rebuild derived lexical asset from SQLite |
| Corrupted metadata | Invalid or missing lexical metadata | Ignore the broken derivative and rebuild from SQLite |
| Semantic not ready | Model/vector assets absent or still backfilling | Continue lexical search and report semantic fallback/readiness |

### Manual Recovery

```bash
# Check the current truth surface first
cass triage --json
cass health --json
cass status --json

# If not ready, run the first targeted command from recommended_commands[].
# For a fresh data dir this is usually:
cass index --full --json --no-progress-events --data-dir <same-data-dir>
```

Manual rebuild commands are for first setup, explicit operator refresh, or cases where `recommended_commands[]` asks for them. A normal missing/stale lexical asset should be repaired as derived state from SQLite, not treated as lost user data.

### Design Principles

1. **Never lose source data**: `cass` only reads agent files, never modifies them
2. **SQLite is the source of truth**: Derived lexical and semantic assets can be rebuilt
3. **Atomic publish**: Rebuilt assets are prepared in scratch space and published only when complete
4. **Graceful degradation**: Hybrid search continues as lexical when semantic enrichment is unavailable

### Index Recovery & Self-Healing

`cass` maintains multiple layers of redundancy to recover from corruption or schema changes:

**Schema Hash Versioning**:
Each lexical generation stores a `schema_hash.json` file containing a hash of the current schema definition. On startup:
1. If hash matches → open existing index
2. If hash differs → schema changed, trigger rebuild
3. If file missing/corrupted → assume stale, trigger rebuild

This ensures that version upgrades with schema changes can rebuild the lexical derivative without user intervention.

**Automatic Rebuild Triggers**:
| Condition | Detection | Action |
|-----------|-----------|--------|
| Schema version change | Hash mismatch in `schema_hash.json` | Full rebuild |
| Missing Quill publication manifest | Quill can't open index | Rebuild and publish a fresh derivative |
| Corrupted index files | Lexical reader open fails | Rebuild and publish a fresh derivative |
| Explicit request | `--force-rebuild` flag | Rebuild derived search assets from the canonical SQLite archive |

**SQLite as Ground Truth**:
The SQLite database serves as the authoritative data store. Lexical rebuilds reconstruct the Quill index from SQLite:
```rust
// Iterate all conversations from SQLite
// Re-index each message into a fresh Quill index
// Progress tracked via IndexingProgress for UI feedback
```

This means corrupted lexical data is a repairable derivative-state problem. Operators should start with `cass triage --json` for the exact next command, or read `cass health --json` / `cass status --json` for the narrower readiness snapshot.

### Database Schema Migrations

The current SQLite schema is version 24. The `_schema_migrations` table records applied steps. See `CURRENT_SCHEMA_VERSION` and `POST_TAIL_CACHE_MIGRATION_STEPS` in `src/storage/sqlite.rs`.

| Version | Migration | Version | Migration |
|---------|-----------|---------|-----------|
| 1 | `core_tables` | 12 | `model_dimensions` |
| 2 | `fts_messages` | 13 | `plan_token_rollups` |
| 3 | `fts_messages_rebuild` | 14 | `fts_contentless` |
| 4 | `sources` | 15 | `conversation_tail_state_cache` |
| 5 | `provenance_columns` | 16 | `drop_redundant_message_conv_idx` |
| 6 | `source_path_index` | 17 | `drop_message_created_idx` |
| 7 | `msgpack_columns` | 18 | `conversation_tail_state_hot_table` |
| 8 | `daily_stats` | 19 | `conversation_external_lookup` |
| 9 | `embedding_jobs` | 20 | `conversation_external_tail_lookup` |
| 10 | `token_analytics` | 21 | `conversation_context_index` |
| 11 | `message_metrics` | 22 | `forgotten_sources` |
| — | — | 23 | `forgotten_conversations` (durable shared-store session tombstones) |
| — | — | 24 | `semantic_coverage` (current) |

#### Upgrading from v0.11.0 to v0.12.0

The database moves from schema 23 to 24 on a supported writer open, but **the
database schema is not what stops search**: v0.12.0 can search a schema-23
database without migrating it. What v0.12.0 cannot reuse is a lexical index
built by v0.11.0 because v0.12.0 changed the lexical tokenizer format
(`…-hyphen-…` -> `…-unicode-hyphen-…`).

- On a **writable** data directory, ordinary `cass search` rebuilds the lexical
  index automatically (leaving the DB at schema 23), which can take substantial
  time on large archives.
- On a **read-only** data directory or with `--no-maintenance`, `cass search`
  exits `5` (`lexical-rebuild` or `maintenance-required`) until the lexical
  index is rebuilt with the new binary (`cass index --full` on a writable copy).
- **Absolute path pinning:** The lexical checkpoint records the database's
  absolute path. A copy published at a different path from where it was indexed
  needs a lexical rebuild even when both sides run the same `cass` version —
  run the migrating `cass index` at the path the copy will be served from.
- **Zero-downtime rollout for read-only copies:** Install v0.12.0 on a side
  path, keep v0.11.0 serving, migrate and test a writable copy at the serving
  path with v0.12.0, and swap the binary last.
- **Rollback behavior:** v0.11.0 can read (search) a schema-24 database after
  rebuilding the lexical index into its own format on a writable directory
  (alternating v0.11.0 and v0.12.0 on one writable directory rebuilds on every
  switch), but v0.11.0 `cass index` refuses schema-24 (`schema_version 24 is
  newer than supported version 23`), so rolling back for indexing requires a
  pre-migration snapshot.

1. Keep the original executable. Stop watchers, background indexing and other
   writers. Run the following read-only check with the new binary. Set
   `CASS_DATA_DIR` to the archive you intend to inspect. For an external
   database, also put `--db "/path/to/archive.db"` before the subcommand.

   ```sh
   cass status --json --data-dir "$CASS_DATA_DIR" | jq '{schema: .database.schema, index: .index.status, reason: .index.reason}'
   ```

   This checkout reports `meta_version`, `migration_version` (the latest
   committed step), `supported_version`, `status` and `next_action`. A null
   or absent schema means no verdict, including on older releases.
   `upgrade_pending` identifies an older version. For `markers_disagree`,
   repeat with writers stopped and inspect a private copy before resuming.
   For `newer_than_supported`, use the matching writer. An attempted index
   can return exit 5 with `archive-schema-too-new`. Avoid editing either marker.
2. Take a consistent offline snapshot of the entire data directory and any
   external database family. Include WAL, SHM, engine sidecars, lexical
   generations and checkpoints. Keep a frozen copy separate from the rehearsal.
   Allow space for the snapshot, a working copy, WAL growth, temporary files
   and a replacement index alongside the existing generation. Check each
   volume. Measure peak usage and elapsed time on your own archive.
3. Rehearse with an isolated home and source configuration. Point both the data
   directory and any external database at the **working copy**. Run one
   `cass index --json`, then recheck status and known searches with
   `--mode lexical --no-maintenance`. Use `cass index --full --json` if the
   derived index still needs a full rebuild. A moved checkpoint may also need
   refreshing. Verify expected session and message identities across a restart
   before scheduling the same steps on the live archive.
4. If interrupted, keep the stopped archive intact for diagnosis. To roll back,
   restore the complete frozen snapshot as a unit at its original paths and
   verify it with the old binary before restarting writers. Never mix an old
   database with newer sidecars. A rescan cannot recover missing source files.

**Safe Files** (never deleted during rebuild):
- `bookmarks.db` - Your saved bookmarks
- `tui_state.json` - UI preferences
- `sources.toml` - Remote source configuration
- `.env` - Environment configuration

**Backup and Retention Policy**: Migration/rebuild backups preserve user data and
are not treated as disposable source evidence. Derived lexical publish backups
use the bounded retention policy documented above, while quarantined artifacts
and repair candidates persist until an operator runs an explicit, fingerprinted
cleanup flow.

---

## ⏱️ Watch Mode Internals

The `--watch` flag enables real-time index updates as agent files change.

### Debouncing Strategy

```
File change detected
       ↓
[2 second debounce window]  ← Accumulate more changes
       ↓
[5 second max wait]         ← Force flush if changes keep coming
       ↓
[pause after the last scan] ← 20 times as long as it took, 3 to 30 seconds
       ↓
Re-index affected files
```

- **Debounce**: 2 seconds (wait for burst of changes to settle)
- **Max wait**: 5 seconds (don't wait forever during continuous activity)
- **Pause**: 20 times as long as the last scan took, at least 3 and at most 30
  seconds, so that continuous activity cannot keep the CPU busy. On a small
  archive a new message is usually searchable within about 10 seconds. When
  scans take 1.5 seconds or more, the pause is 30 seconds.
  `--watch-interval <seconds>` sets a fixed pause instead.
  With `--verbose`, the log shows every scan's duration and the pause after it.

The debounce only batches events. On Unix, regular Codex `rollout-*.jsonl`
files, primary Claude Code JSONL logs, and local Pi Agent / Oh My Pi `.jsonl`
logs can publish a bounded prefix while a writer continues appending, including
a writer that keeps its writable descriptor open. Admission fixes a byte limit
and captures only records ending in a newline within that limit. The parser
and enrichment read the same private immutable view; file identity and a
content hash bind it to the original source. Later appends wait for another
pass. A trailing partial record, even valid JSON without its newline, is not
admitted by this live-prefix path. Pi/OMP retain the pinned parser's 100 MiB
source limit and preserve native session IDs, branch order, and OMP profiles.

Prefix publication does not certify EOF. Its durable receipt retains the byte
boundary and normalized-message overlap, and the source stays queued for
retry without advancing a complete-source watermark. Each retry reparses a
bounded prefix through the pinned parser and validates the earlier projection
before canonical message insertion. If the bytes of the published part
changed, as when Claude Code writes a new header into a session it resumes,
the source is admitted only if every message published before is still there,
unchanged and at the same index. Otherwise it fails closed and requires source
reconciliation. Raw-mirror capture, when enabled, retains
the same admitted bytes. An advisory lock still defers the source. Settled EOF
and abandoned-tail recovery retain their existing inactivity checks.

Compressed Codex rollouts, Claude Desktop sidecars, Pi/OMP SQLite stores and
remote mirrors, non-Unix systems, and other formats retain their existing
admission behavior. For sources that remain deferred,
recent writes wait for `CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS` (default
120 seconds), and open-writer or advisory-lock evidence can defer them longer.
For the earlier conservative Claude Code path, 123 s, 139 s and 189 s were
measured on a synthetic appended session. Lowering the window shortens that
wait, at the cost of parsing files
that may still be changing. No sub-ten-second end-to-end latency is guaranteed
by the debounce settings.

These prefix paths do not qualify the broader multi-provider stable-prefix
bead or establish a measured watch-to-search latency. See
[the Codex implementation and qualification notes](docs/planning/CODEX_STABLE_PREFIX_INGEST_2026-11-23.md)
for the byte/receipt contract, regression matrix, and remaining boundaries.

### Path Classification

Each file system event is routed to the appropriate connector:

```
~/.claude/projects/foo.jsonl  → ClaudeCodeConnector
~/.codex/sessions/rollout-*.jsonl[.zst] → CodexConnector
~/.aider.chat.history.md → AiderConnector
```

### State Tracking

Watch mode maintains `watch_state.json`, one scan watermark (ms) per connector under a short connector code (`cd` Claude, `cx` Codex, `gm` Gemini, ...):

```json
{"v":1,"m":{"cd":1699900000000,"cx":1699900000000}}
```

The global `last_scan_ts` and `last_indexed_at` watermarks live in the SQLite `meta` table, not in this file.

### Incremental Safety

- **File-level filtering only**: When a file is modified, the entire file is re-scanned
- **1-second mtime slack**: Accounts for filesystem timestamp granularity
- **No per-message filtering**: Prevents data loss when new messages are appended
- **Completed-source reuse is a build-time property**: a source that was fully ingested and has not changed is skipped, but only in builds whose `Cargo.lock` resolves every dependency from a registry or git source. A build with a local path dependency or `[patch]` reparses every source on every incremental run. `cass capabilities --json` reports which applies as `source_ingest_reuse.{enabled,disabled_by}` (GH #426). Release binaries have it on.
- **SSH mirrors have independent root receipts**: each configured path keeps its own successful-scan fingerprint, including when several paths belong to the same SSH source. Unchanged roots require a filesystem metadata walk instead of transcript parsing. The receipt also tracks parser, connector-selection, path-mapping and exclusion-policy changes. Legacy receipts are refreshed on the first successful scan after upgrading (GH #574). Explicit `cass sources reingest` still rereads its selected roots and saves successful-scan receipts for the next ordinary index.
- **Pi/OMP reuse completed transcripts individually**: when a mirror changes, only new or changed JSONL files are parsed. Adding a sibling does not invalidate completed transcripts; SQLite stores retain directory and WAL checks. Newly synced files remain discoverable even when rsync preserves an old mtime. A scan error in an earlier root does not revoke a later transcript's independent completion receipt. The failed run still reports its error, holds its scan watermark and does not certify a new root receipt. `cass index --full` bypasses both root and file reuse.

- **SSH sync retains pending indexing across retries**: an interrupted, failed, or incomplete index leaves durable work for the next `cass sources sync`, even when that retry transfers zero files. `--no-index` leaves that work pending; `--dry-run` does not change it. A source without a matching completion record receives one ordinary incremental index before clean zero-transfer syncs can skip indexing. Completion records follow the selected archive, source configuration and ingest policy, and are invalidated when history or source/agent configuration is removed or changed.

Source operations use the archive you select: `sources sync`, `sources reingest`, and `sources setup` honor global `--db` and accept `--data-dir` for an explicit mirror and derived-index location. With `--db` alone, mirrors, locks and derived assets follow the selected database's directory. For example, `cass --db /archives/work.db sources reingest --from-mirror --data-dir /archives/work-data --json` reads the mirrors in `/archives/work-data` into `/archives/work.db`.

### Codex Token Backfill

Codex `event_msg` `token_count` usage is attached to the nearest preceding assistant turn during indexing.
If you indexed Codex sessions before this behavior existed, backfill usage coverage with:

```bash
cass index --full
cass analytics rebuild --track a
```

### Rebuilding Analytics Rollups

`cass analytics rebuild` re-derives the Track A rollups (`message_metrics`,
`usage_hourly`, `usage_daily`, `usage_models_daily`) from messages already in
the archive; it never re-parses raw session files.

An unwindowed Track A rebuild (including unwindowed `--track all`) also
refreshes the `daily_stats` session-count cache from canonical conversations
and messages. This adds a complete, paginated pass over those rows. Windowed
rebuilds and Track-B-only rebuilds leave this cache unchanged.

On a large archive a full rebuild is a long single-core job, so daily
refreshes should be windowed:

```bash
# Full rebuild (every rollup row dropped and recomputed)
cass analytics rebuild

# Only recompute the last two UTC days; older rollups are left untouched
cass analytics rebuild --days 2
cass analytics rebuild --since -2d        # same window, relative syntax
cass analytics rebuild --since 2026-08-20 # from a date
```

The window is widened to the start of the UTC day containing the cutoff,
because rollups are bucketed by day and hour. Progress is logged per 10k
messages (`analytics_rebuild_progress`). Across analytics commands, `--days`
and `--since` are mutually exclusive, and malformed or reversed time bounds
return a usage error instead of silently running an unfiltered query.
`--until`, `--agent`, `--workspace`
and `--source` are query-time filters and are rejected here rather than
silently ignored. `--track b` also rejects `--since`/`--days`; with `--track
all`, the window applies to Track A while Track B still rebuilds the complete
`token_usage` ledger. `cass analytics validate` likewise rejects every query
filter because its invariant checks always cover the complete analytics
database.

The TUI analytics dashboard never rebuilds rollups in-process: when rollups are
missing it spawns a detached `cass analytics rebuild` child, logs it to
`<data_dir>/analytics-rebuild.log`, and reports the pid in the status line;
reopen the dashboard once the rebuild finishes.

---

## 🐚 Shell Completions

Generate tab-completion scripts for your shell.

### Installation

**Bash**:
```bash
cass completions bash > ~/.local/share/bash-completion/completions/cass
# Or: cass completions bash >> ~/.bashrc
```

**Zsh**:
```bash
cass completions zsh > "${fpath[1]}/_cass"
# Or add to ~/.zshrc: eval "$(cass completions zsh)"
```

**Fish**:
```bash
cass completions fish > ~/.config/fish/completions/cass.fish
```

**PowerShell**:
```powershell
cass completions powershell >> $PROFILE
```

### What's Completed

- Subcommands (`search`, `index`, `stats`, etc.)
- Flags and options (`--robot`, `--agent`, `--limit`)
- File paths for relevant arguments

---

## System Requirements

- **CPU**: any x86_64 or ARM64 processor. Semantic search runs on a pure-Rust inference backend (frankensearch/native) with runtime-dispatched SIMD — NEON on Apple Silicon, AVX2/FMA when present on x86, SSE2/scalar fallback otherwise — so there is no AVX requirement and no `SIGILL` hazard (the historical ONNX Runtime dependency was removed in cass#308).
- **OS**: Linux, macOS, or Windows
- **Linux glibc**: Pre-built Linux binaries require **glibc 2.28+**: Debian 10+, Ubuntu 20.04+, RHEL/Rocky/Alma 8+, Amazon Linux 2023. They are cross-built against a pinned 2.28 floor (`cargo zigbuild --target <arch>-unknown-linux-gnu.2.28`). On the v0.10.0 artifacts, `objdump -p cass` shows `GLIBC_2.28` for both amd64 and arm64. Older systems (e.g. Ubuntu 18.04 with glibc 2.27) should build from source with `cargo install --git https://github.com/Dicklesworthstone/coding_agent_session_search`. The install script checks the host's glibc (`ldd --version`) before downloading a Linux prebuilt binary. If it is older than 2.28, the script warns and builds from source instead. `--from-source` forces that route, and `--artifact-url` skips the check for an artifact you choose.
- **`sqlite3` command-line tool (optional)**. CASS uses the stock CLI in four places.
  - Repairing conflicting `fts_messages` definitions on writable opens of older archives
  - Reading metadata from a historical bundle when the native probe fails
  - Extracting historical rows with `.recover` for import into a temporary FrankenSQLite database
  - Scrubbing FTS metadata from a staged copy

  Read-only opens never use `sqlite3` to rewrite the schema. When a catalog
  conflict prevents counting, `cass status --json` and `cass health --json`
  return null counts and recommend a read-only inspection. Back up the complete
  archive, including sidecars, and run `cass doctor --rebuild-canonical-fts --dry-run --json`
  on a copy. The `conflicting_fts_schema` plan requires `sqlite3` on `PATH` for
  `--yes`. Repair requires exactly two FTS5 definitions. It removes one
  without a root page and refuses to discard a live root. The schema
  change can persist even if a later parity check fails.
  The historical metadata fallback is best effort. Salvage
  that needs `.recover` requires a CLI build with recovery support.
- **Disk**: Sufficient space for the search index (varies with session history size)

---

## 🚀 Quickstart

### 1. Install

**Recommended: Homebrew (Apple Silicon macOS + Linux)**
```bash
brew install dicklesworthstone/tap/cass

# Update later
brew upgrade cass
```

The Homebrew tap installs prebuilt release tarballs (not bottles) for Linux and Apple Silicon macOS. On Intel macOS, use the install script with `--from-source`.

**Windows: Scoop**
```powershell
scoop bucket add dicklesworthstone https://github.com/Dicklesworthstone/scoop-bucket
scoop install dicklesworthstone/cass
```

**Alternative: Install Script**
```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/coding_agent_session_search/main/install.sh?$(date +%s)" \
  | bash -s -- --easy-mode --verify
```

**Alternative: GitHub Release Binaries**
1. Download the asset for your platform from GitHub Releases.
2. Verify `SHA256SUMS.txt` against the downloaded archive.
3. Extract and move `cass` into your PATH.

Example (Linux x86_64, replace `VERSION` with an explicit release tag):
```bash
VERSION=v0.12.0  # an explicit release tag from the Releases page
curl -L -o cass-linux-amd64.tar.gz \
  "https://github.com/Dicklesworthstone/coding_agent_session_search/releases/download/${VERSION}/cass-linux-amd64.tar.gz"
curl -L -o SHA256SUMS.txt \
  "https://github.com/Dicklesworthstone/coding_agent_session_search/releases/download/${VERSION}/SHA256SUMS.txt"
sha256sum -c SHA256SUMS.txt
tar -xzf cass-linux-amd64.tar.gz
install -m 755 cass ~/.local/bin/cass
```

### 2. Launch
```bash
cass
```
*On first run, `cass` starts a full index in the background (a detached, low-priority `cass index --full` that keeps going if you quit) and shows its progress in the status line. Search goes live, without a restart, as soon as the first index is published. Until then there are no results; if automatic indexing is off (`CASS_AUTO_REFRESH=0`) or cannot start, the status line says so and names `cass index --full`.*

### 3. Usage
- **Type to search**: "python error", "refactor auth", "c++".
- **Wildcards**: Use `foo*` (prefix), `*foo` (suffix), or `*foo*` (contains) for flexible matching.
- **Navigation**: `Up`/`Down` to select, `Tab` (or `Alt+l`) to focus the detail pane. `Ctrl+N`/`Ctrl+Shift+N` step through query history; `Ctrl+R` cycles it.
- **Filters**:
    - `F3`: Filter by Agent (e.g., "codex").
    - `F4`: Filter by Workspace/Project.
    - `F5`/`F6`: Time filters (Today, Week, etc.).
- **Modes**:
    - `F2`: Next theme (`Shift+F2` previous; 19 presets).
    - `F12`: Cycle ranking mode (recent → balanced → relevance → quality → newest → oldest).
    - `Ctrl+B`: Toggle rounded/square borders.
- **Actions**:
    - `Enter`: Open selected result in contextual detail modal (defaults to Messages tab).
    - `Enter` with no selected hit: submit query behavior (no-op if empty).
    - `F8`: Open selected hit in `$EDITOR`.
    - `Ctrl+Enter`: Add current result to queue (multi-open).
    - `Ctrl+O`: Open all queued results in editor.
    - `Ctrl+X`: Toggle selection on current item (`Ctrl+M` opens the detail modal, like `Enter`).
    - `Alt+B`: Bulk actions menu (when items selected).
    - `Ctrl+Y` / `Alt+Y` / `Ctrl+Shift+C`: Copy file path / snippet / content to clipboard.
    - `Alt+E`: Bookmark the selected hit (same store as `cass bookmarks`; a second press keeps one bookmark).
    - `/`: Find text within detail pane; `Enter` advances matches; `n`/`N` cycle contextual session hits; `Esc` closes the modal.
    - `Ctrl+Shift+R`: Trigger manual re-index (refresh search results).
    - `Ctrl+Shift+Del`: Reset TUI state (clear history, filters, layout).

### 4. Multi-Machine Search (Optional)

Aggregate sessions from your other machines into a unified index:

```bash
# Add a remote machine
cass sources add user@laptop.local --preset macos-defaults

# Sync sessions from all sources
cass sources sync

# Check source health and connectivity
cass sources doctor
```

See [Remote Sources (Multi-Machine Search)](#-remote-sources-multi-machine-search) for full documentation.

---

## 🛠️ CLI Reference

The `cass` binary supports both interactive use and automation.

```bash
# Interactive
cass [tui] [--data-dir DIR] [--once] [--asciicast FILE]

# Indexing
cass index [--full] [--watch] [--background] [--data-dir DIR] [--idempotency-key KEY]
cass schedule install [--interval-mins 15] [--nightly-hour 3] [--no-semantic] [--dry-run]
cass schedule status --json

# Search
cass search "query" --robot --limit 5 [--timeout 5000] [--explain] [--dry-run]
cass search "error" --robot --aggregate agent,workspace --fields minimal
cass pack "query" --robot --max-tokens 12000 [--limit 40] [--sessions-from FILE|-]
cass pack "query" --robot --freshness-policy strict --freshness-window-seconds 604800 --require-evidence
cass pack "query" --robot --max-tokens 4000 --max-evidence 8 --max-sessions 3 --max-excerpt-chars 600

# Inspection & Health
cass triage --json                    # One-shot agent preflight with exact next command
cass status --json                    # Quick health snapshot
cass health                           # Minimal pre-flight check (<50ms)
cass capabilities --json              # First-stop agent self-description
cass introspect --json                # Full API schema
cass swarm status --json              # Read-only Beads/Agent Mail/git/rch swarm snapshot
cass swarm work-packet --json         # Advisory claim packet; no mutations
cass swarm lint --json                # Coordination and proof-gap lint
cass context /path/to/session --json  # Find related sessions
cass view /path/to/file -n 42 --json  # View source at line

# Session Analysis
cass export /path/to/session --format markdown -o out.md  # Export conversation
cass expand /path/to/session -n 42 -C 5 --json            # Context around line
cass timeline --today --json                               # Activity timeline

# Remote Sources
cass sources add user@host --preset macos-defaults  # Add machine
cass sources sync                                    # Sync sessions
cass sources doctor                                  # Check connectivity
cass sources mappings list laptop                    # View path mappings

# Utilities
cass stats --json
cass completions bash > ~/.bash_completion.d/cass
```

### Core Commands

`status` separates archive readiness from source currency. `healthy` and
`index.fresh` describe the archive and its searchable index; they do not prove
that session files have been checked recently. The JSON `source_scan` block
reports `last_completed_at_ms`, `age_seconds`, `interval_seconds`, and `overdue`.
The timestamp is the canonical watermark: the start time of the last successfully
completed source scan. Age is measured from that start, rather than its finish.
An overdue scan appears in human output and recommends `cass index` when the
archive is otherwise healthy. The interval follows
`CASS_AUTO_REFRESH_SOURCE_SCAN_SECS` (default 300 seconds; `0` disables the age
check). A missing or invalid completed-scan watermark is unknown (`null`), not
proof of a recent scan. Status reads the recorded metadata without scanning
session files or starting maintenance.

| Command | Purpose |
|---------|---------|
| `cass` (default) | Start TUI (a stale index triggers a detached low-priority catch-up; see *Keeping the Index Fresh*) |
| `cass tui --asciicast FILE` | Run TUI and save terminal output as asciicast v2 |
| `index --full` | Discover sessions and refresh the canonical DB plus derived search assets |
| `index --background` | Same as `index`, but lowers its own CPU/I/O priority first (used by auto-refresh, `schedule`, and the daemon timer) |
| `index --watch` | Foreground watch loop: reindex automatically on file changes |
| `schedule install\|uninstall\|status\|run` | Register incremental (15 min) + nightly (full source census, conditional lexical rebuild, bounded semantic backfill) jobs with launchd / systemd user timers |
| `search --robot` | JSON output for automation pipelines |
| `pack --robot` | Deterministic cited answer packs for agent/human handoffs; reports health, freshness, privacy, and warnings |
| `triage` / `ready` / `preflight` | One-shot agent preflight: readiness, exact next command, docs, schemas, workflows, and recoveries |
| `guide [INTENT]` | Intent-to-command planner (fix-ci, investigate-search-miss, prepare-release, repair-assets, export-session, onboard-source, support-capsule); dry-run by default. With `--apply`, read-only operations evaluate proofs, and guarded adapters can create a support bundle, repair the lexical index or incrementally index staged configured sources. Unsupported operations are reported without being executed |
| `status` / `state` | Health snapshot: index freshness, completed source-scan age and overdue state, DB stats, recommended action |
| `health` | Minimal health check (<50ms on a healthy archive; the strict, mutation-free owner-thread probe shared with `status` has a 30 s hard deadline and never checkpoints a dirty WAL), exit 0=healthy, 1=unhealthy |
| `selftest` | Archive-independent executable probe for installers and binary-promotion gates; exercises an in-memory FrankenSQLite write/read round-trip |
| `capabilities` | First-stop agent self-description: workflow recipes, mistake recoveries, commands, global flags, exit codes, env vars, and limits |
| `introspect` | Full API schema: commands, arguments, response shapes |
| `swarm status --json` | Read-only shared-repo operations snapshot across Beads, Agent Mail metadata, git, build pressure, cass readiness, and proof refs |
| `swarm work-packet --json` | Advisory one-agent packet with readiness, suggested reservations, verification commands, and closeout checklist; it does not claim or reserve |
| `swarm lint --json` | Read-only coordination protocol lint for missing mail, stale reservations, status mismatches, and proof gaps. Without a fixture it lints the repository's live Git, Beads, Agent Mail and evidence providers (the same bounded collection as `swarm status`); `--fixture`, `--fixture-dir --fixture-id` lint recorded input |
| `swarm dependency-drift --json` | Read-only sibling dependency sentinel for Cargo.toml pins, optional local checkout HEAD/dirty state, strict validation commands, and release-risk recommendations |
| `sessions [--workspace DIR] [--current]` | Discover recent session files for follow-up actions |
| `context <path>` | Find related sessions by workspace, day, or agent |
| `view <path> -n N` | View a physical file line. For a search hit use `--source ID --conversation-id CID --message-index N` with its stored `line_number`. |
| `export <path>` | Export conversation to markdown/JSON |
| `export-html <path>` | Export as self-contained HTML with optional encryption |
| `expand <path> -n N` | Show messages around a specific line number |
| `timeline` | Activity timeline with grouping by hour/day |
| `sources` | Manage remote sources: add/list/remove/doctor/sync/mappings |
| `doctor` | Diagnose and repair installation issues (safe, never deletes data) |

Other subcommands (all present in the `Commands` enum in `src/lib.rs`):

| Command | Purpose |
|---------|---------|
| `pages` | The wizard or `--config FILE` builds a searchable static website with optional GitHub Pages or Cloudflare Pages deployment. **On v0.12.0, run `--scan-secrets`, `--verify BUNDLE` and `--preview BUNDLE` separately, without `--config`.** A config can start an export even during a scan. Set and review all filters and the deployment target inside the config. CLI filters can be ignored. Start with a local destination. `--export-only FILE` writes a **plaintext SQLite database**. |
| `pages --share-profile public\|team\|personal` | Set `bundle.share_profile` in the config or choose the profile in wizard step 4. Rules apply to titles, paths, metadata values, messages, search indexes and snippets. `public` covers home paths, usernames, project names, hostnames, email addresses, phone numbers, IP addresses, social-security and card numbers, and internal URLs. `team` covers home paths, email addresses, social-security and card numbers. `personal` rewrites nothing. The default is `public` for plaintext and `team` for encrypted exports. |
| `pages --verify BUNDLE` | Plaintext verification checks the declared profile against each exported text surface, including both indexes, using the verifying account's home directory for home and username rules. Failures report counts. The encrypted profile stays inside the payload, which verification does not open. `export_meta` records profile and counts without values. Profiles do not rewrite credentials. Staged scanning can reject detected secrets, but a clean report cannot guarantee that every secret was detected. Review the content before sharing. |
| `pages key list\|add-password\|add-recovery\|revoke\|rotate --archive BUNDLE` | Manage the key slots of an exported encrypted bundle (LUKS-style: several independently wrapped copies of one data key). Passwords come from an interactive prompt or `--password-stdin` (current password on line 1, new password on line 2), never from argv; `--json` for automation; recovery secrets are printed once and never stored. See `docs/RECOVERY.md` |
| `upgrade` | Check for a newer release and optionally run the same checksum-verified installer the TUI uses (`--check`, `--yes`, `--force`) |
| `man` | Generate the man page to stdout |
| `storage` | On-disk storage footprint by component (DB, WAL, lexical index, raw mirror, semantic, quarantine) |
| `dedup` | Collapse pre-existing duplicate conversation rows (`projects/<rel>` vs `<rel>` external-id twins); dry-run unless `--apply` |
| `support-bundle` | Assemble a redacted, share-safe recovery/support evidence bundle |
| `state` | Quick state/health check (alias of `status`) |
| `onboarding` | Read-only first-run source onboarding + readiness wizard; `--json` for scripts, never launches the TUI |
| `quarantine` | Inspect and manage the conversation-ingest quarantine: `list` (each excluded conversation, plus a `status` grouping by cause, version and retry eligibility with the next command), `retry` (bounded re-ingest plan; `--apply` runs it), `clear` |
| `forget` | Prune archived conversations with repeatable literal `--source-path PATH` or `--source-glob '<glob>'`, `--workspace-glob '<glob>'`, and/or `--older-than 90d`; at least one selector is required. Source paths/globs form a union, intersected with workspace and age. Preview is strictly read-only; add `--apply` to validate the whole selection, commit bounded deletion batches and rebuild derived assets once under the indexing maintenance lock. Oversized optional FTS shadows are retired before writes; lexical rebuilding defaults to the bounded profile. Empty matches skip rebuilding unless an earlier forget needs repair. Age means the last message time, strictly before the reported `before_ms` cutoff; sessions with missing message times are kept. Shared stores such as OpenCode/Devin SQLite databases use durable session identities, so forgotten sessions stay out when siblings change while retained siblings keep updating. Single-session files retain size/mtime tombstones: an unchanged file stays forgotten across incremental/full indexing, and a changed file is indexed again. Source files and raw-mirror captures remain. Use `CASS_EXCLUDE_PATHS` or `CASS_EXCLUDE_WORKSPACES` for prospective exclusion, and `cass mirror prune` for explicit raw-capture retention. Semantic vectors are not rewritten: explicit semantic search reports `semantic-unavailable` and hybrid falls back to lexical until `cass index --semantic` catches up. Readers refuse stale pre-forget generations during repair. If deletion or rebuilding fails, retry the same selectors with `--apply` to finish; `cass index --full` can repair derived data for already-committed deletions |
| `forget --list` / `forget --reinclude` | Inspect recorded exclusions or explicitly release matching records. Use literal `--source-path`, `--source-glob`, or exact `--source-id`, `--agent`, and `--external-id` selectors; supplied selectors are ANDed. Re-inclusion requires a selector and previews by default; add `--apply`, then run `cass index`. Other exclusions and current workspace/path policies remain in force. Historical exclusion records cannot be selected by workspace or age. |
| `fleet upgrade-rehearsal` | Fleet-safe upgrade rehearsal (dry run) with bounded post-upgrade verification; `--live` opts in to SSH probes of configured remotes |
| `lessons list\|search` | Mine and query durable, redacted lessons from local evidence (commits, closed beads, proof manifests) |
| `import chatgpt` | Import or refresh a ChatGPT web export (`conversations.json`) as files the ChatGPT connector can index |
| `release-verify` | Verify release distribution channels (GitHub, Homebrew, Scoop, crates.io, installer) from a recorded observation (`--from`) or live (`--live`) |
| `sources discover` | Auto-discover SSH hosts from `~/.ssh/config` |
| `sources reingest` | Re-ingest an already-synced mirror into the canonical archive without re-running rsync |
| `sources artifact-manifest` | Build or verify a lexical-artifact evidence manifest for remote exchange |

`cass import chatgpt` refreshes changed mapping-based conversations by stable node key and retains messages omitted from a partial export. Older dated snapshots cannot roll back newer messages; unchanged imports preserve file bytes and modification times. The JSON result distinguishes newly `imported`, `updated`, and unchanged `skipped` conversations. Changed unsupported export shapes or conflicting identities return an error while preserving the existing file. Run `cass index` after importing.

`cass guide repair-assets --apply` can rebuild the lexical index from the selected canonical database after the plan's step confirmation, cost acceptance, resource checks and stop-condition acknowledgement. It uses the existing bounded rebuild path and refuses missing or empty archives before source discovery. A successful receipt requires a fresh, complete lexical generation with unchanged canonical identity and conversation/message counts. Already-current assets are reported as `already-ready`; semantic enrichment remains a separate operation. Inspect the dry-run plan first for the exact confirmation flags and step number.

`cass guide onboard-source --apply` previews configured sources, then requires explicit confirmation before incremental indexing. Configured `type = "local"` sources are checked for readable paths using the indexer's path resolution, including `~/`; they need no remote source or mirror. Remote sources retain the local dry-sync preview and require mirrors staged with `cass sources sync` first. Mixed configurations must pass both checks. The guide performs no registration, SSH transfer or model download. Indexing scans configured local paths, staged remote sources and normal local discovery roots, honors `--db` and `--data-dir`, and uses the existing index lock with a 120-second deadline. Completion requires an unchanged source configuration, a complete scan and a fresh canonical/lexical status check. The receipt separates indexer count observations from archive totals measured by that status check. Missing local paths or mirrors, scan errors, deferred work or a busy indexer fail the operation; a started operation may already have updated the archive. Review the dry-run plan for its exact privacy, cost, resource, stop-condition and step confirmations.

Five more commands are dispatched before the main parser (registered via `allow_external_subcommands` in `src/main.rs`); use their own `--help`:

| Command | Purpose |
|---------|---------|
| `serve --stdio [--mcp] (--data-dir DIR \| --index PATH)` | Persistent search service for newline-delimited JSON or MCP. Reuses one read-only lexical reader for `search` with per-request deadlines (`--request-timeout-ms`), shared reader admission (`--admission-dir`, `--admission-slots`) and a memory cap (`--max-resident-mib`). Startup and `status` leave the database unopened. See [service configuration](docs/SEARCH_SERVICE.md) for `reload`, `unload` and `shutdown`. |
| `serve --stdio --data-dir DIR --db PATH` | Enables canonical `view`, `view_batch` and [transcript paging](docs/CANONICAL_TRANSCRIPT_PAGING.md). These operations refuse messages requiring credential redaction. Transcript pages return up to 32 KiB and inspect complete bodies up to 8 MiB. For a protected rendering use `cass view` with `--message-index`. |
| `serve --stdio --data-dir DIR --db PATH --semantic-embedder minilm\|multilingual-minilm\|hash\|external` | Enables `semantic_search`. External providers require explicit endpoint consent. To enable `refine`, supply `--reranker-model PATH` pointing to installed local assets. The service never downloads reranker models. |
| `archive export\|verify\|search\|view\|import` | Bounded, versioned logical archive of the canonical rows: `export --output FILE --archive-id ID --include-private` streams a read-only snapshot to a new private JSONL file; `verify` checks framing, identities, counts and digest without a database; `search`/`view` read verified message bodies without restoring; `import` restores into a new database and never replaces an existing archive |
| `codex-layout-migrate [--apply] [--json]` | Plan or apply canonical consolidation of duplicate Codex conversations caused by rollout path layout changes (`sessions/YYYY/MM/DD/...` vs flat rollouts) |
| `lexical-quarantine [list\|inspect\|prune] [--json]` | Inspect or prune quarantined lexical index generations under `<data-dir>/quarantine/lexical/` |
| `semantic-reclaim [--apply] [--json]` | Reclaim stale or superseded semantic index artifacts and staging directories |

### Specialized Validation and Recording Tools

| Tool | Purpose |
|------|---------|
| `cass tui --asciicast FILE` | Record TUI output as an asciicast v2 artifact; there is no separate `cass cast` subcommand |
| [`scripts/bakeoff/cass_validation_e2e.sh`](docs/reference/cass_bakeoff_validation.md) | Score full questions with known answers. Check the requested search mode, model and applied reranker before accepting results. |
| `scripts/bakeoff/cass_embedder_e2e.sh` | Exercise embedder bake-off flows against a generated validation corpus |
| `scripts/bakeoff/cass_rerank_e2e.sh` | Exercise reranker bake-off flows and append results to the bake-off log |

### Diagnostic Commands

Commands for troubleshooting, debugging, and understanding system state:

```bash
# One-shot agent preflight
cass triage --json
# → { "surface": "triage", "status": "healthy", "next_command": null, ... }

# Health check (fast, <50ms; the archive probe is bounded by a 30 s hard deadline)
cass health --json
# → { "healthy": true, "index_age_seconds": 120, "message_count": 5000 }

# Detailed status with recommendations
cass status --json
# → Includes index freshness, staleness threshold, recommended action

# System diagnostics
cass diag --verbose --json
# → Database stats, index info, connector status, environment

# Query explanation (debug why results are what they are)
cass search "auth" --explain --dry-run --robot
# → Shows parsed query, index strategy, cost estimate without executing

# Find related sessions
cass context /path/to/session.jsonl --json
# → Sessions from same workspace, same day, or same agent

# Archive-first diagnostic check
cass doctor check --json
# → Read-only checks for archive coverage, source authority, locks, backups,
#   storage pressure, semantic fallback, and recommended next action

# Fingerprinted repair plan and apply
cass doctor repair --dry-run --json
cass doctor repair --yes --plan-fingerprint <plan_fingerprint> --json
# → Builds candidates and applies only the inspected matching fingerprint

# Legacy safe auto-run for low-risk derived repairs
cass doctor --fix --json
# → Emits operation_outcome and receipts; fails closed on archive/source risk
```

### The Doctor Command

`cass doctor` is a comprehensive diagnostic and repair tool designed for troubleshooting installation and data issues. Its current recovery model is **archive-first**: preserve cass-owned evidence, prove source authority and coverage, then repair through candidates and receipts. The full operator runbook is [`docs/planning/RECOVERY_RUNBOOK.md`](docs/planning/RECOVERY_RUNBOOK.md).

**What it checks:**

| Surface | Purpose | Mutation Policy |
|---------|---------|-----------------|
| `cass doctor check --json` | Read-only truth surface for archive coverage, source authority, locks, storage pressure, semantic fallback, and recommended action | Never mutates |
| `cass doctor archive-scan --json` | Read-only source inventory, raw mirror, coverage, sole-copy, and remote sync gap inspection | Never mutates |
| `cass doctor repair --dry-run --json` | Builds a fingerprinted repair plan and candidate/promotion gates | Read-only plan |
| `cass doctor repair --yes --plan-fingerprint <fp> --json` | Applies exactly the inspected repair fingerprint | Candidate-based, receipt-backed |
| `cass doctor backups list/verify/restore ... --json` | Lists backups, verifies manifests, rehearses restore, then applies by fingerprint | Restore apply requires a matching rehearsal fingerprint |
| `cass doctor --repair-leaked-pages --dry-run --json` | Classifies the engine's integrity verdict: `clean`, `leaked_pages` (pages no table, index or freelist owns — `page N is never used`), or `other_damage` | Read-only |
| `cass doctor --repair-leaked-pages --yes --json` | Frees leaked pages in place when they are the only damage; re-runs `integrity_check` and compares conversation/message counts. Any other damage exits 5 `data-corruption` untouched | Backs up the live bundle first as a `leaked-pages-repair` backup (`cass doctor backups restore <id>`) |
| `cass doctor cleanup --json` | Plans cleanup for derived or explicitly reclaimable assets | Apply requires a matching fingerprint |
| `cass doctor support-bundle --json` | Creates a scrubbed diagnostic handoff bundle | Redacted by default; not a backup |

**Safety guarantees:**

- **Preserves source evidence** - Claude, Codex, Cursor, Gemini, remote mirrors, raw-mirror blobs, manifests, and source ledgers are treated as evidence.
- **Preserves archive state** - canonical SQLite archives, WAL/SHM sidecars, backup bundles, restore receipts, bookmarks, TUI state, and `sources.toml` are not cleanup targets.
- **Separates diagnosis from mutation** - check, archive-scan, baseline diff, backup verify, and support-bundle verify are read-only.
- **Requires fingerprints for risky mutations** - repair, restore apply, cleanup apply, archive normalize apply, and archive export apply consume the exact dry-run `plan_fingerprint`.
- **Fails closed on coverage risk** - source pruning, sole-copy warnings, ambiguous authority, failed probes, or repeated repair markers block unsafe repair until inspected.
- **Keeps support bundles scrubbed** - default bundles include redacted summaries and checksummed manifests, not raw session logs or full archive copies.

**Recommended support checklist:**

```bash
cass doctor check --json
cass doctor baseline diff <baseline_id> --json
cass doctor support-bundle --json
cass doctor support-bundle verify <bundle_or_manifest_path> --json
```

Send the doctor JSON, latest `failure_context.json` if present, support-bundle
`manifest.json`, any baseline diff, relevant `artifact_manifest_path` and
`event_log_path` values, and the exact command/exit code. Do not attach raw
sessions, full SQLite archives, private source files, or encrypted payloads
unless the user explicitly opts into sensitive evidence attachment.

**Diagnostic Flags**:
| Flag | Available On | Effect |
|------|--------------|--------|
| `--explain` | search | Show query parsing and strategy |
| `--dry-run` | search | Validate without executing |
| `--verbose` | most commands | Extra detail in output |
| `--trace-file` | all | Append execution trace to file |
| `--robot-trace-ingest` | index | Emit per-ingest-batch NDJSON timing and lookup counters on stderr |

### Model Management

Commands for managing the semantic search ML model:

```bash
# Check current model status (abbreviated schema — real output also
# includes cache_lifecycle, files[], revision, license, and more):
cass models status --json
# → {
#     "model_id": "all-minilm-l6-v2",
#     "model_dir": "~/.local/share/coding-agent-search/models/all-MiniLM-L6-v2",
#     "installed": false,
#     "state": "not_acquired",
#     "state_detail": "model not acquired (user consent required); missing ...",
#     "next_step": "Run `cass models install`, or keep using lexical search.",
#     "lexical_fail_open": true,
#     "revision": "c9745ed1...",
#     "license": "Apache-2.0",
#     "total_size_bytes": 90872535,
#     "installed_size_bytes": 0,
#     "observed_file_bytes": 0,
#     "policy_source": "semantic_policy"
#   }

# Install model (downloads ~90MB from Hugging Face on explicit request)
cass models install
# → Downloads from Hugging Face, verifies checksum

# Install from local directory (air-gapped environments)
cass models install --from-file /path/to/model-dir

# Verify model integrity
cass models verify --json
# → all_valid bool + per-file SHA-256 checks (see `cass models verify --help`)

# Check for model updates
cass models check-update --json
# → { "update_available": bool, "reason": str,
#     "current_revision": str|null, "latest_revision": str }
```

In `cass status --json`, `semantic.preferred_backend` is `"fastembed"` when the native MiniLM lane is selected and `"hash"` for the hash tier; `fastembed` is only the id of the native pure-Rust MiniLM lane — no ONNX runtime is involved.

**Model Files** (stored in `$CASS_DATA_DIR/models/all-MiniLM-L6-v2/`):
- `model.safetensors` - The neural network weights (~90MB)
- `tokenizer.json` - Vocabulary and tokenization rules
- `config.json` - Model configuration
- `special_tokens_map.json` - Special token definitions
- `tokenizer_config.json` - Tokenizer settings

---

## 🔒 Integrity & Safety

- **Verified Install**: The installer enforces SHA256 checksums.

- **Sandboxed Data**: All indexes/DBs live in standard platform data directories (`~/.local/share/coding-agent-search` on Linux).

- **Read-Only Source**: `cass` *never* modifies your agent log files. It only reads them.

### Atomic File Operations

`cass` uses crash-safe atomic write patterns throughout to prevent data corruption:

**TUI State Persistence** (`tui_state.json`):
```
1. Serialize state to JSON
2. Write to temporary file (tui_state.json.tmp)
3. Atomic rename: temp → final
```
If a crash occurs during step 2, the original file is untouched. The rename operation (step 3) is atomic on all modern filesystems—it either completes fully or not at all.

**ML Model Installation** (`models/all-MiniLM-L6-v2/`):
```
1. Download to temp directory (models/all-MiniLM-L6-v2.tmp/)
2. Verify all checksums
3. If existing model present: rename to backup (models/all-MiniLM-L6-v2.bak/)
4. Atomic rename: temp → final
5. On success: remove backup
6. On failure: restore from backup
```
This backup-rename-cleanup pattern ensures that either the old model or new model is always available—never a half-installed state.

**Configuration Files** (`sources.toml`, `watch_state.json`):
All configuration writes follow the same temp-file-then-rename pattern, ensuring consistency even during power loss or unexpected termination.

**Why This Matters**:
- System crashes mid-write won't corrupt your preferences
- Network interruptions during model download won't leave broken installations
- Concurrent processes won't see partially-written files

### Secret Redaction at Index Time

Agent transcripts are full of credentials: keys pasted into prompts, tokens
echoed by tool output, `.env` files read into context. With the default
`CASS_INDEX_REDACTION=full`, cass scrubs them from every persisted message,
title, snippet and metadata blob before anything reaches SQLite or the lexical
index, so search results, exports and robot output never repeat them. (The
original session files and the raw-mirror blobs keep the raw text on the same
disk; redaction protects the queryable surfaces, not disk-at-rest secrecy.)

Conversation exports apply the same credential redactor independently of ingest
settings, before rendering titles, messages, tool data and metadata. This also
protects a direct export of a readable source file or an archive indexed with
`CASS_INDEX_REDACTION=off`. Both `cass export` and `cass export-html` accept
`--include-secrets` for an intentional raw-fidelity export; it does not recover
credentials already removed from an archived record. The effective policy is
reported on stderr, and HTML export JSON (including dry runs and explain plans)
includes `privacy.{policy,redaction_applied,sensitive_output}`. An encrypted export
also redacts by default; encryption alone does not opt into raw credentials.
TUI HTML and Markdown exports, including suggested filenames, use the default
redaction policy; intentional raw-fidelity exports use the CLI option.

By default, conversation exports omit injected system reminders and replace
recognized injected skill messages with a marker such as `[Skill loaded: review]`.
On `cass export` and `cass export-html`, use `--include-skills` for full skill
content and `--include-system-reminders` for hook reminders and their metadata,
and for the system notices in Antigravity sessions.
A record containing both requires both flags. These options are independent of
credential redaction.

For searchable Pages bundles, the public and team profiles omit recognized skill
and hook records, including their search entries, attachment references and code
snippets. The bundle retains the IDs and positions of visible messages. When
a conversation contains an omitted record, Pages also withholds its title and
provider metadata because both can summarize the hidden text. The personal
backup profile retains these records.

**What is recognized.** Thirteen pattern families: AWS access key IDs, AWS
secret keys and session tokens in assignment context, GitHub tokens (classic and
fine-grained), OpenAI and Anthropic API keys, `Bearer` tokens, JWTs, PEM/OpenSSH/PGP
private-key blocks, database connection URLs (Postgres, MySQL, MongoDB, Redis,
AMQP; the whole URL, since it may carry a password), generic `password=` /
`api_key:` / `secret=` style assignments, Slack tokens, and Stripe live keys.
JSON metadata is also redacted by field name: values under keys such as
`passphrase`, `authorization`, `cookie`, or anything ending in `password`,
`token`, `secret` or `apikey` are replaced whatever they look like.

**How it runs.** Redaction sits on the ingest hot path, since it touches every
message, so it is built in three layers:

1. **One prefilter pass.** All patterns are compiled into a single `RegexSet`.
   One scan per string reports which patterns could match; a string with no
   candidates (the vast majority) is returned untouched without allocating.
2. **Targeted replacement.** Only the flagged patterns run their own
   `replace_all` pass, in a fixed order, replacing each match with `[REDACTED]`.
3. **A content-addressed memo.** Transcripts repeat themselves (boilerplate
   system prompts, replayed tool output, salvage re-imports), so candidate-bearing
   strings are memoized per worker, keyed by a BLAKE3 hash of the content plus a
   fingerprint of the pattern list. Changing any pattern changes the
   fingerprint, so a stale cached answer can never be reused. Clean strings
   bypass the cache entirely, and inputs over 64 KiB are never cached
   (`CASS_REDACT_MEMO_CAPACITY` sets the entry cap).

A frozen copy of the original algorithm lives in the test suite, and a 512-case
property test requires the plain path and the memoized path (on both a cache
miss and a cache hit) to produce byte-identical output to it. The memoized JSON
path has its own equivalence test against the uncached one over nested shapes.

**Why the patterns use ASCII word boundaries.** Rust's `regex` crate runs a
`RegexSet` on a fast lazy DFA, but a Unicode word boundary (`\b`) is something
that DFA cannot evaluate once the haystack contains a non-ASCII byte. It then
falls back to the PikeVM, a far slower NFA simulation. Real transcripts are full
of non-ASCII text (emoji, CJK, box-drawing characters in tool output), so every
such message paid the slow path. The patterns now use `(?-u:\b)`, the ASCII
word boundary, which the DFA handles.

This cannot weaken redaction. Every boundary in these patterns sits next to an
ASCII word character, and ASCII word characters are a subset of Unicode word
characters. So wherever a Unicode boundary exists, an ASCII boundary exists too,
and the ASCII patterns match everything the Unicode ones did. The only
difference is a token glued directly to a non-ASCII letter (`凭据ghp_…`): a
Unicode boundary sees two word characters and no boundary, so the old patterns
missed that token, while the ASCII form redacts it.

Measured on 593 MiB of real session text (3.1 million strings, 79,870 of them
containing non-ASCII), with the same regex version cass ships:

| Word boundary | Prefilter throughput | Pattern matches |
|---------------|----------------------|-----------------|
| Unicode `\b` | 9.8-10.6 MiB/s | baseline |
| ASCII `(?-u:\b)` | 261-284 MiB/s | identical on all 3.1M strings |

In an A/B incremental index on two identical clones of a 2.1-million-message
archive (10 minutes each, run one after the other), the ASCII build committed
53,155 new messages on 10.1 CPU-minutes, against 7,028 on 12.8 CPU-minutes for
the Unicode build: about 9.5 times the ingest throughput per CPU second. A unit
test rejects any secret pattern that reintroduces a Unicode `\b`, so the cliff
cannot quietly come back.

## 📦 Installer Strategy

The project ships with a robust installer (`install.sh` / `install.ps1`) designed for CI/CD and local use:

- **Checksum Verification**: Validates artifacts against a `.sha256` file or explicit `--checksum` flag.

- **Rustup Bootstrap**: Source installs use the dated nightly and components pinned by the release's `rust-toolchain.toml`. The installer bootstraps rustup without an unrelated default toolchain when needed.

- **Easy Mode**: `--easy-mode` automates installation to `~/.local/bin` without prompts.

- **Platform Agnostic**: Detects OS/Arch (Linux/macOS/Windows, x86_64/arm64) and fetches the correct binary.



## 🔄 Automatic Update Checking

`cass` includes a built-in update checker that notifies you when new versions are available, without interrupting your workflow.

### How It Works

1. **Background Check**: On TUI startup, a background thread queries GitHub releases
2. **Rate Limiting**: Checks run at most once per hour to avoid API rate limits
3. **Non-Blocking**: Update checks never slow down TUI startup or search operations; nothing is asked before the TUI draws
4. **Offline-Safe**: Failed network requests are silently ignored

### Update Notifications

When a new version is available, a one-line banner appears at the top of the TUI:

```
Update v<current> -> v<latest> | Alt+U upgrade | Alt+N notes | Alt+I ignore | Esc dismiss
```

- **Alt+U** arms the upgrade; press **Alt+U** again to confirm
- **Alt+N** opens the release page in your browser
- **Alt+I** skips this version
- **Esc** hides the banner for this session

### Self-Update Installation

Confirming **Alt+U** runs the same verified installer used for initial installation:

macOS/Linux:

```bash
curl -fsSL https://...install.sh | bash -s -- --easy-mode --verify
```

Windows (PowerShell):

```powershell
& ([scriptblock]::Create((irm "https://...install.ps1"))) -EasyMode -Verify
```

The update process:
1. Downloads `install.sh` (or `install.ps1`) and verifies it against the release `SHA256SUMS.txt`
2. Replaces the current process with `install.sh --easy-mode --verify --version <tag>` (PowerShell equivalent on Windows), which downloads and checksum-verifies the new binary
3. There is no separate binary backup or rollback step; reinstall an earlier tag with the installer's `--version` flag if needed

### Skip Version

If you're not ready to update, **Alt+I** records the skipped version in persistent state. That specific version won't trigger notifications again, but future versions will.

### Disable Update Checks

For automated environments or personal preference, set any of these:

```bash
export CODING_AGENT_SEARCH_NO_UPDATE_PROMPT=1   # or CASS_SKIP_UPDATE=1
# Checks are also off when CI or TUI_HEADLESS is set
```

### State Persistence

Update check state is stored in `update_state.json` in the data directory:
- `last_check_ts`: Unix timestamp of the last successful check (for rate limiting)
- `skipped_version`: Version you chose to skip
- Delete `update_state.json` to reset both

---

## ⚙️ Environment

- **Config**: Loads `.env` via `dotenvy::dotenv().ok()`; configure API/base paths there. Do not overwrite `.env`.

- **Data Location**: Defaults to standard platform data directories (e.g., `~/.local/share/coding-agent-search`). Override with `CASS_DATA_DIR` or `--data-dir`.

- **ChatGPT Support**: The ChatGPT macOS app stores conversations in versioned formats:
  - **v1** (legacy): Unencrypted JSON in `conversations-{uuid}/` — fully indexed.
  - **v2/v3**: Encrypted with AES-256-GCM, key stored in macOS Keychain (OpenAI-signed apps only) — detected but skipped.

  Encrypted conversations require keychain access which isn't available to third-party apps. Legacy unencrypted conversations are indexed automatically.

- **Logs**: Written to `cass.log` (daily rotating) in the data directory.

- **Updates**: Interactive TUI checks for GitHub releases on startup. Skip with `CODING_AGENT_SEARCH_NO_UPDATE_PROMPT=1` or `TUI_HEADLESS=1`.

- **Cache tuning**: `CASS_CACHE_SHARD_CAP` (per-shard entries, default 256) and `CASS_CACHE_TOTAL_CAP` (total cached hits across shards, default 2048) control prefix cache size; raise cautiously to avoid memory bloat.

- **Cache debug**: set `CASS_DEBUG_CACHE_METRICS=1` to emit cache hit/miss/shortfall/reload stats via tracing (debug level).

- **Temporary source exclusions**: `CASS_EXCLUDE_PATHS` accepts comma- or newline-delimited file paths or directory prefixes to keep out of the archive: no conversation from an excluded source is stored, indexed or raw-mirrored, whichever connector found it. The Claude Code, Codex, Codebuff and Pi readers skip an excluded file without opening it; other connectors read it, and cass discards its conversations before storing anything. Entries match whole path components (`sess` does not exclude `sessions`), a relative entry is taken from the working directory, and symlinks and other aliases of an existing directory are resolved on both sides, so a `..`, symlinked or (on Windows) differently-cased spelling of a directory excludes it too. While source exclusions are active, CASS preserves scan/watch watermarks so excluded active session files are picked up after the exclusion is removed. An exclusion is prospective: conversations archived before it was set stay in the archive and stay searchable, because cass never deletes archived history on its own. To remove them, run `cass forget --source-glob '<glob>'` (a dry run until `--apply`).
- **Workspace exclusions**: `CASS_EXCLUDE_WORKSPACES` accepts comma- or newline-delimited, case-sensitive globs over recorded workspace paths, such as `/work/scratch/*,/work/retired/**`. It works even when source paths are date-sharded Codex rollouts or a shared OpenCode/Devin database. Missing workspaces do not match; invalid globs stop indexing with an error. Workspace exclusions allow normal scan watermarks and source-completion records to advance, so an excluded workspace does not force repeated historical scans. Changing or removing the policy revisits sources once. Existing archived conversations remain searchable; use `cass forget --workspace-glob '<glob>'` to remove them. Raw captures made before parsing a shared store can still contain excluded sessions; workspace exclusion is not erasure of raw evidence.

Preview a selective cleanup, review the counts, and then repeat with `--apply`:

```bash
# Scratch history older than 90 days; both selectors must match.
cass forget --workspace-glob '/work/scratch/*' --older-than 90d --json
cass forget --workspace-glob '/work/scratch/*' --older-than 90d --json --apply

# Exclude that workspace from future ingestion, while keeping scan progress.
CASS_EXCLUDE_WORKSPACES='/work/scratch/*' cass index --json

# Raw source captures have separate retention and their own preview.
cass mirror prune --older-than 90d --json
```

**Exact-file batches.** Repeat `--source-path` to select exact stored paths without interpreting glob characters or trimming whitespace. This also works for archived files that no longer exist on disk. Preview the complete batch, then repeat it with `--apply`:

```bash
cass forget --source-path '/logs/session[1].jsonl' \
  --source-path '/other/project/session-two.jsonl' --json
cass forget --source-path '/logs/session[1].jsonl' \
  --source-path '/other/project/session-two.jsonl' --apply --json
```

Repeated `--source-glob` patterns are also supported. All source paths and globs form a union; workspace and age filters intersect that union. Duplicate paths and overlapping globs select each conversation once. Selector syntax and the complete selection's shared-source safety are validated before deletion. An apply stores its compact plan in a temporary disk file and commits bounded batches; each batch commits its tombstones, canonical deletion and repair marker together. A successful mutating invocation rebuilds derived assets once. A zero-match apply creates no new tombstones and skips that rebuild unless an earlier interrupted forget left a repair pending. JSON reports the deduplicated `source_paths` and `source_globs`, plus `derived_rebuilt` to distinguish a completed rebuild from a preview or no-op. When there is exactly one distinct glob and no literal paths, `pattern` and `source_glob` identify that glob; otherwise they are empty/null. There is no deferred-rebuild mode.

**Memory bounds and progress (GH #565).** Delete transactions hold at most 256 selected conversations and target at most 8 MiB of estimated canonical payload. An individual conversation larger than that budget is processed alone and remains atomic; its size is therefore an explicit lower bound on working memory. The selection plan and source checks do not accumulate the whole archive in RAM. The report records `delete_batches_committed`, `max_delete_batch_conversations`, `max_delete_batch_estimated_bytes` and `oversized_conversations`.

Before the first writable open, forget applies the same optional FTS shadow limit as indexing (`CASS_FTS_SHADOW_MAX_MESSAGES`, default 100,000 indexable messages). It retires an oversized shadow and does not recreate it during post-delete repair. Quill remains the lexical search index; the SQL fallback can scan canonical messages without an FTS shadow. JSON `fallback_fts` reports `rebuilt` or `retired` and the corpus size. Setting the FTS limit to zero explicitly disables that protection.

Analytics uses bounded reset and payload pages. Lexical rebuilding uses the existing `bounded` profile by default (one worker, one preparation thread, a one-page channel, 64-conversation fetches and 64 MiB text commit intervals); explicit positive `CASS_TANTIVY_REBUILD_*` knob overrides still apply. JSON `rebuild_profile` records the effective configuration. These work-unit limits are not a fixed process RSS ceiling: the largest atomic conversation/message, index engine allocations and explicit overrides also contribute. Each maintenance phase is printed to stderr even without `RUST_LOG`; stdout remains the JSON report when `--json` is selected.

**Selection and previews.** Globs are case-sensitive and `*` also matches `/`; quote them so the shell passes them unchanged. Use `--source-path` for literal filenames instead of widening a glob to group unrelated paths. Selectors match the stored path, which for a shared store may be a logical handle such as `.../opencode.db/<session-id>`. A missing workspace never matches `--workspace-glob`. Age uses the maximum message timestamp, strictly before the reported `before_ms` cutoff; equality, empty sessions and sessions with even one missing message timestamp are kept. Each invocation resolves the duration once. JSON previews include up to 20 `sample_sessions`, each with `source_path`, `external_id`, `workspace` and `last_message_at`, alongside the existing counts and `sample_source_paths`. Human output shows the same session details, so sessions in one shared store can be distinguished before applying.

**Changed sessions and re-inclusion.** A forgotten shared-store session remains suppressed for the same source provenance, agent, stored source path and external session ID until its exclusion is explicitly released. Appending to or editing the forgotten session itself does not restore it, and neither do sibling changes, a full rescan or changes to workspace exclusions. Removing `CASS_EXCLUDE_WORKSPACES` only changes prospective admission; it does not undo an applied forget.

Inspect the durable records and preview an explicit release before applying it:

```bash
cass forget --list --json

# Copy the complete stored source_path and session identity from the list.
# --source-path is literal, including any glob characters in the filename.
cass forget --reinclude --source-path '/path/opencode.db/session-id' \
  --source-id local --agent opencode --external-id session-id --json

cass forget --reinclude --source-path '/path/opencode.db/session-id' \
  --source-id local --agent opencode --external-id session-id --apply --json
cass index --json
```

`--list` returns `exclusions` for durable shared-session identities and
`legacy_sources` for ordinary-file stamps. Its selectors are optional.
`--reinclude` requires at least one selector and defaults to a read-only preview;
`--apply` removes the selected records and invalidates the matching source's
completion evidence and replay cutoffs, including physical databases behind
logical session paths. Unrelated source completions are retained. An ordinary
`cass index` can then recover unchanged historical sources; `--force-rebuild`
only rebuilds derived assets from existing canonical rows. Other session
exclusions and active path, workspace or agent policies still apply.

Re-inclusion itself restores zero conversations. JSON reports
`conversations_restored: 0` and sets `reindex_required` only after an applied
release. Its `next_command_argv` binds the follow-up index to the same database
and data directory. Previews and repeated releases with no matches do not
request reindexing or clear replay state.

Both management modes accept one literal `--source-path` or one `--source-glob`,
plus exact `--source-id`, `--agent` and `--external-id` filters. Supplied filters
are ANDed. Source/provenance, agent and external-ID selectors are available only
with `--list` or `--reinclude`; repeating a source selector in these modes is
rejected. Workspace and age selectors are rejected in these modes because
the existing v23 exclusion records do not store that metadata. Preview JSON
reports matched and removed counts separately; a dry run always removes zero.

Identity filters do not release path-wide source stamps. If a selected session
also has a legacy stamp at its stored source path, listing marks it
`blocked_by_source_stamp` and the release preview names the path in
`blocked_by_source_stamps`. Applying that identity-only release refuses the
whole request. To release both mechanisms, preview a source-only request with
`--reinclude --source-path '<stored path>'`, review every selected record, then
repeat with `--apply`.

Ordinary single-session files retain their existing size/mtime behavior for all selectors: unchanged files stay forgotten across incremental and full scans, while a changed size or modification time makes the file eligible for indexing again. Editing a file without changing that stamp does not clear its tombstone.

Forgetting is always an explicit operation. CASS does not automatically delete old archived conversations. Source files remain on disk, and existing raw-mirror captures are governed separately by `mirror prune`. While any durable session exclusion refers to a shared container, indexing suppresses new raw captures of that container and its SQLite sidecars, including known path aliases. Kept siblings still update in the canonical archive. A shared snapshot cannot omit only the forgotten session, so it remains blocked until the last relevant identity exclusion is released. Ordinary-file stamps retain their existing capture policy.

**Recovering a failed forget.** Repeat the same selectors with `--apply`. Completed deletion batches survive a later failure; each individual conversation and its tombstones are atomic, and the retry selects the remaining conversations. A durable pending marker makes the retry finish rebuilding even when there are no matching canonical rows left. Reader admission remains blocked until the required derived repair and replacement lexical publication succeed. A preview remains read-only and does not perform this recovery. `cass index --full --rebuild-profile bounded` can rebuild derived assets for already-committed deletions; rerun the forget selectors to finish an interrupted deletion batch.

- **Active session retries**: continuous watch mode retains skipped active paths and partially published Codex prefixes, including during startup, and retries them after the normal watch cooldown even without another filesystem event. `CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS` controls the recent-write window (default 120 seconds, maximum 3600); whole-file and advisory-lock guards remain in place outside the admitted Codex prefix path.

- **Watch testing (dev only)**: `cass index --watch --watch-once path1,path2` triggers a single reindex without filesystem notify (also respects `CASS_TEST_WATCH_PATHS` for backward compatibility); useful for deterministic tests/smoke runs.

### Complete Environment Variable Reference

| Variable | Default | Description |
|----------|---------|-------------|
| **Core** | | |
| `CASS_DATA_DIR` | Platform default | Override data directory |
| `CASS_DB_PATH` | `$CASS_DATA_DIR/agent_search.db` | Same as `--db` (the flag wins): path of the canonical database. When it lies outside the data dir, derived assets (lexical index, checkpoints, locks) follow its directory unless `--data-dir` is given |
| `CASS_EXCLUDE_PATHS` | unset | Comma/newline-delimited files or directory prefixes to skip without advancing scan/watch watermarks |
| `CASS_CODEX_SQLITE_RECOVERY` | unset | Set to `1` to recover partial user/agent history from a local Codex home's SQLite stores only when both rollout representations are confirmed missing. Existing or excluded rollouts never trigger recovery; see Connector Details. |
| `CASS_OUTPUT_FORMAT` | unset | `json`, `jsonl`, `compact`, `sessions` or `toon` makes robot output the default, as if `--robot-format` were given |
| `CASS_SSH_CONFIG` | unset | SSH config file passed as `ssh -F <path>` for remote sources (cass also sets `BatchMode=yes` and `StrictHostKeyChecking=yes`) |
| `CASS_RAW_MIRROR` | `1` | Raw-mirror capture of session source files into `raw-mirror/v1/`. `0`, `false`, `no` or `off` stops capturing (GH #506). Indexing is unchanged, and existing captures stay until `cass mirror prune`. Doctor reports `raw_mirror_capture_disabled`, because a file its provider deletes then survives only in the archive DB. |
| `CASS_DOCTOR_RAW_MIRROR_FULL_VERIFY` | unset | Set to `1` to hash every raw-mirror descriptor/chunk during a read-only doctor run, overriding the default bounded verification limits |
| `CASS_DOCTOR_RAW_MIRROR_FULL_VERIFY_MANIFEST_LIMIT` | `256` | Defer full raw-mirror hashing above this manifest count while retaining metadata-only amplification diagnostics |
| `CASS_DOCTOR_RAW_MIRROR_FULL_VERIFY_BYTE_LIMIT` | `536870912` | Defer full raw-mirror hashing when either physical storage or estimated logical verification work exceeds this byte count; metadata-only amplification diagnostics remain available |
| `CASS_FTS_DRYRUN_CAP` | `4096` | Row-ID comparison cap for the read-only `doctor --rebuild-canonical-fts --dry-run` divergence scan ([#345](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/345)). At the cap the dry-run stops and reports a `>= N divergent` floor instead of an exact count; exact parity is deferred to the `--yes` apply path |
| **Background Indexing** | | |
| `CASS_AUTO_REFRESH` | `1` | Read-triggered catch-up for a stale/partial/behind index or an overdue source scan seen by `search`, `pack`, or TUI launch. Set `0` to disable globally; `search --no-maintenance` always remains read-only. A spawned catch-up that ends without advancing `last_indexed_at` or the completed-scan watermark (OOM-killed in a memory-capped scope, stall-aborted, crashed) counts as a failure: the next attempt waits 1 h, then 6 h, and three failures in a row trip the breaker (no auto-spawn until any run completes). `--robot-meta`/`status --json` report `auto_refresh.outcome` = `backed_off`/`tripped` with `consecutive_failures` and `detail`; `schedule status` and `doctor` show the same. |
| `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS` | `300` | Completed-source-scan age before an eligible read requests incremental catch-up, including for a healthy lexical index. `0` disables only this cadence; stale/partial/pending catch-up and the daemon timer remain enabled. Subject to the separate cooldown, archive lock and failed-run breaker; not a completion deadline. |
| `CASS_AUTO_REFRESH_COOLDOWN_SECS` | `300` | Minimum spacing between auto-spawned catch-up runs per data dir |
| `MALLOC_ARENA_MAX` | `2` for background children | glibc allocator arena cap that cass gives each background index child when you have not set it: stale-on-read catch-up, background repair and scheduled job steps. A full lexical rebuild of a 3.7M-message archive peaked at 13.1 and 17.4 GB anonymous RSS in two runs with the cap, versus 19.7 and 19.8 GB with glibc's default, with no consistent difference in wall time. Foreground `cass index` inherits your environment unchanged; set the variable yourself to override either way. Non-glibc allocators ignore it. |
| `CASS_FTS_INLINE_BUDGET_SECS` | `300` | Wall-clock one index run may spend writing the `fts_messages` SQL-fallback shadow inline. Past it the rest of the run skips the shadow (canonical rows and the Quill index still land, `last_indexed_at` advances) and the reason is recorded for `doctor`; the shadow is behind until a repair. Exists because fsqlite's FTS5 does O(table) work per statement on a large shadow (GH #413, frankensqlite#405/#406). `0` disables. |
| `CASS_FTS_REPAIR_PAGE_BUDGET_SECS` | `120` | Per-page budget for the paged shadow repair/rebuild (`index --full`, `doctor --fix`): a page over budget stops the repair truthfully (shadow left Partial, reason recorded) instead of wedging the run. `0` disables. |
| `CASS_FTS_SHADOW_MAX_MESSAGES` | `100000` | Largest canonical corpus (indexable message count) for which cass keeps the `fts_messages` SQL-fallback shadow at all. fsqlite's FTS5 rebuilds the whole shadow in memory on the first write after every writable open (about 32 KB of RAM per message: a 631k-message archive costs 20 GB and minutes before anything is indexed), so above the bound the index run drops the shadow before its first write (through a deferred-FTS5 connection), records why (`status` `index.fallback_fts_repair`, `doctor` `fts_table`), and does not recreate it until the corpus fits. Quill lexical search is unaffected; the SQL fallback scans `messages`. `0` disables the bound. |
| `CASS_BACKGROUND_NICE` | `15` | nice value `cass index --background` applies to itself (0..=19) |
| `CASS_BACKGROUND_IONICE_CLASS` | `3` | ionice class for `cass index --background` on Linux (3 = idle) |
| `CASS_DAEMON_INDEX_INTERVAL_SECS` | `0` | While the semantic daemon is resident, spawn an incremental background index every N seconds (`900` recommended; 0 = off) |
| `CASS_SCHEDULE_MAX_BACKFILL_BATCHES` | `200` | Maximum backfill batch attempts shared across the nightly workers; each tier retains one loaded model while running its remaining allowance |
| `CASS_SCHEDULE_MAX_LOAD_DEFERRAL_SECS` | `10800` | Longest severe machine load may keep skipping scheduled incremental runs, counted from the last incremental run that completed; past it the run goes ahead at scheduler priority (the indexer still throttles itself). `0` = skip for load without limit |
| `CASS_RESPONSIVENESS_MIN_USER_IDLE_SECS` | `0` | Require N seconds of console idle (macOS `HIDIdleTime`) before the nightly job / scheduled backfill runs; fails open where unavailable |
| **Indexing & Redaction** | | |
| `CASS_INDEX_REDACTION` | `full` | Index-time secret redaction: `full` scrubs API keys/tokens/passwords/private keys from every persisted message, title, snippet, and metadata blob before they reach SQLite or the lexical index; `off` skips redaction for faster ingest. **`off` means raw text is indexed** — note that the original session files and the cass raw-mirror blobs (`<data_dir>/raw-mirror/v1/`) already contain the same raw text unencrypted on the same disk, so `full` protects the queryable surfaces (search results, exports, robot output), not disk-at-rest secrecy. Unrecognized values warn and behave as `full`. |
| `CASS_REDACT_SECRETS` | `1` | Legacy redaction toggle (`0`/`false`/`off`/`no` disables). `CASS_INDEX_REDACTION` takes precedence when both are set. |
| `CASS_REDACT_MEMO_CAPACITY` | 4096 | Entry cap for the per-worker redaction memo cache used during batched persist. Raise on very large, boilerplate-heavy corpora if eviction churn shows up in `cass::redact::memo` debug logs. Only strings the secret prefilter flags as candidate-bearing are memoized, and individual inputs over 64 KiB are never cached (bounds worst-case cache memory). |
| `CASS_INDEX_STALL_DETECT_SECS` | `120` | Seconds without measured phase progress before `cass index` emits stall diagnostics; `0` disables detection |
| `CASS_INDEX_STALL_ABORT_SECS` | `300` | Seconds without progress before an abort-eligible lexical stall exits 70; `0` keeps stalls report-only. Semantic phases are report-only unless `CASS_INDEX_STALL_ABORT_ALL_PHASES=1` |
| `CASS_INDEX_STALL_ABORT_ALL_PHASES` | unset | Opt-in ([#437](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/437)): set `1` to promote the stall watchdog's report-only warnings to a hard abort (exit 70) in ANY phase — including scribe/accumulate and semantic report-only lanes — once `CASS_INDEX_STALL_ABORT_SECS` elapses without progress. The finalize/persist grace thresholds still apply; the abort finalizes exactly like lexical-phase aborts (best-effort WAL checkpoint, lock release via startup recovery) |
| `CASS_INDEX_FINALIZE_ABORT_SECS` | `1800` | Larger abort grace applied while the indexer is inside the finalize WAL-checkpoint / rebuild-tail windows; `0` makes the finalize window report-only |
| `CASS_INDEX_FINAL_WAL_CHECKPOINT_TIMEOUT_SECS` | `900` | Wall-clock budget for the index run's final `wal_checkpoint(TRUNCATE)`. If the checkpoint outlives it (an archive whose frankensqlite writable path loops, [#382](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/382)), the run still exits 0 after its publish, leaves the WAL for the next opener, and logs the remedy instead of hanging; `0` keeps the default |
| `CASS_DOCTOR_WAL_CHECKPOINT_TIMEOUT_SECS` | `120` | Wall-clock budget for `cass doctor --fix`'s WAL checkpoint (`archive_wal`); on expiry the check reports `fail` with the deadline, #382 and the stock-sqlite remedy instead of never returning; `0` keeps the default |
| `CASS_NO_COLOR` | unset | Force monochrome TUI output |
| `NO_COLOR` | unset | Honored by TUI only when `CASS_RESPECT_NO_COLOR=1` |
| `CASS_RESPECT_NO_COLOR` | unset | Make TUI inherit global `NO_COLOR` |
| **Lexical Rebuild Tuning** ([#483](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/483)) | | These bound the full/resumed lexical (Quill) rebuild that `cass index --full` and stale-on-read repair run. Defaults are sized from the host; the responsiveness governor below can only lower them. A single-core, low-memory profile for a wedged or memory-starved archive is `cass index --full --rebuild-profile bounded --json`, which is the same as `CASS_TANTIVY_REBUILD_WORKERS=1 CASS_TANTIVY_REBUILD_PAGE_PREP_WORKERS=1 CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE=1 CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS=64 CASS_TANTIVY_REBUILD_COMMIT_EVERY_MESSAGE_BYTES=67108864 cass index --full --json`; any of those variables you set explicitly overrides the preset's value. Quill's per-thread writer heap is sized separately, by `CASS_TANTIVY_MAX_WRITER_THREADS` (memory-aware by default); set it to `1` as well for the smallest footprint. The rebuild checkpoints to `.lexical-rebuild-state.json` at every durable commit and resumes from it on the next run; the connector scan phase has no equivalent per-file ledger yet ([#426](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/426)). |
| `CASS_TANTIVY_REBUILD_WORKERS` | cores − reserved, clamped to 1..=64 | Writer/shard-builder threads for the lexical rebuild. Reserved cores default to 0 (1 core), 1 (2–4 cores), 2 (5–15 cores), else `cores/8` clamped to 2..=8; override the reservation with `CASS_TANTIVY_REBUILD_RESERVED_CORES` |
| `CASS_TANTIVY_REBUILD_PAGE_PREP_WORKERS` | `ceil(workers / 2)` clamped to 2..=8 (`1` when workers is 1) | Threads that fetch and prepare conversation pages ahead of the writers. `1` serializes page prep |
| `CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS` | `max(512, writer_threads × 128)`, capped at the 1024-conversation page | Conversations per SQL message-fetch chunk (the unit of writer feeding). Lower it to cap peak RSS on archives with very large conversations |
| `CASS_TANTIVY_REBUILD_INITIAL_BATCH_FETCH_CONVERSATIONS` | `32` | Chunk size for the first durable slice only, so the first restartable checkpoint lands quickly; the rebuild ramps to the steady-state chunk after the first commit |
| `CASS_TANTIVY_REBUILD_COMMIT_EVERY_CONVERSATIONS` / `_MESSAGES` / `_MESSAGE_BYTES` | `10000` / `800000` / `536870912` | Steady-state durable-commit (checkpoint) interval; whichever bound trips first commits. Smaller values checkpoint more often at the cost of more segment merges |
| `CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_CONVERSATIONS` / `_MESSAGES` / `_MESSAGE_BYTES` | `2048` / `800000` / `134217728` | Commit interval used until the first durable commit |
| `CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE` | `4` | Prepared pages that may queue between page prep and the writers |
| `CASS_TANTIVY_REBUILD_PIPELINE_MAX_MESSAGE_BYTES_IN_FLIGHT` | fetch-chunk bytes × (channel + 1) | Cap on message bytes held in flight across the pipeline; the governor's `CASS_RESPONSIVENESS_MAX_INFLIGHT_BYTES` applies on top |
| `CASS_TANTIVY_REBUILD_STAGED_SHARD_BUILD_MEMORY_RESERVE_BYTES` | total memory / 8, clamped to 4–32 GiB (16 GiB when total memory is unknown) | Free memory the lexical rebuild keeps in reserve, in bytes. Total memory is the host's, or the tightest cgroup `memory.max` when that is lower (`cass status --json` reports what set it under `topology_budget.topology.memory_limit_source`). While available memory is at or below the reserve, the rebuild stays on its smaller startup budget and starts a new staged shard build only when none is running; it slows down but does not stop. Under a cgroup limit the 4 GiB floor can be more than the room the rebuild has (in a 12 GiB scope it is a third of the limit), so set a smaller value there ([#496](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/496)). A stall report taken while the reserve holds the rebuild says so in its `hint`, and its `rebuild_pipeline.memory_limit_source` names what set the memory figures |
| `CASS_TANTIVY_REBUILD_STAGED_SHARD_BUILD_EMERGENCY_MEMORY_RESERVE_BYTES` | total memory / 32, clamped to 1–8 GiB (4 GiB when unknown), never above the reserve | At or below this much available memory, new staged shard builds pause; one small build is still admitted when none is running |
| `CASS_RESPONSIVENESS_MAX_WORKERS` | host ceiling | Hard ceiling the load/PSI governor applies to every indexing worker pool, including the rebuild pools above |
| `CASS_RESPONSIVENESS_MAX_INFLIGHT_BYTES` | RAM/32, never below `536870912` and never above 16 GiB | Governor ceiling on in-flight message bytes across indexing |
| `CASS_RESPONSIVENESS_DISABLE` | unset | Set `1` to disable the load/PSI governor and run at the configured sizes regardless of host pressure |
| **Search & Cache** | | |
| `CASS_CACHE_SHARD_CAP` | 256 | Per-shard LRU cache entries |
| `CASS_CACHE_TOTAL_CAP` | 2048 | Total cached search hits |
| `CASS_CACHE_BYTE_CAP` | available memory / 128, clamped to 64 MiB–2 GiB | Search-hit cache byte limit; `0` disables the byte guard |
| `CASS_CACHE_EVICTION_POLICY` | `lru` | Cache eviction policy: `lru` or `s3-fifo` |
| `CASS_SEARCH_BUDGET_MS` | 120000 | Robot search time budget; on expiry search exits 0 with `budget.timed_out` |
| `CASS_AUTOMATIC_WILDCARD_FALLBACK_MAX_DOCS` | 10000 | Automatic wildcard fallback for sparse results runs only on indexes with at most this many documents; `0` disables it |
| `CASS_WARM_DEBOUNCE_MS` | 120 | Warm-up search debounce |
| `CASS_DEBUG_CACHE_METRICS` | unset | Enable cache hit/miss logging |
| `CASS_QUILL_QUERY_FUEL_BUDGET` | Quill default (10000000) | Escape hatch for Quill's deterministic per-query work ceiling (GH #441). Zero or unparseable values keep the engine default. When fuel runs out on a hybrid query the lexical leg is dropped, the semantic leg still answers, and `_meta.lexical_degrade_reason` reports `query_fuel_exhausted`; lexical-only queries return an actionable hint. The durable fix for fuel exhaustion is a consolidated index (an incremental `cass index` folds fragmented generations in its maintenance pass; `--full` rebuilds from scratch), and cass now publishes Quill snapshots only on its own commits (no per-second visibility seals), which is what let segment counts grow into the hundreds on append-only archives |
| `CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES` | 1073741824 (1 GiB) | Maximum estimated output per lexical merge run, including the covered document-ID range. Oversized singleton segments remain unmerged. This is a merge-planning limit, not a total-process RSS ceiling. Positive byte values accept underscores; zero or invalid values keep the default. Independently of this cap, a merge run never holds more than 4,194,304 documents (Quill's per-term posting limit), and Quill's own tier merge is disabled, so archives with several million messages rebuild into several segments (GH #498). |
| `CASS_LEXICAL_MAX_MESSAGE_CONTENT_BYTES` | 8388608 (8 MiB) | Most text of any one message that the lexical index holds; the rest of that message (typically a pasted image or base64 blob) is not searchable. It never limits a conversation: every message of a long session is indexed, and rebuilds and incremental updates read long sessions in bounded chunks. Zero or invalid values keep the default. |
| `CASS_INDEX_SKIP_DISK_HEADROOM_CHECK` | unset | Skips the free-space preflight that `cass index --full` / `--force-rebuild` runs before starting, and the rebuild's free-space floor. The requirement is `max(512 MiB, lexical_rebuild_basis_bytes * 9 / 4 - rebuild_staging_bytes + db_bundle_bytes / 16 + migration_copy_bytes)`: the basis is the live published index (a rebuild wrote 2.12x of it in measurement, the new generation plus the fold into one segment), or the database bundle when no live index exists to size the rebuild by; the database is charged a 1/16 growth allowance, and a whole copy only while the engine's one-time migration repair is pending (`migration_copy_bytes`). Merge-retired segments, retained publish backups and failed-rebuild quarantine bundles are reported but not charged, and a failed rebuild's leftover `.rebuild-staging` generation is credited against the lexical charge, because the next rebuild resumes into it or clears it first. A refusal names the rule's terms and what `cass index --gc`, `cass doctor cleanup` and `cass lexical-quarantine --plan` would reclaim. While running, a rebuild stops (exit 14, kind `storage`, retryable) once free space where it writes falls below 512 MiB, keeping what it committed so the rerun resumes, and it skips the final fold into one segment when there is no room for it. Query the requirement before a run with `cass doctor --json \| jq .storage_pressure.full_rebuild_readiness`, which shows `required_bytes`, `available_bytes`, `shortfall_bytes` and each input (GH #496). Set to `1` only when you know the disk can hold the rebuild. |
| `CASS_SEARCH_EXACT_TOTAL_COUNT_MAX_DOCS` | 5000000 (50000 in v0.9.0 and earlier) | Largest index (in documents) for which a full result page still reports an exact `total_matches`; above it the count is `limit + 1`, a lower bound (`_meta.cursor_manifest.count_precision` says which). `0` disables exact counting. See *Match Counts: Exact or Lower Bound* |
| `CASS_SEARCH_BUDGET_MS` | 120000 | Default robot-mode search budget when `--timeout` is not given. A search that runs out of it exits 0 with `budget.timed_out: true`, which means "no complete answer", not "no matches" |
| `CASS_SEARCH_ACTIVE_REBUILD_WAIT_MS` | 30000 | How long a human-mode search, or a robot search whose index is still readable, waits for an active lexical rebuild before returning exit 7 `index-busy`. With `--timeout`, the wait also stops at nine tenths of the time remaining. A robot search with no searchable generation does not wait |
| `CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR` | unset | Set to `1` to make a plain `cass index` run the authoritative lexical repair and the content audit whatever the archive size. One such run re-certifies an index that status reports `unverified` after ordinary runs on a large archive |
| `CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES` | 1073741824 (1 GiB) | Largest archive (database plus WAL) that a search may repair inline; plain `cass index` compares the database file alone against the same value to decide whether to defer the authoritative lexical repair to `--full`, which it never does while there is no search index at all. Over it, search refuses with `maintenance-required` and starts a detached background run (see *When the Index Is Missing*) |
| **Semantic Search** | | |
| `CASS_SEMANTIC_EMBEDDER` | auto | Select `hash`, `minilm`, `multilingual-minilm`, or explicit `external` (also requires endpoint consent) |
| `CASS_EXTERNAL_EMBEDDINGS` | 0 | Consent to text transmission with explicit external selection: `1`/`true` enables, `0`/`false` disables |
| `CASS_EXTERNAL_EMBEDDING_URL` | unset | Required `/v1/embeddings` endpoint: HTTPS or loopback HTTP; no URL credentials, query or fragment |
| `CASS_EXTERNAL_EMBEDDING_MODEL` | unset | Required response model identity, at most 512 bytes without control characters |
| `CASS_EXTERNAL_EMBEDDING_DIMENSION` | unset | Required output dimension, 1..16384; vectors must be finite and unit-normalized |
| `CASS_EXTERNAL_EMBEDDING_REVISION` | 1 | Stable operator revision identifying the vector space, nonempty and at most 512 bytes without control characters |
| `CASS_EXTERNAL_EMBEDDING_API_KEY` | unset | Optional bearer credential; configured values are not emitted by discovery or provider diagnostics |
| `CASS_EXTERNAL_EMBEDDING_BATCH_SIZE` | 64 | Inputs per external request, 1..128; the byte cap also applies |
| `CASS_EXTERNAL_EMBEDDING_MAX_REQUEST_BYTES` | 262144 | Encoded JSON request cap, 1024..4194304 bytes; oversized inputs are refused before transmission |
| `CASS_EXTERNAL_EMBEDDING_TIMEOUT_MS` | 30000 | Per-request deadline, 1..120000 milliseconds; bounds an in-flight request after cancellation |
| `CASS_EXTERNAL_EMBEDDING_MAX_RETRIES` | 0 | Explicit transient-request retries, 0..5; implicit protocol retries are disabled |
| `CASS_SEMANTIC_PROGRESS_JSONL` | unset | Absolute path to a JSONL file the semantic backfill appends one event per transition to (`selection_*`, `packet_replay_*`, `embed_batch_*`, `staging_write_*`, `checkpoint_save_*`, `publish_*`, `error`, `cancelled`, `complete`). Each line carries timestamp, phase + sub-phase, batch/row counters, byte counts, elapsed-since-start, and a cheap RSS estimate. Silent when unset. Best-effort writes — failures log at debug and never crash a backfill. See [cass#257](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/257). |
| `CASS_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS` | 30000 | Warn when one embedder batch takes more than 30s. Derived from cass#257 boxed quality-corpus telemetry: 60 MiniLM batches averaged ~5.95s, so the default is about 5x the observed healthy batch. Set `0` to disable warnings. |
| `CASS_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS` | 300000 | Abort a semantic backfill batch after a single embedder batch returns if it exceeded 5 minutes. Derived as a conservative ~50x multiple of the cass#257 healthy 128-doc MiniLM batch average. Set `0` to disable failure. |
| `CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT` | 10000 | Soft cap for `cass models backfill`: checkpoint after a whole-conversation prefix near 10k selected messages. Derived from cass#257 high-volume proof (7,618 docs in ~6 minutes) plus the original 10k-message workaround. Set `0` for no message cap. |
| `CASS_SEMANTIC_MAX_BYTES_PER_CHECKPOINT` | 8388608 | Soft cap for `cass models backfill`: checkpoint after a whole-conversation prefix near 8 MiB selected content. Derived from cass#257 high-volume proof (4.3 MiB selected bytes) with about 2x headroom. Set `0` for no byte cap. |
| `CASS_SEMANTIC_MAX_BACKFILL_RSS_MB` | 0 | Process-memory cap in MiB for `cass models backfill`: once resident memory reaches it after a saved checkpoint, the run stops instead of starting another batch, and a rerun resumes. It is checked between batches, so one batch can exceed it; the batch size and the two checkpoint caps above bound a batch. `0` means no cap. |
| **TUI** | | |
| `TUI_HEADLESS` | unset | Disable interactive features |
| `CASS_ALLOW_DUMB_TERM` | unset | Allow TUI startup even when `TERM=dumb` |
| `CASS_DISABLE_ANIMATIONS` | unset | Disable UI animations |
| `EDITOR` | then `$VISUAL`, then `code` | External editor command (line-number flags are chosen per editor) |
| **Updates** | | |
| `CODING_AGENT_SEARCH_NO_UPDATE_PROMPT` | unset | Disable update notifications |
| **Connector Overrides** | | |
| `CASS_AIDER_DATA_ROOT` | `~/.aider.chat.history.md` | Aider history location |
| `CASS_OMP_DATA_ROOT` | unset | OMP-only archive/store root; assigns OMP identity and preserves the exact sessions root for resume |
| `PI_SESSIONS_DIR` | unset | Exact Pi-Agent sessions directory |
| `PI_CODING_AGENT_DIR` | unset | Shared pi-family agent home; ambiguous paths remain Pi-Agent-owned in CASS (use `CASS_OMP_DATA_ROOT` for OMP-only ownership) |
| `PI_CODING_AGENT_SESSION_DIR` | unset | Exact OMP sessions directory |
| `OMP_PROFILE` | unset | Active OMP profile; takes precedence over `PI_PROFILE` |
| `PI_PROFILE` | unset | Legacy OMP profile selector when `OMP_PROFILE` is unset |
| `PI_CONFIG_DIR` | `.omp` | Home-relative OMP config directory name |
| `XDG_DATA_HOME` | platform default | OMP XDG data root (`$XDG_DATA_HOME/omp`) when present; also moves cass's own data dir to `$XDG_DATA_HOME/coding-agent-search` when `CASS_DATA_DIR` is unset |
| `CASS_MUSE_DATA_ROOT` | `~/.local/share/muse` | Muse Code data root |
| `CODEX_HOME` | `~/.codex` | Codex data directory |
| `GEMINI_HOME` | `~/.gemini/tmp` | Gemini CLI session directory |
| `OPENCODE_STORAGE_ROOT` | XDG data dir, XDG config dir, then `~/.local/share/opencode/storage` | OpenCode storage (fixed candidates; no home scan) |
| `CHATGPT_ENCRYPTION_KEY` | unset | Base64-encoded AES key for ChatGPT v2/v3 |

---

## Dependency Source Contract

The manifests and lockfile pin the entire SQLite family used by CASS (including
`fsqlite-types`) at `=0.5.1`, with `asupersync =0.6.2`.
This is the FAD-main migration line (branch `vibe/fad-main-migration`, bead
`coding_agent_session_search-3bdvb`): FAD 0.4.1 and frankensearch 0.8.0 both
name fsqlite 0.5.x / asupersync 0.6.x in their public APIs, so the whole family
moved in lockstep. **Runtime qualification of 0.5.1 is pending** — no release
candidate may ship until a real `cass index --full` verified by stock sqlite3
passes on it, per the engine-bump pattern below. `franken-agent-detection`
0.4.1 asks for fsqlite `^0.5.1`, so it accepts the 0.5.1 family.
The 0.4.x line history is retained for context. The published SQLite repair
covers the reserved-page WAL conflict in GH#462;
upstream GH#411 is also closed. Neither proves recovery of an already damaged
archive. On the previous pin, `franken-agent-detection` asked for fsqlite
`^0.4.1` and accepted the 0.4.12 family. SQLite `0.4.2` adds explicit derived WAL-index recovery for read-only
opens (GH#477) and 0.4.4 adds durable pending-freelist repairs. 0.4.6 stops a
live B-tree page from being freed and granted again across a WAL generation
(`page N is referenced multiple times`, bd-b5vmw) and fixes a lost-index-entry
race (bd-11sz4). 0.4.7 keeps index entries whole in large multi-row INSERTs
(bd-2eebi), fixes a schema change inside an explicit `BEGIN IMMEDIATE`/`EXCLUSIVE`
missing rows that another same-process connection autocommits concurrently
(bd-4iaoi), lets `cass doctor --rebuild-canonical-fts` open and rebuild the
GH#503 legacy `fts_messages_config` shadow catalog, bounds the shared page
plane, and stops a connection's first `sqlite_master` query from reading the
whole database file. CASS skipped 0.4.7 because its strict read-only opens
spent about 30 s on a stale WAL index. All 26 public SQLite packages are
published at 0.4.9 (which replaces the withdrawn 0.4.8): it refuses that stale
index promptly again, and the first write after stock SQLite opened the archive
read-only now establishes the WAL generation instead of failing
`BusyRecovery` on every later commit (GH#509). 0.4.12 carries the 0.4.10
data-integrity advisory fix: inserts inside an explicit transaction could
append through a stale retained right-edge leaf and corrupt a table b-tree
(bd-obwsy; 0.4.9 and earlier are affected). It also returns the AUTOINCREMENT
rowids a rolled-back transaction reserved (bd-gwoit), and reads a WAL that a
stock SQLite writer truncated to zero bytes as empty instead of corrupt
(bd-yxqs9, GH#519).
The lockfile resolves the SQLite packages CASS uses at 0.5.1 (the 0.4.12 line
resolved 20 packages; the 0.5.1 family publishes uniformly, verified by the
build guard). CASS's runtime qualification of 0.4.12 passed on Linux, macOS and
Windows (the Windows storage failures predate that pin); qualification of 0.5.1
has not run yet. The strict UBS gate remains pending, and no release of either
pin proves recovery of an already damaged archive.
The build guard enforces the reviewed
uniform SQLite 0.5.1 versions, a single resolution per package, and registry sources.

`cass` pins its contract-critical ecosystem dependencies with exact versions in [`Cargo.toml`](Cargo.toml); other direct dependencies use normal semver requirements, and `Cargo.lock` freezes the complete resolved graph. `franken-agent-detection` and `frankensearch` additionally pin immutable Git revisions (below). Optional sibling-path overrides stay commented out by default and must never be committed active.

| Dependency | Pinned source |
|------------|-----------------|
| `frankensqlite` / `fsqlite-types` and the whole SQLite family | crates.io `=0.5.1` (FAD-main migration line; runtime qualification pending, see above). The 0.4.12 line it replaces carried the 0.4.10 data-integrity advisory fix (bd-obwsy), AUTOINCREMENT after ROLLBACK (bd-gwoit), stock-truncated empty WALs (bd-yxqs9), and the full 0.4.1–0.4.9 repair history listed above. The whole family resolves from one exact registry version; `build.rs` rejects any fsqlite-family registry patch, duplicate package resolution, wrong version, or non-crates.io lockfile source. `src/franken_sync.rs` keeps cass's synchronous call shape through a current-thread asupersync `block_on` bridge. |
| `franken-agent-detection` | git `3c61542bfdb13c8f2abd12818f7daf4bb15ec04c` (package version 0.4.1, FAD main HEAD; carries the vibe/hermes/copilot_cli tool-call counting arm from 4b1abf2 that fixes the zero-calls analytics gap, bead `coding_agent_session_search-3bdvb`; Alma desktop chat threads, GH#572; Apache Maka workspace sessions, GH#570; MiniMax Code v2 sessions, GH#591; Craft Agents workspace sessions, GH#571; DeepSeek Harness session logs, GH#569; Hermes stores read one changed session at a time, GH#618, now via a streaming callback `read_store`; Pi/OMP JSONL session reads are bounded by the opened snapshot's length on main, so GH#621's `CASS_PI_MAX_SOURCE_BYTES` raise is solved natively and cass no longer calls a FAD budget setter; OpenCode SQLite schema inspection before choosing a transcript layout, GH#601; Aider prompts from `####` lines and its status from `>` lines, k05sp; omp/pi-family sub-agent transcripts nested at any depth; Windows `%APPDATA%` Devin CLI store, GH#580; OpenCode 2.4 split/mixed assistant parts, tool calls/failures, API usage, coherent changed-store snapshots and healthy-store callbacks, GH#590; native ZCode session indexing and OpenCode disambiguation, GH#573; host-approved inactive Codex tail recovery, GH#560; bounded complete-record recovery after torn Pi/OMP, Codex and Claude JSONL prefixes, GH#553; structured ChatGPT voice transcripts and stable message identities, GH#552; narrow OpenClaw explicit-file isolation, historical sessions, opaque mirror discovery, and physical-store migration backports; `build.rs` checks the repository, revision and version; `mcode_paths` stays crate-private on main, so cass ports the catalog-path association in `src/connectors/mcode.rs`), features `zcode` (native ZCode SQLite sessions, without raw mirroring), `codex-zstd` (compressed Codex rollouts), `pi-durable` and `pi-sqlite` (Pi durable-harness stores, `pi_agent_rust` SQLite sessions) |
| `asupersync` | crates.io `=0.6.2` (the line fsqlite 0.5.x names in its public API) |
| `frankensearch` | `=0.8.0` at Git revision `b40b6d719c94cf390ff11bc0e1b9f9b3498ccd87`, with the entire Frankensearch family from that revision — the last revision on the asupersync 0.6.2 line before upstream unified on asupersync 0.7.0 / fsqlite 0.6.0 (63097310), and a descendant of the previous pin so GH #586 Unicode lexical indexing, GH #548 tokenizer-aligned queries, complete bounded positional prefixes, and the explicit `cass::legacy_v9` adapter all survive. CASS retains the `v9-quill` directory and every write/delete identity, but the Unicode schema sentinel requires rebuilding older ASCII-only postings with `cass index --full`. Upstream defaults use `v11-quill` and retain their separate document identity policy. Features remain `hash`, `cass-compat`, `quill`, `ann`, `native`; `cass-compat` enables `lexical-tantivy`, the retained Tantivy-backed differential oracle (now on Tantivy 0.27, whose `IndexMeta.persisted_custom_extensions` field cass's merge assembly populates and guards). |
| `frankentui` (`ftui`, `ftui-runtime`, `ftui-tty`, `ftui-extras`) | crates.io `=0.5.0` (2026-08-21; previously git `5f78cfa0` / 0.3.1 — the 0.5 API compiled with zero call-site changes) |
| `toon` (`tru`) | crates.io `=0.3.0` (2026-11-21) with `default-features = false, features = ["serde"]`: 0.3.0 splits the crate into `lib`, `serde` and `cli` features, and CASS needs only the `serde_json` conversions, so the CLI and its build-time dependencies stay out of the graph. Previously `=0.2.4`, whose production sources were byte-identical to the earlier git rev `d7185c78` |

**Build-time validation**
- `build.rs` validates every named dependency contract against its exact version, package name, enabled features, and `default-features` policy. Registry-only contracts reject Git fields; Git contracts require the exact repository and revision.
- The fsqlite-family gate additionally checks `Cargo.lock` for exactly one registry resolution per package at `0.5.1` and rejects every `[patch.crates-io]` redirect for the family, including the facade.
- Enable optional sibling-manifest validation with `rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-strict-target cargo check --features strict-path-dep-validation` or `rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-strict-target CASS_STRICT_PATH_DEP_VALIDATION=1 cargo check`. For sibling checkouts that are present, this verifies package names, versions, and required features before you switch to local path overrides; registry-only contracts do not require a particular sibling branch or clean worktree.
- Use `cass swarm dependency-drift --json` for a fast read-only preflight. It reports each manifest pin, optional sibling checkout HEAD/dirty state, upstream status as `not_checked`, and the exact strict-validation commands to run; it never fetches remotes or mutates files.

**Expected interface contract**
- `frankensqlite` (`fsqlite`): `Connection`, `params!`, and `compat::{ConnectionExt, RowExt}` with `row.get_typed(...)`.
- `franken-agent-detection`: `AgentDetectOptions` and `detect_installed_agents(...)`.
- `frankensearch`: the Quill CASS document/reader/writer surface, explicit `cass::legacy_v9` identity and schema policy, bounded positional-prefix execution, retained `lexical_tantivy` compatibility surface, plus `ModelCategory` and `ModelTier`.
- `frankentui`: `ftui::Frame`, `GraphemePool`, `Style`, `ftui-runtime`, `ftui-tty`, and the `ftui-extras` features enabled by cass.
- `asupersync`: `runtime::RuntimeBuilder` and `http::h1::HttpClient::builder()`.
- `toon` (`tru`): `toon::encode(...)`.

When intentionally updating one of these sibling crates, update the manifest pin, the `build.rs` contract, and the compile-contract test together.

---

## 🩺 Troubleshooting

- **TUI looks monochrome / “1981 mode”**: Check `TERM` and `NO_COLOR`.
  Full-style launch example:
  ```bash
  env -u NO_COLOR TERM=xterm-256color COLORTERM=truecolor cass
  ```
  If you intentionally want monochrome, use `CASS_NO_COLOR=1 cass`.
  If a wrapper keeps forcing `TERM=dumb` and UI still degrades, either fix `TERM` or force raw mode explicitly with `CASS_ALLOW_DUMB_TERM=1 cass`.

- **Checksum mismatch**: Ensure `.sha256` is reachable or pass `--checksum` explicitly. Check proxies/firewalls.

- **Binary not on PATH**: Append `~/.local/bin` (or your `--dest`) to `PATH`; re-open shell.

- **Rust toolchain missing in CI**: Set `RUSTUP_INIT_SKIP=1` if the pinned toolchain is preinstalled; otherwise allow installer to run rustup.

- **Watch mode not triggering**: Confirm `watch_state.json` updates and that connector roots are accessible; `notify` relies on OS file events (inotify/FSEvents).

- **Reset TUI state**: Run `cass tui --reset-state` (or press `Ctrl+Shift+Del` in the TUI) to delete `tui_state.json` and restore defaults.



## 🧪 Developer Workflow

We target the dated Rust nightly `nightly-2026-08-31` pinned by
`rust-toolchain.toml`. Agents should offload build, test, lint, and snapshot
commands with `rch`.

```bash
# Format & Lint
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo fmt --check
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo clippy --all-targets -- -D warnings

# Build & Test
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo build --release
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo test

# Run End-to-End Tests
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo test --test e2e_index_tui
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-dev-target cargo test --test install_scripts
```

### Snapshot Baseline Workflow (FrankenTUI)

Use targeted snapshot runs; do not blindly bless everything:

```bash
# Verify current baselines
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-snapshot-target cargo test snapshot_baseline_ -- --nocapture
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-snapshot-target cargo test snapshot_search_surface_ -- --nocapture
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-snapshot-target cargo test --test ftui_harness_snapshots -- --nocapture

# Regenerate only the suite you intentionally changed
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-snapshot-target BLESS=1 cargo test snapshot_baseline_ -- --nocapture
```

The full regeneration/review protocol (required reviewer checklist, behavioral guard tests,
and quality gates) lives in `docs/planning/TESTING.md` under
`Snapshot Baseline Regeneration & Review (FrankenTUI)`.

### HTML Export E2E Logging

Playwright E2E runs emit a setup metadata file at `tests/e2e/exports/setup-metadata.json` and
export its path as `TEST_EXPORT_SETUP_LOG` in `tests/e2e/.env.test`. On failures, tests attach
per-test browser logs (console/pageerror/requestfailed). Set `E2E_LOG_ALWAYS=1` to attach logs
for every test. These paths are generated run artifacts and are intentionally ignored; durable
logging schema documentation lives in `docs/reference/E2E_LOGGING_SCHEMA.md`.

### Release Build Optimizations

The release profile is aggressively optimized for binary size and performance:

```toml
[profile.release]
lto = true              # Link-time optimization across all crates
codegen-units = 1       # Single codegen unit for better optimization
strip = true            # Remove debug symbols from binary
panic = "abort"         # Smaller panic handling (no unwinding)
opt-level = 3           # Maximum runtime optimization
```

**Trade-offs**:
- Build time is significantly longer (~3-5x)
- LTO and a single codegen unit prioritize runtime optimization at the cost of build time
- No stack traces on panic (use debug builds for development)

### Verification and Release Pipeline

This repository has no GitHub Actions: `.github/workflows/` stays empty, `scripts/gate.sh` refuses to run on a tree that carries a workflow file, and `tests/no_github_actions.rs` fails on one. Verification runs on the `rch` build fleet through `scripts/gate.sh`, in one fleet admission. Its stages are source identity and freshness, `cargo fmt --check`, `clippy --all-targets -D warnings`, the lib build and tests, the selected integration targets, the `cass` binary's own tests, the golden-file contracts and a UBS scan of the changed files. Each stage prints a `STAGE=<name> EXIT=<code>` receipt line, and commits and bead closures cite those lines. `--lib-filter`, `--integration name:filter,...`, `--no-lib` and `--no-bin` narrow a run.

Cross-platform builds and releases run through `dsr` (`dsr health all`, `dsr build`, `dsr release`, `dsr fallback`); native Windows and macOS checks run on its build hosts. No coverage report is published; generate one locally:

```bash
# Generate coverage through rch
# Ensure cargo-llvm-cov is already installed before agent-run gates.
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-coverage-target cargo llvm-cov --all-features --workspace --text

# Run specific e2e tests
rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-e2e-target cargo test --test e2e_filters -- --test-threads=1
```

## About Contributions

> *About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---
