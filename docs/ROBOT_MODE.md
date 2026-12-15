# Robot Mode Guide (cass)

Updated: 2026-09-24

## TL;DR (copy/paste)
- First command: `cass triage --json` (follow `next_command` when present)
- Zero-context fallback: `cass --json`, `cass --robot`, and `cass --robot-format json` also run triage
- Leading flag recovery: `cass --json search "query"` is accepted as `cass search "query" --json`
- Named input recovery: `cass search --query "query" --json` and `cass view --path session.jsonl --line 42 --json` are accepted
- Format recovery: `cass search "query" --format json` and `cass --format json status` are accepted as `--robot-format json`
- Result-count recovery: `cass search "query" --max-results 5`, `--top-k 5`, and `-n 5` are accepted as `--limit 5`
- First index: `cass index --full --json`
- Search JSON: `cass search "query" --robot`
- Handoff pack: `cass pack "query" --robot --max-tokens 12000 --limit 40`
- Default search: hybrid-preferred. Lexical is required; semantic refinement joins when ready.
- Paginate: use `_meta.next_cursor` → `cass search "query" --robot --cursor <value>`
- Budget tokens: `--max-tokens 200 --robot-meta`
- `--fields minimal` returns `source_path`, `line_number`, `agent`, `source_id` and `conversation_id`.
- Freshness and fallback hints: `--robot-meta` (adds search mode, semantic refinement, lexical fallback reason, index freshness, the effective interpretation of the request, and warnings)
- Timeouts: an expired search or pack exits 0 with `hits: []` and `budget.timed_out: true`; always read `budget` before treating an empty result as "no matches"
- Busy index: exit 7 (`err.kind="index-busy"`) is retryable; cass rebuilds missing or unusable indexes in a detached background process, never inside your search
- Reopen a hit with the four values from that result in the same archive. Pass `line_number` unchanged to `--message-index`. Reserve `-n` for a physical file line.
- Health: `cass health --json` or `cass state --json`
- Incident mining: `cass analytics incidents --limit 10 --json`

```bash
cass view "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" --json
cass expand "$SOURCE_PATH" --source "$SOURCE_ID" --conversation-id "$CONVERSATION_ID" --message-index "$LINE_NUMBER" -C 3 --json
```

## Core commands for agents
| Need | Command |
| --- | --- |
| One-shot preflight | `cass triage --json` |
| Search with JSON | `cass search "panic" --robot` |
| Build cited handoff evidence | `cass pack "panic root cause" --robot --max-tokens 12000 --limit 40` |
| Search today | `cass search "auth" --robot --today` |
| Wildcards | `cass search "http*" --robot` |
| Aggregations | `cass search "error" --robot --aggregate agent,workspace` |
| Bounded recurrent CASS incidents | `cass analytics incidents --limit 10 --json` |
| Pagination | pass `_meta.next_cursor` back via `--cursor` |
| Limit output fields | `--fields minimal` or a custom list such as `source_path,source_id,conversation_id,line_number,agent,title` |
| Truncate content | `--max-content-length 400` or budgeted `--max-tokens 200` |
| Metadata | `--robot-meta` (elapsed_ms, search mode and fallback, cache stats, index freshness, cursor, effective interpretation, warnings) |
| Health snapshot | `cass state --json` (alias `status`) |
| Capabilities | `cass capabilities --json` (static workflows, mistake recoveries, commands, flags, env vars, exit codes, limits) |
| Introspection | `cass introspect --json` (schemas for responses) |

## Search asset contract
- SQLite is the source of truth for indexed conversations and messages.
- Lexical search is the required fast path. If the lexical derivative is missing, stale, schema-drifted, or corrupt, cass reports that state and should rebuild it from SQLite instead of requiring routine manual repair.
- Hybrid is the default search intent. With `--robot-meta`, `_meta.requested_search_mode`, `_meta.search_mode`, `_meta.semantic_refinement`, `_meta.fallback_tier`, and `_meta.fallback_reason` tell agents what actually happened.
- Semantic search is opportunistic enrichment. Lexical-only behavior is expected during first indexing, semantic backfill, disabled semantic policy, or missing local model/vector assets.
- Treat `next_command` / `recommended_commands[]` from triage as the exact next-command contract. Health/status expose the same readiness recommendations for narrower probes. `recommended_action` is the human-readable summary; do not run repair commands by habit when cass is already rebuilding or when lexical fallback is an expected state.

