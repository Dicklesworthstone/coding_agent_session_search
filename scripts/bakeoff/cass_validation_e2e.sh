#!/usr/bin/env bash
# cass_validation_e2e.sh — End-to-end validation for cass bake-off winners (bd-39th)
#
# This script:
#   1) Generates a temporary Factory connector dataset from the xf benchmark corpus
#   2) Indexes it with cass
#   3) Runs semantic/hybrid searches to compute NDCG@10 and latency
#   4) Emits a JSON report and optionally appends a summary to docs
#
# Usage:
#   ./scripts/bakeoff/cass_validation_e2e.sh
#
# Environment:
#   CASS_BIN             - single cass executable (default: target/release/cass, target/debug/cass, or cass on PATH)
#   CORPUS_PATH          - benchmark corpus JSON (default: /data/projects/xf/tests/fixtures/benchmark_corpus.json)
#   DATA_DIR             - cass data dir to use (default: tmp/bakeoff_validation_<timestamp>)
#   MAX_DOCS             - number of corpus docs to index (default: all)
#   MAX_QUERIES          - number of queries to evaluate (default: 50)
#   LIMIT                - search limit (default: 10)
#   MODE                 - search mode: semantic|hybrid|lexical (default: semantic)
#   EMBEDDER             - embedder for index: hash, fastembed (default: fastembed)
#   MODEL                - pinned query model (defaults to the indexing model)
#   RERANK               - set to 1 to enable reranking (default: 0)
#   RERANKER             - reranker model name (optional)
#   EMBEDDING_FINGERPRINT - optional expected query embedder identity SHA-256
#   DAEMON               - must be 0, daemon execution cannot be verified here
#   NDCG_MIN             - minimum acceptable NDCG@10 (default: 0.25)
#   LATENCY_P95_MAX_MS   - max acceptable p95 latency (default: 500)
#   STRICT               - 0 allows diagnostic runs only, never an eligible score
#   SMOKE                - cap queries at 5, disable doc append and eligibility
#   QUERY_SET            - full (default) or keyword (diagnostic control only)
#   QUERY_TIMEOUT_S      - process deadline per question (default: 120)
#   REPORT_JSON          - path for JSON report (default: <DATA_DIR>/validation_report.json)
#   REPORT_DOC           - doc path to append summary (default: docs/reference/cass_bakeoff_validation.md)
#   APPEND_DOCS          - set to 1 to append a qualifying summary to docs (default: 0)

set -euo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)-$$"

CORPUS_PATH="${CORPUS_PATH:-/data/projects/xf/tests/fixtures/benchmark_corpus.json}"
DATA_DIR="${DATA_DIR:-$REPO_ROOT/tmp/bakeoff_validation_$RUN_ID}"
MAX_DOCS="${MAX_DOCS:-all}"
MAX_QUERIES="${MAX_QUERIES:-50}"
LIMIT="${LIMIT:-10}"
MODE="${MODE:-semantic}"
EMBEDDER="${EMBEDDER:-fastembed}"
MODEL="${MODEL:-}"
RERANK="${RERANK:-0}"
RERANKER="${RERANKER:-}"
DAEMON="${DAEMON:-0}"
NO_DAEMON="${NO_DAEMON:-1}"
EMBEDDING_FINGERPRINT="${EMBEDDING_FINGERPRINT:-}"
NDCG_MIN="${NDCG_MIN:-0.25}"
LATENCY_P95_MAX_MS="${LATENCY_P95_MAX_MS:-500}"
STRICT="${STRICT:-1}"
SMOKE="${SMOKE:-0}"
REPORT_JSON="${REPORT_JSON:-$DATA_DIR/validation_report.json}"
REPORT_DOC="${REPORT_DOC:-$REPO_ROOT/docs/reference/cass_bakeoff_validation.md}"
APPEND_DOCS="${APPEND_DOCS:-0}"
QUERY_SET="${QUERY_SET:-full}"
QUERY_TIMEOUT_S="${QUERY_TIMEOUT_S:-120}"

