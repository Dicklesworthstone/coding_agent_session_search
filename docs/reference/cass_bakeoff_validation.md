# Cass Bake-off Validation

## Purpose
Measure NDCG@10 and one-shot search latency with a real Factory index and
a single executable. Use a fresh private directory for each run. It can
already contain a `models/` directory. No models are downloaded.

## Inputs
- Corpus: `xf/tests/fixtures/benchmark_corpus.json`
- Generated sessions: Factory connector JSONL under `<data_dir>/.factory/sessions/<slug>/...`
- Each selected question is sent verbatim. Every question needs a positive
  relevance judgment in the selected documents. Each judgment must refer to a
  document in the original corpus. Both subsets are ordered prefixes.

## How to run
```bash
MODE=lexical ./scripts/bakeoff/cass_validation_e2e.sh
```

## Common overrides
```bash
# Five-question diagnostic
MODE=lexical SMOKE=1 STRICT=0 ./scripts/bakeoff/cass_validation_e2e.sh

# Use a fresh directory containing the local model bundles
DATA_DIR="$RUN_ROOT/hybrid" MODE=hybrid RERANK=1 ./scripts/bakeoff/cass_validation_e2e.sh

# First-word diagnostic on the same corpus
MODE=lexical QUERY_SET=keyword STRICT=0 ./scripts/bakeoff/cass_validation_e2e.sh
```

## Environment variables
- `CASS_BIN` takes one executable path. Discovery tries release, debug and then PATH.
- `CORPUS_PATH`: corpus JSON path
- `DATA_DIR`: cass data dir for the run
- `MAX_DOCS` defaults to all documents. `MAX_QUERIES` defaults to 50.
- `LIMIT` defaults to 10 and cannot be lower. `QUERY_TIMEOUT_S` defaults to 120.
- `MODE`: `semantic`, `hybrid`, or `lexical`
- `EMBEDDER` selects the index model. `MODEL` must match if supplied.
  The default `fastembed` selects `minilm`. Also supported are
  `multilingual-minilm` and the diagnostic-only `hash` control.
- `EMBEDDING_FINGERPRINT` optionally pins the expected lowercase SHA-256.
  Semantic and hybrid runs require a consistent query embedder, identity
  fingerprint and complete semantic generation across all questions.
- `RERANK`: set `1` to enable reranking
- `RERANKER`: reranker model name
- The runner forces `--no-daemon`. A daemon request fails because the
  daemon policy does not establish which process actually ran inference.
- `NDCG_MIN`: minimum acceptable NDCG@10 (default 0.25)
- `LATENCY_P95_MAX_MS`: max acceptable p95 latency (default 500)
- `STRICT`: set `1` to fail if thresholds are not met
- `SMOKE=1` caps the run at five questions. `QUERY_SET=keyword` sends only
  the first word of each question. Both are diagnostic controls.
- `REPORT_JSON`: output report path
- `REPORT_DOC`: doc to append summary
- `APPEND_DOCS=1` appends a qualifying summary. The default is off.

## Outputs
- JSON report: `<data_dir>/validation_report.json`
- `per_query_scores.json` beside the report holds ranks, judgments, observed
  model IDs, failures and durations. IDs such as `q000001` and `d000002`
  are zero-based positions in the input.
- Log file: `<data_dir>/validation.log`

## Notes
- Both commands use a private HOME and XDG directories with automatic refresh
  disabled and external sources ignored. Reports omit questions, original
  document IDs, paths, result text and subprocess diagnostics. The retained
  sessions and index contain the original document text. Keep them private.
- The runner calls `cass models verify` before and after scoring and checks
  each installed model file against the candidate's manifest. A missing or
  corrupt `models/ms-marco-MiniLM-L-6-v2` bundle stops a requested rerank.
  Every response must confirm the scores were applied. Older binaries without
  execution metadata cannot qualify model-dependent runs.

