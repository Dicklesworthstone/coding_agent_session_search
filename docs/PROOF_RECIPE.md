# Resilience Proof Recipe & Log-Completeness Gate

Bead: `coding_agent_session_search-cass-fleet-resilience-20260608-uojcg.12.6`.

Use DSR to run the resilience suite. The integration test launches the
test-built `cass` against isolated fixtures and checks its retained output.

Pairs with:
- **`.12.1`** — [`RESILIENCE_TEST_MATRIX.md`](RESILIENCE_TEST_MATRIX.md): which proof each family owes.
- **`.12.3`** — `src/search/proof_log.rs`: the proof-log record + retention.
- **`.12.4`** — `UNIT_TEST_HARNESS_REQUIREMENTS.md`: unit cases per family.
- **`.12.5`** — `src/search/e2e_scenarios.rs`: the CI/live scenarios.
- **`.12.2`** — `src/e2e_runner.rs`: the bounded runner.

## 0. Conventions

Run from the root of the exact checkout under review. Record the revision,
source digest, worker, DSR receipt and per-stage results. A dry run only
checks configuration. Missing results, timeouts and empty test selections
leave the run unverified.

## 1. Compile / lint / format gate (after substantive code changes)

The command in §4 uses `scripts/gate.sh` for one remote RCH admission.
It checks source identity, freshness, formatting, Clippy on all targets
with warnings denied, library and binary tests, integrations, goldens and
pinned UBS with `--ci --fail-on-warning`. Every required stage must succeed.

## 2. Targeted unit/integration tests by feature family

Add the module names following `--lib` below to the space-separated
`--lib-filter` in §4 for the families you changed. These are selector
examples for the same DSR check.

```sh
# Readiness & archive-risk (.1.x):           cargo test --lib search::readiness
# Readiness fixtures (.1.5):                  cargo test --lib search::readiness_fixtures
# Liveness: progress/stall (.4.1):           cargo test --lib search::progress_contract
# Liveness: salvage ledger (.4.2):           cargo test --lib search::salvage_ledger
# Liveness: watch recovery (.4.3):           cargo test --lib search::watch_recovery
# Liveness: watch-exit envelope (.4.4):      cargo test --lib search::watch_exit_envelope
# Liveness fixtures (.4.5):                   cargo test --lib search::liveness_fixtures
# Semantic readiness (.5.1):                  cargo test --lib search::semantic_readiness
# Semantic progress sink (.5.2):              cargo test --lib indexer::semantic_progress
# Semantic publish safety (.5.3):             cargo test --lib search::semantic_publish_safety
# Workspace zero-result (.7.1):               cargo test --lib search::zero_result_diagnosis
# Source provenance (.7.2):                   cargo test --lib search::source_provenance
# Drill-down (.7.3):                          cargo test --lib search::drill_down
# Workspace/source fixtures (.7.4):           cargo test --lib search::workspace_source_fixtures
# Quarantine compat (.3.4):                   cargo test --lib indexer::quarantine
# Incident categories (.10.1):                cargo test --lib search::incident_categories
# Incident redaction (.10.5):                 cargo test --lib search::incident_redaction
# Storage integrity (.14.1):                  cargo test --lib search::storage_integrity
# Proof-log schema (.12.3):                   cargo test --lib search::proof_log
# Regression corpus (.11.2):                  cargo test --lib search::regression_corpus
# Recovery journeys (.13.1):                  cargo test --lib search::recovery_journeys
# E2E scenarios (.12.5):                      cargo test --lib search::e2e_scenarios
```

Each filter needs at least one passing test. Inspect the terminal counts
for failures, ignored tests, measured tests and filtered cases.

## 3. Golden update flow

Golden artifacts (pinned JSON/JSONL wire forms) change **only** through a
reviewed run:

For an intentional contract change, add `--regen-goldens` to the DSR gate
command, inspect each changed byte and repeat the normal gate with that flag
removed. An unexpected mismatch requires diagnosis before regeneration.

## 4. Run the deterministic resilience matrix