## Response shapes (robot)
`cass introspect --json` (`response_schemas`) is the authoritative, golden-pinned
schema for every shape below; the lists name the fields agents branch on.

- Search:
  - top-level: `query, limit, offset, count, total_matches, hits, max_tokens, request_id, cursor, hits_clamped, budget{elapsed_ms,budget_ms,timed_out,skipped_sections,recommended_next_probe}`
  - `sessions_filter` present with `--sessions-from`; `aggregations` with `--aggregate`; `explanation` with `--explain`; `suggestions` when cass has query suggestions
  - `_meta` (with `--robot-meta`): `elapsed_ms, search_mode, requested_search_mode, mode_defaulted, fallback_tier, fallback_reason, semantic_refinement, refinement_level, semantic_fallback_reason, lexical_degrade_reason, wildcard_fallback, cache_stats, timing, tokens_estimated, max_tokens, request_id, next_cursor, hits_clamped, query_plan, cursor_manifest, explanation_cards, effective, state{index, database}, index_freshness`
  - `_meta` may also carry `search_completeness` (quarantined conversations excluded), `storage_integrity`, `timeout_ms`/`timed_out`/`partial_results` (with `--timeout`), `ann_stats` or `ann_unavailable_reason` (with `--approximate`)
  - `_meta.effective` echoes how cass interpreted the request: `db_path` and `db_path_source` (`--db`, `env:CASS_DB_PATH`, `--data-dir`, `env:CASS_DATA_DIR`, `env:XDG_DATA_HOME`, or `default`), `time_window{since_ms,since_from,until_ms,until_from}` (the `_from` fields name the flag, such as `--today` or `--days 7`), `filters{agents,workspaces,source,sessions_from_paths}`, `daemon{use_existing,auto_spawn_requested,auto_spawn}` (a robot search uses an already-running warm-model daemon unless `--no-daemon`, and never spawns one: `--daemon` shows as requested with `auto_spawn: false`), and `auto_corrections` (the same notes printed on stderr)
  - `_meta.lexical_degrade_reason` is `query_fuel_exhausted` when a hybrid search dropped its lexical leg because the query hit the per-query work ceiling; otherwise null
  - `_meta.index_freshness.auto_refresh` reports the stale-on-read catch-up: `outcome` is `spawned`, `disabled`, `index_run_active`, `cooldown`, `guard_busy`, `spawn_failed`, `backed_off` or `tripped`, plus `trigger`
  - `_warning` (with `--robot-meta`) present when the index is stale (age/pending sessions)
- Pack:
  - top-level: `schema_version, query, _meta, limits, realized, health, freshness, pack, evidence, omitted, privacy, warnings`
  - `evidence[]`: redacted excerpt, citation, selection reason/score, token cost, roles, matched terms, and redactions
  - `health`: lexical readiness, semantic state, active rebuild/lock/database flags, source sync gaps, and recommended action
  - `freshness`: policy, window, newest/oldest evidence times, and stale evidence count
  - `privacy`: redaction policy, whether redaction was applied, sensitive-output flag, skill-content flag, and redaction counts
  - `warnings`: machine-readable strings such as `privacy_redactions_applied`, `semantic_fallback_lexical`, or `no_evidence_found`; selected evidence age is structural via `freshness.stale_evidence_count`