LOG_FILE="$DATA_DIR/validation.log"
WORKSPACE_SLUG="${WORKSPACE_SLUG:--tmp-cass-validation}"

export QUERY_SET QUERY_TIMEOUT_S EMBEDDING_FINGERPRINT LOG_FILE
export CORPUS_PATH DATA_DIR MAX_DOCS MAX_QUERIES LIMIT MODE EMBEDDER MODEL RERANK RERANKER DAEMON NO_DAEMON
export NDCG_MIN LATENCY_P95_MAX_MS STRICT REPORT_JSON REPORT_DOC APPEND_DOCS RUN_ID WORKSPACE_SLUG SMOKE

if [[ -z "${CASS_BIN:-}" ]]; then
    if [[ -x "$REPO_ROOT/target/release/cass" ]]; then
        CASS_BIN="$REPO_ROOT/target/release/cass"
    elif [[ -x "$REPO_ROOT/target/debug/cass" ]]; then
        CASS_BIN="$REPO_ROOT/target/debug/cass"
    elif command -v cass >/dev/null 2>&1; then
        CASS_BIN="$(command -v cass)"
    else
        echo "cass binary not found. Set CASS_BIN to the executable path." >&2
        exit 1
    fi
fi
export CASS_BIN

# Read the corpus once. Indexing and every search use the same private home,
# binary, immutable question sequence and relevance judgments.
python3 - <<'PY'
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import time
from pathlib import Path
from datetime import datetime, timezone

cfg = os.environ
data = Path(cfg["DATA_DIR"]).resolve()
report_file = Path(cfg["REPORT_JSON"]).absolute()
scores_file = report_file.with_name("per_query_scores.json")
mode = cfg["MODE"]
rerank = cfg["RERANK"] == "1"
strict = cfg["STRICT"] == "1"
smoke = cfg["SMOKE"] == "1"
keyword = cfg["QUERY_SET"] == "keyword"
reranker_id = "ms-marco-minilm-l6-v2"
models = {"hash": "fnv1a-384", "minilm": "minilm-384",
          "multilingual-minilm": "multilingual-minilm-384"}
index_model = {"fastembed": "minilm"}.get(cfg["EMBEDDER"], cfg["EMBEDDER"])
model = cfg["MODEL"] or index_model
env = dict(PATH="/usr/bin:/bin", LANG="C.UTF-8", HOME=str(data),
           XDG_DATA_HOME=str(data / "share"), XDG_CONFIG_HOME=str(data / "config"),
           XDG_CACHE_HOME=str(data / "cache"), TMPDIR=str(data), CASS_DATA_DIR=str(data),
           CASS_IGNORE_SOURCES_CONFIG="1", CASS_AUTO_REFRESH="0",
           CODING_AGENT_SEARCH_NO_UPDATE_PROMPT="1")


class Invalid(Exception):
    """Only fixed diagnostic codes may reach the report."""


def require(condition, code):
    if not condition:
        raise Invalid(code)


def parse(raw):
    def unique(pairs):
        fields = dict(pairs)
        require(len(fields) == len(pairs), "duplicate-key")
        return fields
    return json.loads(raw, object_pairs_hook=unique)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_new(path, value):
    with path.open("x", encoding="utf-8") as stream:
        print(json.dumps(value, indent=2, allow_nan=False), file=stream)