The executable target is [`e2e_resilience_scenario_runner`](../tests/e2e_resilience_scenario_runner.rs).
This Bash example creates a private DSR configuration for the checkout.
The integration list retains the gate's five default targets and adds one
named resilience test. Set the check timeout to the worker's approved
budget if a cold build needs longer.

```sh
config=$(mktemp) || exit 1
cat >> "$config" <<'YAML'
tools:
  cass-resilience:
    repo: Dicklesworthstone/coding_agent_session_search
    checks:
      - "RCH_REQUIRE_REMOTE=1 bash scripts/gate.sh --lib-filter 'search::e2e_scenarios::tests:: e2e_runner::tests:: search::proof_log::tests::' --integration 'cli_robot,bookmarks_cli,search_metamorphic,pages_bundle,search_service,e2e_resilience_scenario_runner:deterministic_resilience_matrix_emits_complete_current_redacted_proof'"
YAML
DSR_REPOS_FILE="$config" dsr quality --tool cass-resilience -w "$PWD"
```

The test runs `RunMode::Quick` with per-command deadlines from
[`ci_scenarios()`](../src/search/e2e_scenarios.rs). Expect **one integration
test, eight distinct scenarios and eleven unique scenario/command pairs**.
`live_remote_replay` requires a separately approved live host. The registry
describes it but this test never executes it. There is no full-mode CLI.

## 5. Log-completeness gate (the integrated gate cannot pass by doing nothing)

Find the current `resilience-matrix-<pid>-<start-ms>` directory under
`CASS_RESILIENCE_PROOF_DIR` on the worker, defaulting to
`<worker temp>/cass-resilience-proof-artifacts`. The gate retrieves
`tests/golden` automatically. Retain the private scenario directory
separately on the worker. Use its run ID and time window to distinguish
concurrent executions.

1. Check that `scenario-manifest.json` and `scenario-manifest.jsonl` agree
   with the current execution. Every required command must appear once.
2. Each entry names `stdout.json`, `stderr.log`, `event.json`, a classified
   `*.proof.json` and any fixture evidence. Schema 2 binds the command
   identity and file contents with BLAKE3. Preserve the original manifest
   with the DSR receipt so later changes can be detected.
3. Inspect actual exit codes in the events. A diagnostic may deliberately
   exit nonzero when the registry permits it and its assertions pass.
   Missing assertions, stale evidence, failed redaction checks and
   generated-only results fail validation.
4. Cite the run ID, worker, source and binary digests, key counts and
   sanitized outcomes. Keep raw streams, path-bearing manifests and
   private fixtures on the worker.

## 6. The named suite (one command surface)

For §4 require `TEST_COUNT=test-e2e_resilience_scenario_runner PASSED=1 BINARIES=1`,
`STAGE=test-e2e_resilience_scenario_runner EXIT=0`, the matching Rust test
name and zero failed, ignored, measured and filtered tests in that target.
Keep each other stage's result and the final `STAGE=job-complete EXIT=0`.
Report skipped or filtered work separately. Verify the §5 artifacts before
claiming scenario coverage.

## 7. Real-binary robot dispatch smoke gate (`.2.4`)

Bead `…uojcg.2.4`. Where §4's runner exercises fleet/archive **state**
scenarios, this gate exercises **dispatch correctness** of the critical robot
surfaces — the gap that let **pass-12** (`doctor --json` returning the agent
handbook) slip past every golden/unit check, because those checked the right
*emitter* while real dispatch pointed at the wrong one.

Append `,e2e_robot_smoke_gate` to the integration list in §4. Enable
`E2E_LOG=1` in the worker environment to retain the PhaseTracker logs.

`tests/e2e_robot_smoke_gate.rs` runs the real `cass` binary across
`api-version`, `capabilities`, `introspect`, `diag`, `health`, `status`,
`doctor`, `triage`, `search`, `pack`, `stats`, and `view`, asserting per
surface: **success payloads are pure JSON on stdout** (parse consumes the
whole trimmed stdout), **surface-identity keys** (e.g. doctor →
`checks`+`doctor_command`; the dispatch proof), and — for the error surfaces —
**the `{error:{...}}` envelope on stderr with stdout empty** (the stdout=data /
stderr=diagnostics hygiene) carrying a **stable kebab error kind** with the
process exit code mirroring `error.code`. Every surface also asserts **no
ANSI/TUI escape on stdout** and **bounded completion**.