- State/Status: `status, healthy, initialized, recommended_action, recommended_commands[{id,command,safety,run_when,success_signal,parse_fields,retry_after_ms}], index{exists,fresh,last_indexed_at,age_seconds,stale}, database{exists,conversations,messages,path}, pending{sessions,lexical_replay,lexical_replay_roots,watch_active}, rebuild{active,...}, semantic{status,availability,can_search,fallback_mode,hint}, _meta{timestamp,data_dir,db_path}`
- Triage: `surface, schema_version, status, healthy, initialized, recommended_action, recommended_commands[], next_command, readiness{index,database,pending,rebuild,rebuild_progress,semantic}, discovery{capabilities_command,schemas_command,docs_command,api_version_command}, starter_workflows[], mistake_recoveries[], _meta`
- Capabilities: `crate_version, api_version, contract_version, features[], connectors[], workflows[], mistake_recoveries[], limits{max_limit,max_content_length,max_fields,max_agg_buckets}`
- Analytics incidents: envelope `command="analytics/incidents"`; `data` contains `schema_version, count_scope, scan_units{files,lines,bytes,candidate_order,message_fragment_chars}, discovery{caps,files_considered,files_scanned,lines_scanned,bytes_scanned,elapsed_ms,stop_reason,timed_out,partial,evidence_truncated,evidence}, top_sessions[{conversation_id,session_id,agent,host,source_id,origin_host?,source_path,exists_state,hit_count,category_breadth,dominant_categories,evidence_summaries,redaction_status,suggested_command{kind,argv,display}}], total_sessions, total_hits, top_sessions_truncated, redaction`. When `discovery.partial=true`, every count is scoped to scanned candidates. `count_scope="no_verified_results_hard_timeout"` means the outer wall-clock guard returned before the read-only worker produced a verified result, so all observed counts are deliberately zero. `message-fragment-capped` means one message exceeded the declared per-message inspection bound. Raw prompt/tool content is suppressed; full `source_path` is retained only as the actionable archive pointer.

`pending.lexical_replay` is `true` while durable watch ingestion or publication recovery remains pending, `false` after a successful check finds no debt, and `null` when the check was skipped or could not establish its absence. This is a source-root recovery signal, not a session count. A live watcher lease or a recent publication timestamp does not make a pending recovery ready. A plain `cass index` does not clear it. `cass index --full` clears it for an OpenCode database, and for any other source `cass index --watch-once <dir>` on that source's whole root directory (for Claude Code, `~/.claude/projects`) replays and clears it, once no agent is writing to a session under it. A watch-once of a single session file or subdirectory does not clear it.

While `pending.lexical_replay` is `true`, `pending.lexical_replay_roots` lists up to 16 pending replay entries as `{connector, source_id, path, full_index_clears}`; the field is omitted otherwise, and an entry this build cannot decode is left out but still counts as pending. `full_index_clears` is `true` for an OpenCode database, whose replay a complete `cass index --full` acknowledges. Unless a higher-priority blocker (an active rebuild, an unreadable or corrupt archive, an ingest quarantine, a missing or incompatible index) leads the list, `recommended_commands` then names a command that clears each listed root instead of a plain `cass index`: `finish-watch-replay-full` (`cass index --full`) when an OpenCode database is listed, one `replay-watch-root` (`cass index --watch-once <path>`) per other root, and `verify-watch-replay` (`cass status --json`, success when `pending.lexical_replay=false`). Run each `replay-watch-root` while no agent is writing under that root.

## Flags worth knowing
- `--fields minimal|summary|<list>`: reduce payload size
- `--max-content-length N` / `--max-tokens N`: truncate per-field / by budget
- `--robot-format json|jsonl|compact|sessions|toon`: choose encoding (`sessions` prints one `source_path` per line for chaining into `--sessions-from`; `toon` is Token-Optimized Object Notation)
- `--timeout N` (ms): search budget; defaults to `CASS_SEARCH_BUDGET_MS`, else 120000
- `--no-maintenance`: strict read-only search that never refreshes a checkpoint, joins lexical maintenance, or spawns catch-up work (conflicts with `--refresh` and `--daemon`)
- `--request-id ID`: echoed in results/meta; good for correlation
- Time filters: `--today --yesterday --week --days N --since DATE --until DATE`
- Aggregations: `--aggregate agent,workspace,date,match_type`
- Output display (humans): `--display table|lines|markdown`
- Progress: `--progress bars|plain|none|auto`; Color: `--color auto|always|never`
- Pack budgets: `cass pack "query" --robot --max-tokens N --max-evidence N --max-sessions N --max-excerpt-chars N`
- Pack freshness: `--freshness-policy prefer-recent|strict|allow-stale --freshness-window-seconds N`
- Pack input narrowing: `--sessions-from FILE|-`, `--source NAME`, `--agent NAME`, `--workspace DIR`, time filters