def freeze(raw, max_queries):
    corpus = parse(raw)
    docs = corpus["corpus"]
    require(isinstance(docs, list) and docs and isinstance(corpus["queries"], list),
            "invalid-corpus")
    cap = len(docs) if cfg["MAX_DOCS"] == "all" else int(cfg["MAX_DOCS"])
    require(cap > 0, "invalid-doc-limit")
    known = set()
    ids = {}
    for pos, doc in enumerate(docs):
        key = doc["id"]
        require(type(key) in (str, int) and str(key).strip() and str(key) not in known,
                "invalid-document-id")
        known.add(str(key))
        if pos >= cap:
            continue
        require(isinstance(doc["text"], str) and doc["text"].strip(), "empty-document")
        ids[str(key)] = f"d{pos:06d}"
    questions = []
    seen = set()
    for pos, item in enumerate(corpus["queries"][:max_queries]):
        text = item["text"]
        require(isinstance(text, str) and text.strip() and "\0" not in text, "empty-query")
        if "id" in item:
            key = item["id"]
            require(type(key) in (str, int) and str(key).strip() and str(key) not in seen,
                    "invalid-query-id")
            seen.add(str(key))
        truth = {}
        for key, grade in item["relevants"].items():
            require(key in known, "unknown-truth-id")
            require(type(grade) in (int, float) and 0 <= grade <= 100, "invalid-relevance")
            if key in ids and grade > 0:
                truth[ids[key]] = grade
        questions.append((f"q{pos:06d}", text.split()[0] if keyword else text, truth))
    require(questions, "empty-cohort")
    return docs[:cap], ids, questions


def verified_assets(binary, name):
    # A successful verify command can still report a missing or broken model.
    # Use the candidate's pinned manifest. Never repair or download anything.
    proc = subprocess.run([binary, "models", "verify", "--model", name, "--data-dir", data, "--json"],
                          cwd=data, env=env, capture_output=True, timeout=120, check=False)
    require(proc.returncode == 0, "verification-failed")
    result = parse(proc.stdout)
    kind = "reranker" if name == "ms-marco" else "embedder"
    require(result.get("files"), "missing-" + kind)
    require(result["all_valid"] is True, "invalid-" + kind)
    assets = {}
    for item in result["files"]:
        key = item["local_name"]
        require(item["valid"] is True and item["actual_sha256"] == item["expected_sha256"]
                and re.fullmatch("[0-9a-f]{64}", item["actual_sha256"])
                and re.fullmatch("[a-zA-Z0-9_.-]+", key) and key not in assets, "invalid-" + kind)
        assets[key] = item["actual_sha256"]
    require({"model.safetensors", "tokenizer.json"}.issubset(assets), "invalid-" + kind)
    return assets


def index(binary, docs, ids, root):
    root.mkdir(parents=True)
    for doc in docs:
        key = ids[str(doc["id"])]
        start = dict(type="session_start", id=key, title="validation", owner="cass_validation",
                     cwd="/tmp/cass_validation")
        message = dict(type="message", timestamp="2026-01-01T00:00:00Z",
                       message=dict(role="assistant", content=doc["text"]))
        with (root / f"{key}.jsonl").open("x", encoding="utf-8") as out:
            print(json.dumps(start), json.dumps(message), sep="\n", file=out)
    args = [binary, "index", "--full", "--data-dir", data, "--json"]
    if mode != "lexical":
        args += ["--semantic", "--embedder", cfg["EMBEDDER"]]
    proc = subprocess.run(args, cwd=data, env=env, capture_output=True, timeout=1800, check=False)
    require(proc.returncode == 0, "index-failed")
    result = parse(proc.stdout)
    require(result["success"] is True and result["indexing_stats"]["scan_had_errors"] is False
            and not result.get("warnings") and not result.get("warning")
            and result["quarantined_conversations"] == 0
            and result["conversations"] == result["messages"] == len(docs), "partial-index")


def dcg_at_k(rels, k):
    out = 0.0
    for i, rel in enumerate(rels[:k]):
        rel = rel if (isinstance(rel, (int, float)) and rel == rel) else 0.0
        if rel < 0:
            rel = 0.0
        denom = math.log2(i + 2)
        out += (2.0 ** rel - 1.0) / denom
    return out


def ndcg_at_k(ranked_rels, ideal_rels, k):
    dcg = dcg_at_k(ranked_rels, k)
    if dcg == 0.0:
        return 0.0
    ideal_sorted = sorted([r for r in ideal_rels if r == r and r > 0], reverse=True)
    idcg = dcg_at_k(ideal_sorted, k)
    return 0.0 if idcg == 0.0 else dcg / idcg