## Example report fields
```json
{
  "model_id": "minilm",
  "corpus_hash": "<sha256>",
  "ndcg_at_10": 0.42,
  "latency_ms_p50": 12,
  "latency_ms_p95": 30,
  "eligible": true,
  "warnings": [],
  "binary_sha256": "<sha256>",
  "cohort_sha256": "<sha256>",
  "scores_sha256": "<sha256>",
  "completed_queries": 50,
  "run_id": "20260126T021000Z",
  "timestamp": "2026-01-26T02:10:00Z",
  "query_count": 50,
  "mode": "semantic",
  "limit": 10,
  "rerank": false,
  "reranker": null,
  "daemon": false,
  "no_daemon": true
}
```

## Eligibility rules
- Every full question must complete on the requested path. A genuine zero-hit
  search scores zero. Skips, timeouts, changed inputs, missing model evidence
  and fallbacks invalidate the aggregate.
- NDCG@10 must reach 0.25 and p95 must be at most 500 ms. Overrides may only
  tighten these bounds. Comparisons use unrounded values.
- Check `eligible` even on exit zero. `STRICT=0` permits below-threshold
  diagnostics. Diagnostics never qualify. Incomplete runs still exit nonzero.

## Run history

The six January 2026 runs below used the earlier keyword procedure. None
qualified. Compare new full-question results only with matching input and
question digests.

## Run 20260126T040812Z
- Timestamp: 2026-01-26T04:12:00.384740Z
- Model: minilm
- Mode: semantic
- Rerank: false (reranker: null)
- Daemon: false (no_daemon: true)
- NDCG@10: 0.070061
- Latency p50: 2960 ms
- Latency p95: 13156 ms
- Eligible: false
- Warnings:
  - ndcg_at_10 below threshold (0.0701 < 0.25)
  - latency_p95 above threshold (13155.56ms > 500.0ms)
- Notes: reranker model not installed; rerank disabled for this run

## Run 20260130T030942Z
- Timestamp: 2026-01-30T03:10:05.196868Z
- Model: auto
- Mode: lexical
- Rerank: False (reranker: None)
- Daemon: False (no_daemon: False)
- NDCG@10: 0.0
- Latency p50: 339 ms
- Latency p95: 432 ms
- Eligible: False
- Warnings:
  - ndcg_at_10 below threshold (0.0000 < 0.25)
  - cutoff exception: STRICT=0

## Run 20260130T031632Z
- Timestamp: 2026-01-30T03:16:52.362967Z
- Model: auto
- Mode: lexical
- Rerank: False (reranker: None)
- Daemon: False (no_daemon: False)
- NDCG@10: 0.0
- Latency p50: 928 ms
- Latency p95: 1091 ms
- Eligible: False
- Warnings:
  - ndcg_at_10 below threshold (0.0000 < 0.25)
  - latency_p95 above threshold (1091.17ms > 500.0ms)
  - cutoff exception: STRICT=0

## Run 20260130T031904Z
- Timestamp: 2026-01-30T03:19:27.285658Z
- Model: auto
- Mode: lexical
- Rerank: False (reranker: None)
- Daemon: False (no_daemon: False)
- NDCG@10: 0.0
- Latency p50: 810 ms
- Latency p95: 884 ms
- Eligible: False
- Warnings:
  - ndcg_at_10 below threshold (0.0000 < 0.25)
  - latency_p95 above threshold (883.81ms > 500.0ms)
  - cutoff exception: STRICT=0

## Run 20260130T032108Z
- Timestamp: 2026-01-30T03:21:24.076651Z
- Model: auto
- Mode: lexical
- Rerank: False (reranker: None)
- Daemon: False (no_daemon: False)
- NDCG@10: 0.041154
- Latency p50: 224 ms
- Latency p95: 270 ms
- Eligible: False
- Warnings:
  - ndcg_at_10 below threshold (0.0412 < 0.25)
  - cutoff exception: STRICT=0

## Run 20260130T032714Z
- Timestamp: 2026-01-30T03:27:24.220879Z
- Model: auto
- Mode: semantic
- Rerank: False (reranker: None)
- Daemon: False (no_daemon: True)
- NDCG@10: 0.117723
- Latency p50: 255 ms
- Latency p95: 454 ms
- Eligible: False
- Warnings:
  - ndcg_at_10 below threshold (0.1177 < 0.25)
  - cutoff exception: STRICT=0