## Best practices for agents
- Always pass `--robot`/`--json` and `--robot-meta` when you care about freshness or pagination.
- Start unknown automation with `cass triage --json`; aliases `cass ready --json` and `cass preflight --json` are accepted. If an agent only knows to request structured output, `cass --json`, `cass --robot`, `cass --robot-format json`, and `cass --format json` default to the same read-only triage response. If the agent puts `--json`, `--robot`, or `--format json` before a robot-capable subcommand, cass moves it to that subcommand. If the agent spells required inputs as named options, cass converts `--query` and `--path` forms to the required positional syntax for the robot-facing workflow commands. If it uses a familiar count alias such as `--max-results`, `--count`, `--top-k`, or `-n`, cass converts that to `--limit` on commands with result limits.
- Use `--fields minimal` during wide scans; fetch details with `cass view` if needed.
- Respect `_warning`, `index_freshness.stale`, and health/status `recommended_action`; run `cass index --full` for first setup or explicit recommended refresh, not as a blind repair loop.
- Treat lexical fallback in default hybrid search as expected when semantic assets are not ready. Escalate only when lexical itself is unavailable after the recommended rebuild path.
- A long semantic backfill is not stalled just because it is quiet. Set `CASS_SEMANTIC_PROGRESS_JSONL=<path>` before the run and tail that file for phase/sub-phase telemetry: one JSON line per event (`schema":"cass.semantic.progress.v1"`, `event`, `phase`, `sub_phase`, `ts_ms`, `elapsed_ms`, `tier`, `embedder_id`, plus `rows_processed`/`bytes`/`error`). Events run `selection_*` → `packet_replay_*` → `embed_batch_*` → `staging_write_*` → `checkpoint_save_*` → `publish_*` → `complete`, with `error`/`cancelled` on failure. The sink is best-effort: a write failure never aborts the backfill, so absence of recent lines means tail the process, not that work stopped.
- Store `_meta.next_cursor` for long result sets; avoid re-running the base query.
- Include `--request-id` to correlate retries and logs.
- Clamp limits to published caps (see `cass capabilities --json`).
- Prefer `--max-tokens` to keep outputs small in LLM loops.
- Use `cass pack ... --robot` when another agent or human needs a cited handoff. Do not run bare `cass` in automation.
- Use `cass analytics incidents --json` for recurrent CASS operational clusters. Candidate discovery uses descending archive-row keyset paging, and `--max-sessions` bounds the newest-row window before filters. `--budget-ms` is enforced by an outer wall-clock guard around the independently row-bounded read-only worker. Respect its caps and `count_scope`; execute `suggested_command.argv` directly instead of reparsing the display string. The argv preserves the effective `--db` plus exact `--conversation-id`.
- Read pack `health`, `freshness`, `privacy`, and `warnings` before copying evidence into another tool. Treat redaction and stale-evidence warnings as branchable contract fields.

## Pack handoff workflow

Use `pack` after you know the question you want to hand off. It is extractive
and cited: it selects evidence from the indexed archive, redacts sensitive text,
reports freshness/readiness, and does not call an external summarizer or mutate
source logs.

Copy-paste examples:

```bash
# 1. Pre-flight readiness for freshness-sensitive handoffs
cass triage --json
cass status --json

# 2. Broad exploration
cass search "checkout timeout after redirect" --robot --robot-meta --fields summary --limit 20

# 3. Cited handoff pack
cass pack "checkout timeout after redirect" --robot --max-tokens 12000 --limit 40

# 4. Strict freshness window; empty or stale evidence is an error when required
cass pack "checkout timeout after redirect" --robot \
  --freshness-policy strict --freshness-window-seconds 604800 --require-evidence

# 5. Tight paste budget for another agent
cass pack "checkout timeout after redirect" --robot \
  --max-tokens 4000 --max-evidence 8 --max-sessions 3 --max-excerpt-chars 600

# 6. Privacy-focused summary envelope
cass pack "checkout timeout after redirect" --robot \
  --fields summary,health,freshness,privacy,warnings --max-tokens 4000

# 7. Search first, then restrict pack evidence to those sessions
cass search "checkout timeout" --robot-format sessions \
  | cass pack "checkout timeout root cause" --robot --sessions-from -
```

Pack vs search/export-html/doctor/status:
- Use `search` to discover candidate sessions, paginate, aggregate, or inspect broad result sets.
- Use `pack` to produce a bounded, cited evidence bundle for a handoff prompt or operator note.
- Use `export-html` when you need a complete browsable session artifact; it is not token-budgeted.
- Use `status`/`health` to decide whether freshness and fallback states are trustworthy before handoff.
- Use `doctor` for diagnostics and safe repair workflows; it is not a summarization or handoff command.