def percentile(values, pct):
    if not values:
        return 0.0
    values = sorted(values)
    if len(values) == 1:
        return float(values[0])
    k = (len(values) - 1) * (pct / 100.0)
    f = int(k)
    c = min(f + 1, len(values) - 1)
    if f == c:
        return float(values[f])
    return float(values[f] + (values[c] - values[f]) * (k - f))


def verify(payload, text, files, row):
    meta = payload["_meta"]
    effective = meta["effective"]
    require(payload["query"] == effective["query"] == text
            and effective["auto_corrections"] == [] and effective["query_recoveries"] == [],
            "query-changed")
    require(effective["db_path"] == str(data / "agent_search.db")
            and effective["daemon"]["use_existing"] is False, "scope-changed")
    require(meta["timed_out"] is False and payload["budget"]["timed_out"] is False
            and payload["budget"]["skipped_sections"] == []
            and payload["hits_clamped"] is False, "partial-query")
    require(not payload.get("warnings") and not meta.get("warnings")
            and not payload.get("warning") and not meta.get("warning"), "query-warning")
    require(meta["requested_search_mode"] == meta["search_mode"] == mode
            and meta["mode_defaulted"] is False and meta["semantic_refinement"] is (mode != "lexical")
            and all(meta[field] is None for field in ("fallback_tier", "fallback_reason",
                    "semantic_fallback_reason", "lexical_degrade_reason"))
            and meta["wildcard_fallback"] is False, "mode-degraded")
    phases = meta["query_plan"]["phases"]
    for leg in ("lexical", "semantic"):
        require([p["realized"] for p in phases if p["phase"] == leg] == [mode in (leg, "hybrid")],
                "missing-search-leg")
    fresh = meta["index_freshness"]
    require(fresh["fresh"] is True and fresh["partial"] is False
            and fresh["rebuilding"] is False and fresh["pending_sessions"] == 0, "stale-index")
    row["mode"] = mode
    if mode != "lexical":
        coverage = meta["semantic_coverage"]
        require(coverage["status"] == "complete" and coverage["excluded_candidates"] == 0
                and coverage["published_mutation_seq"] == coverage["current_mutation_seq"]
                and coverage["published_max_message_id"] == coverage["current_max_message_id"]
                and re.fullmatch("[0-9a-f]{64}", coverage["generation"])
                and coverage["candidate_window_limited"] is False, "partial-semantic-coverage")
        fingerprint = effective.get("embedding_fingerprint")
        require(effective.get("embedder_id") == models[model]
                and isinstance(fingerprint, str) and re.fullmatch("[0-9a-f]{64}", fingerprint),
                "unverified-embedder")
        require(not cfg["EMBEDDING_FINGERPRINT"] or cfg["EMBEDDING_FINGERPRINT"] == fingerprint,
                "wrong-embedder-fingerprint")
        row.update(embedder_id=models[model], embedding_fingerprint=fingerprint,
                   generation=coverage["generation"])
    require(effective.get("rerank_requested", False) is rerank
            and effective.get("reranker_id") == (reranker_id if rerank else None),
            "unverified-reranker")
    row["reranker_id"] = effective.get("reranker_id")
    hits = payload["hits"]
    require(isinstance(hits, list) and len(hits) == payload["count"] <= limit, "invalid-hit-count")
    ranks = []
    for hit in hits:
        key = files.get(hit["source_path"])
        require(key and key not in ranks and hit["line_number"] == 1
                and hit["source_id"] == "local" and hit["agent"] == "factory", "invalid-hit")
        ranks.append(key)
    row.update(ranks=ranks, hits=len(ranks))