Interpreting outcomes:

| Outcome | Meaning |
|---------|---------|
| **PASS** | process exited (not signal-killed) within the bound, stdout was pure JSON, identity/error-kind assertions held. |
| **FAIL (assertion)** | a surface dispatched wrong, leaked stdout, drifted an error kind, or mis-mirrored its exit code — the panic names the surface, argv, and payload head; every surface is evaluated and logged **before** the panic, so the proof log shows the full picture without a rerun. |
| **TIMEOUT (≠ pass, ≠ fail)** | a surface exceeded the per-surface bound (a hang, e.g. an accidental bare-TUI launch blocking on closed stdin) — the `TIMEOUT DIAGNOSTIC` block on stderr (phase, pid, elapsed, data-dir listing, stdout/stderr tails) is the timeout-vs-pass discriminator. |

Surface signatures are pinned against the golden robot JSON under
`tests/golden/robot/`; an intentional contract change updates both together.

## 8. Lightweight proof artifacts (`.11.4`)

Bead `…uojcg.11.4`. Where §4's `.12.3` `ProofLogRecord` is the heavyweight
record emitted by the bounded runner, `src/proof_artifact.rs` is the **lightweight
classifier** that any test, gauntlet, or smoke gate can emit without standing up
the full runner. It exists so the five-plus confusable outcomes — `pass`,
`fail`, `timeout`, `skipped`, `stale-artifact`, `generated-only`,
`partial-proof` — are recorded distinctly, with the safety-first precedence that
**a timeout outranks a zero exit** (the 7200s-timeout-before-tests trap can never
read as a pass) and **assertions that did not run are `generated-only`, never a
pass**.

Emitting an artifact:

```rust
use coding_agent_search::proof_artifact::{ProofRun, emit_proof_artifact, ProofManifest};

// Record the run's facts (timestamps in; no clock read inside), classify, and
// write `<dir>/<label>.proof.json`:
let emitted = emit_proof_artifact(proof_dir, "repro-capsule-search-miss", run)?;

// Aggregate into a manifest whose verdict cannot pass by doing nothing:
let mut manifest = ProofManifest::new();
manifest.record(emitted);
assert!(manifest.is_clean_pass());          // false when empty or any non-pass entry
manifest.write_jsonl(&proof_dir.join("proof-manifest.jsonl"))?;
```

`ProofManifest::is_clean_pass()` is the log-completeness verdict for this layer:
it is `true` only when there is **at least one** entry and **every** entry is a
trustworthy `pass`. An empty manifest (a gate that ran nothing) and any single
`timeout` / `stale-artifact` / `generated-only` / `fail` / `partial-proof` /
`skipped` entry both return `false`. `worst_status()` surfaces the single most
severe outcome for a one-line rollup.

Append `,e2e_repro_capsule_gate` to the integration list in §4. Set
`CASS_PROOF_DIR` to a private, fresh directory on the worker to retain
each `<label>.proof.json`.

`tests/e2e_repro_capsule_gate.rs` is the reference adopter: its `run_capsule`
emits a proof artifact per invocation when `CASS_PROOF_DIR` is set, and
`proof_artifacts_emit_and_distinguish_pass_from_timeout` proves end-to-end that a
real passing run emits a `pass` artifact while a timeout-before-assertions emits
`timeout` (and sinks the manifest). Cite the retained artifacts and DSR
receipt. Add `proof_artifact` to the library filters to exercise the classifier.

## 9. Local guided-operations dashboard (`5u82n.12`)

The dashboard is a human-readable, read-only projection over existing robot
contracts. Render its self-contained offline HTML to stdout:

```sh
cass swarm dashboard --html > /tmp/cass-operations-dashboard.html
```

The report has no JavaScript, network dependency, form, apply mode, or file/DB
mutation path. The shell redirection above is the operator's explicit choice;
`cass` itself never writes the report. For deterministic test or support
fixtures, pass `--fixture <path>` (or `--fixture-dir <dir> --fixture-id <id>`).