Contributor verification for robot-doc changes:

```bash
rch exec -- env CARGO_TARGET_DIR=${TMPDIR:-/tmp}/rch_target_cass_answer_pack_docs \
  cargo test --test golden_robot_docs
```

## TUI drill-in contract (operator reference)
- `Enter` with a selected hit opens the contextual detail modal on the Messages tab.
- `Enter` with no selected hit follows query-submit behavior (safe no-op when query is empty).
- In detail modal: `/` opens find, `n`/`N` navigate matches, `Esc` exits find before closing the modal.
- Use `F8` to open the selected hit in `$EDITOR` when you need raw file navigation.

## Integration snippets

### Python
```python
import json, subprocess

cmd = ["cass", "search", "error", "--robot", "--robot-meta", "--max-tokens", "200"]
out = subprocess.check_output(cmd, text=True)
data = json.loads(out)
print(data["_meta"]["elapsed_ms"], "ms", "hits:", len(data["hits"]))
```

### Node.js
```js
import { execFileSync } from "node:child_process";

const out = execFileSync("cass", ["search", "timeout", "--robot", "--fields", "minimal"], { encoding: "utf8" });
const result = JSON.parse(out);
for (const hit of result.hits) console.log(JSON.stringify(hit));
```

### Bash
```bash
cass search "panic" --robot --fields minimal --robot-meta \
  | jq -c '.hits[]'
```

## Troubleshooting
- “not initialized” → run `cass triage --json` and then its `next_command` (usually `cass index --full ...`)
- Stale warning → read `recommended_action`; wait if rebuild is active, otherwise refresh with `cass index`
- Hybrid returned lexical → check `_meta.fallback_reason`; this is normal when semantic assets are unavailable or backfilling
- Pack warning `privacy_redactions_applied` → inspect `privacy.redaction_counts` before copying the pack; the cited excerpt text has been redacted.
- Nonzero `freshness.stale_evidence_count` → check `health.recommended_action`, rerun with a tighter `--freshness-policy strict`, or refresh/index if status recommends it.
- Pack warning `semantic_fallback_lexical` → evidence is lexical-only; install/backfill semantic assets only if semantic recall is required for this handoff.
- `--require-evidence` with no matches → JSON error envelope with `err.kind="not-found"`; broaden the query or remove the requirement.
- Empty results but expected matches → first check `budget.timed_out` (an expired budget also returns `hits: []`), then `_meta.effective` (database, time window and filters as cass applied them), then `--aggregate agent,workspace` to confirm ingest and `cass status --json` `pending.sessions` for unindexed sessions
- Exit 7 `index-busy` → another index run holds the lock, or a rebuild is running with no searchable generation yet (the message reports `N of M conversations processed`); retry later instead of starting your own `cass index --full`
- Error hint names a background rebuild (a pid, or "already rebuilding") → a detached `cass index` is repairing a missing or unusable lexical index; poll `cass status --json` (`.rebuild`) and retry the search when it finishes, without running `cass index` yourself meanwhile. If the hint says automatic rebuilds are disabled, backed off or stopped, run the command it names in a process that a short timeout will not kill
- `_meta.lexical_degrade_reason="query_fuel_exhausted"` → the query exceeded the per-query lexical work ceiling; narrow wildcards or add filters
- JSON parsing errors → use `--robot-format compact` to avoid pretty whitespace issues

## Change log (robot-facing)
- 2026-09-25: `_meta.effective.daemon`; robot searches configure semantics once, inside their budget, and never spawn the daemon.
- 2026-09-24: Documented `_meta.effective`, the search `budget` envelope and timeout contract, `index-busy` and background rebuild handoffs, `auto_refresh` outcomes, `lexical_degrade_reason`, and the `sessions`/`toon` robot formats.
- 2026-04-22: Documented hybrid-default search, lexical self-heal expectations, semantic fail-open metadata, and health/status readiness contract.
- 0.1.30: `_meta.index_freshness` + `_warning` in search robot output; capabilities limits enforced; cursor/request-id exposed.

---
For one-shot readiness plus discovery use `cass triage --json`; for static self-description use `cass capabilities --json`; for deeper response schemas use `cass introspect --json`.