def measure(binary, text, files, row):
    args = [binary, "search", "--robot", "--robot-meta", "--fields", "minimal",
            "--no-maintenance", "--no-daemon", "--mode", mode, "--limit", str(limit),
            "--data-dir", data]
    if mode != "lexical":
        args += ["--model", model]
    if rerank:
        args += ["--rerank", "--reranker", cfg["RERANKER"] or "ms-marco"]
    start = time.perf_counter()
    try:
        proc = subprocess.run([*args, "--", text], cwd=data, env=env, capture_output=True,
                              timeout=timeout, check=False)
    finally:
        row["latency_ms"] = (time.perf_counter() - start) * 1000
    row["exit"] = proc.returncode
    require(proc.returncode == 0 and not proc.stderr.strip(), "query-failed-or-warned")
    verify(parse(proc.stdout), text, files, row)


def problem(exc):
    if isinstance(exc, Invalid):
        return str(exc)
    if isinstance(exc, subprocess.TimeoutExpired):
        return "timeout"
    return type(exc).__name__


failures = (Invalid, ValueError, KeyError, TypeError, AttributeError, OSError,
            OverflowError, RecursionError, subprocess.SubprocessError)
rows = []
warnings = []
report = dict(run_id=cfg["RUN_ID"], timestamp=datetime.now(timezone.utc).isoformat(),
              eligible=False, query_count=0, warnings=warnings, rerank=rerank, smoke=smoke,
              strict=strict, ndcg_at_10=None, latency_ms_p50=None, latency_ms_p95=None)
data.mkdir(parents=True, exist_ok=True)
if any(entry.name != "models" for entry in data.iterdir()):
    raise SystemExit("Use a fresh DATA_DIR containing at most a models directory")
outputs = {report_file.resolve(), scores_file.resolve(), Path(cfg["LOG_FILE"]).resolve()}
if len(outputs) != 3 or any(path.exists() for path in outputs) or Path(cfg["REPORT_DOC"]).resolve() in outputs:
    raise SystemExit("Use new, distinct report paths")