Agents must not parse the HTML. Consume the underlying JSON contracts directly:

```sh
cass guide <intent> --json
cass swarm macros --json
cass swarm resource-plan --json
cass swarm privacy-preview --json
cass swarm repro-capsule --json
cass search <query> --robot --robot-meta
cass swarm evidence --json
```

The capsule's `rerun.command_template` is the real read-only surface:
`cass swarm repro-capsule --json --fixture repro-capsule.fixture.json`.
The emitted capsule is itself a valid, redacted input fixture. Save it under
that fixed filename and run the command from the same directory. The operator's
original path is intentionally omitted, and the capsule id remains provenance
metadata rather than a command-line flag.
Replay guarantees the same scrubbed capsule body and capsule id. Run-local
timestamps, redaction counters, and diagnostic status are regenerated and may
differ from the first render.

Use `cass swarm dashboard --json` only when automation needs the normalized
cross-surface rollup (current goal, blockers, warning counts, recent capsule
metadata, and the next proof command). Search/session content is never copied
into that model; trust is metadata-only, paths/secrets are redacted, and local
capsule links must be safe relative paths.

Add `operations_dashboard` to the library filters and append
`,operations_dashboard_contract` to the integration list in §4. Check the
fixture adapter, deterministic HTML, escaping, long paths, empty, partial
and blocked states, redaction and the absence of network access and writes.

## 10. Integrated guided-operations golden gate (`5u82n.13`)

The capstone gate runs the guided surfaces together against checked-in,
synthetic fixtures and freezes their composed contract. It writes runtime audit
artifacts into an isolated temporary directory: stdout, stderr, and parsed JSON
for each scenario plus redaction, fixture-manifest, timing, and assertion
summaries. The temporary artifact set is validated during the test; the stable,
scrubbed robot rollup and reviewed command matrix live under
`tests/golden/guided_ops/`.

Append `,e2e_guided_ops_golden_gate` to the integration list in §4.

The pass contract requires an unchanged before/after HOME and data-directory
snapshot, zero private-marker leaks, robot-safe recommendations, every command
inside its timing budget, and a full `bv --robot-insights` result with zero
dependency cycles. If `bv` skips cycle analysis, run `br dep cycles --json`
and retain that result separately. Regeneration is opt-in via `UPDATE_GUIDED_OPS_GOLDENS=1` and
must be followed by byte-level review of both goldens and a second non-update
run.

## 11. Gated guide apply/run mode (`5u82n.17`)

`cass guide` remains a dry-run unless `--apply` (alias `--run`) is explicit.
Every recognized plan now includes a deterministic `execution` transcript with
tokenized argv, allowlist decision, mutation class, rch decision, proof-gate
result/source, and per-step confirmation evidence. Macro command identifiers are
never passed to a shell.

Before a mutating adapter can run, apply mode requires ready prerequisites,
clear stop conditions, exact privacy/cost-tier acceptance where applicable, the
macro's rch grant, all preceding proof gates, and `--confirm-step <N>` for that
exact mutation. Confirmations do not carry between steps. Fixture apply is
permanently non-mutating, even when every grant is present; this is the stable
way to exercise a fully authorized transcript in tests.

```sh
# Read-only plan and transcript.
cass guide support-capsule --json

# Gated live apply. Review the dry-run and resource/privacy surfaces first.
cass guide support-capsule --apply \
  --confirm-fact db_present \
  --accept-privacy-tier redacted \
  --accept-cost-risk medium \
  --confirm-stop-conditions-clear \
  --confirm-step 3 \
  --json
```

An apply request can still return `overall_status=blocked` or
`awaiting-confirmation`; inspect `execution.global_gates[]` and
`execution.transcript[]` rather than inferring success from the request flag.
Only the closed, parameter-complete support-capsule mutation adapter is live in
this slice. Other mutation identifiers remain honestly `adapter-unavailable`
until they have equally strict typed inputs and rollback/proof coverage.

Append `,e2e_guide_apply_gate` to the integration list in §4 to check the
CLI contract, fixture preservation, deterministic transcript and the
readiness, privacy, cost, RCH, stop and confirmation checks.