report_file.parent.mkdir(parents=True, exist_ok=True)
try:
    require(all(cfg[key] in ("0", "1") for key in
                ("RERANK", "DAEMON", "NO_DAEMON", "STRICT", "SMOKE", "APPEND_DOCS")), "bad-switch")
    require(mode in ("lexical", "semantic", "hybrid"), "unknown-mode")
    require(cfg["QUERY_SET"] in ("full", "keyword"), "unknown-query-set")
    require(cfg["DAEMON"] == "0" and cfg["NO_DAEMON"] == "1", "daemon-execution-unverifiable")
    if mode == "lexical":
        require(not cfg["MODEL"] and not cfg["EMBEDDING_FINGERPRINT"], "incompatible-model")
    else:
        require(model == index_model and model in models, "incompatible-model")
        require(not cfg["EMBEDDING_FINGERPRINT"]
                or re.fullmatch("[0-9a-f]{64}", cfg["EMBEDDING_FINGERPRINT"]), "invalid-fingerprint")
    require(not cfg["RERANKER"] or (rerank and cfg["RERANKER"].lower() in
            ("ms-marco", "ms-marco-minilm", "ms-marco-minilm-l-6-v2", reranker_id)),
            "incompatible-reranker")
    slug = cfg["WORKSPACE_SLUG"]
    require(re.fullmatch("[-a-zA-Z0-9_]+", slug), "invalid-workspace")
    limit, cap = int(cfg["LIMIT"]), int(cfg["MAX_QUERIES"])
    timeout = float(cfg["QUERY_TIMEOUT_S"])
    require(limit >= 10 and cap > 0 and math.isfinite(timeout) and timeout > 0, "invalid-limits")
    floor, ceiling = float(cfg["NDCG_MIN"]), float(cfg["LATENCY_P95_MAX_MS"])
    require(0.25 <= floor <= 1 and 0 < ceiling <= 500, "invalid-thresholds")
    report.update(mode=mode, query_set=cfg["QUERY_SET"], limit=limit, daemon=False, no_daemon=True,
                  model_id=model if mode != "lexical" else None, reranker=reranker_id if rerank else None,
                  ndcg_min=floor, latency_p95_max_ms=ceiling, query_timeout_s=timeout)
    binary = Path(shutil.which(cfg["CASS_BIN"]) or cfg["CASS_BIN"]).resolve(strict=True)
    report["binary_sha256"] = digest(binary)
    corpus_file = Path(cfg["CORPUS_PATH"])
    raw = corpus_file.read_bytes()
    report["corpus_hash"] = hashlib.sha256(raw).hexdigest()
    docs, ids, questions = freeze(raw, min(cap, 5) if smoke else cap)
    rows = [dict(query_id=key, truth=truth, status="not-run") for key, _, truth in questions]
    report.update(query_count=len(rows), document_count=len(docs),
                  cohort_sha256=hashlib.sha256(json.dumps(questions, sort_keys=True).encode()).hexdigest())
    require(all(row["truth"] for row in rows), "empty-truth")
    if rerank:
        report["reranker_assets"] = verified_assets(binary, "ms-marco")
    if mode != "lexical" and model != "hash":
        report["embedder_assets"] = verified_assets(binary, model)
    root = data / ".factory" / "sessions" / slug
    began = time.perf_counter()
    index(binary, docs, ids, root)
    report["index_ms"] = (time.perf_counter() - began) * 1000
    files = {str(root / f"{key}.jsonl"): key for key in ids.values()}
    for (_, text, truth), row in zip(questions, rows, strict=True):
        try:
            measure(binary, text, files, row)
            gains = [truth.get(key, 0) for key in row["ranks"]]
            row.update(status="ok", ndcg_at_10=ndcg_at_k(gains, truth.values(), 10))
        except failures as exc:
            row.update(status="failed", error=problem(exc))
    require(digest(binary) == report["binary_sha256"], "binary-changed")
    require(digest(corpus_file) == report["corpus_hash"], "corpus-changed")
    if rerank:
        require(report["reranker_assets"] == verified_assets(binary, "ms-marco"), "reranker-changed")
    if "embedder_assets" in report:
        require(report["embedder_assets"] == verified_assets(binary, model), "embedder-changed")
    require(all(row["status"] == "ok" for row in rows), "incomplete-cohort")
    require(len({row.get("embedding_fingerprint") for row in rows}) == 1, "mixed-embedders")
    require(len({row.get("generation") for row in rows}) == 1, "mixed-generations")
    latencies = [row["latency_ms"] for row in rows]
    score = sum(row["ndcg_at_10"] for row in rows) / len(rows)
    p95 = percentile(latencies, 95)
    report.update(ndcg_at_10=score, latency_ms_p50=percentile(latencies, 50), latency_ms_p95=p95,
                  embedding_fingerprint=rows[0].get("embedding_fingerprint"))
    if score < floor:
        warnings.append("ndcg-below-floor")
    if p95 > ceiling:
        warnings.append("latency-above-ceiling")
except failures as exc:
    warnings.append(problem(exc))

diagnostic = smoke or keyword or not strict or (mode != "lexical" and model == "hash")
report["diagnostic_only"] = diagnostic
report["eligible"] = not warnings and not diagnostic
report["completed_queries"] = sum(row["status"] == "ok" for row in rows)
write_new(scores_file, rows)
report["scores_sha256"] = digest(scores_file)
write_new(Path(cfg["LOG_FILE"]), report)
write_new(report_file, report)
print(json.dumps(report))
if warnings and (strict or report["ndcg_at_10"] is None):
    raise SystemExit(2)
if report["eligible"] and cfg["APPEND_DOCS"] == "1":
    doc = Path(cfg["REPORT_DOC"])
    if not doc.is_file():
        raise SystemExit("No existing report document to append to")
    with doc.open("a", encoding="utf-8") as stream:
        print(f"\n## Run {report['run_id']}\n", file=stream)
        for key in ("timestamp", "binary_sha256", "corpus_hash", "cohort_sha256", "scores_sha256",
                    "document_count", "query_count", "model_id", "embedding_fingerprint", "mode",
                    "reranker", "ndcg_at_10", "latency_ms_p50", "latency_ms_p95", "eligible"):
            print(f"- {key} = {report[key]}", file=stream)
PY
