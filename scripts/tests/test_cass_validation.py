"""Exercise the bake-off runner with a real cass binary and private Factory sessions."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RUNNER = Path(__file__).resolve().parents[1] / "bakeoff/cass_validation_e2e.sh"


def corpus():
    return {
        "corpus": [
            {"id": "../private-one", "text": "redfinch orchard"},
            {"id": "private-two", "text": "redfinch anvil"},
        ],
        "queries": [
            {"id": "private-q1", "text": "redfinch orchard", "relevants": {"../private-one": 2}},
            {"id": "private-q2", "text": "redfinch anvil", "relevants": {"private-two": 2}},
        ],
    }


class Validation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.binary = Path(os.environ["CASS_BIN"]).resolve(strict=True)
        with cls.binary.open("rb") as stream:
            cls.binary_digest = hashlib.file_digest(stream, "sha256").hexdigest()

    def evaluate(self, *, code=2, inputs=None, broken_bundle=False, **options):
        root = Path(tempfile.mkdtemp(prefix="cass-ranking-"))
        source = root / "input.json"
        source.write_text(json.dumps(corpus() if inputs is None else inputs), encoding="utf-8")
        data = root / "fresh data"
        if broken_bundle:
            folder = data / "models" / "ms-marco-MiniLM-L-6-v2"
            folder.mkdir(parents=True)
            for name in ("model.safetensors", "tokenizer.json", "config.json",
                         "special_tokens_map.json", "tokenizer_config.json"):
                (folder / name).write_bytes(b"corrupt")
        environment = dict(PATH="/usr/bin:/bin", HOME=str(root), CASS_BIN=str(self.binary),
                           CORPUS_PATH=str(source), DATA_DIR=str(data), APPEND_DOCS="0",
                           MODE="lexical", CASS_DB_PATH=str(root / "unrelated.db"))
        environment.update(options)
        proc = subprocess.run(["bash", RUNNER], cwd=root, env=environment,
                              capture_output=True, check=False, timeout=120)
        self.assertEqual(proc.returncode, code)
        report = (data / "validation_report.json").read_bytes()
        scores = (data / "per_query_scores.json").read_bytes()
        log = (data / "validation.log").read_bytes()
        for marker in (b"private-", b"redfinch", b"orchard", b"anvil", bytes(root)):
            self.assertNotIn(marker, report + scores + log + proc.stdout + proc.stderr)
        self.assertFalse((root / "unrelated.db").exists())
        self.assertFalse(list(data.rglob("private-one.jsonl")))
        try:
            result = json.loads(report)
            self.assertEqual(result, json.loads(proc.stdout))
            rows = json.loads(scores)
        except (json.JSONDecodeError, UnicodeError):
            self.fail("Invalid JSON in the report, stdout or per-question scores")
        self.assertEqual(result["scores_sha256"], hashlib.sha256(scores).hexdigest())
        if code:
            self.assertFalse(result["eligible"])
        return result, rows

    def test_full_questions_choose_different_documents(self):
        result, rows = self.evaluate(code=0)
        self.assertTrue(result["eligible"])
        self.assertEqual(result["binary_sha256"], self.binary_digest)
        self.assertEqual(result["ndcg_at_10"], 1.0)
        self.assertEqual(result["completed_queries"], 2)
        self.assertEqual([r["ranks"] for r in rows], [["d000000"], ["d000001"]])
        self.assertTrue(all(r["latency_ms"] > 0 for r in rows))

    def test_keyword_smoke_and_permissive_runs_never_qualify(self):
        for flags in ({"QUERY_SET": "keyword"}, {"SMOKE": "1"}, {"STRICT": "0"}):
            with self.subTest(**flags):
                result, rows = self.evaluate(code=0, **flags)
                self.assertTrue(result["diagnostic_only"])
                self.assertFalse(result["eligible"])
                if "QUERY_SET" in flags:
                    self.assertEqual(rows[0]["ranks"], rows[1]["ranks"])
                    self.assertEqual(len(rows[0]["ranks"]), 2)

    def test_no_truth_cannot_be_averaged_away(self):
        result, rows = self.evaluate(MAX_DOCS="1")
        self.assertEqual(result["warnings"], ["empty-truth"])
        self.assertEqual(result["query_count"], 2)
        self.assertEqual([r["status"] for r in rows], ["not-run", "not-run"])
        self.assertIsNone(result["ndcg_at_10"])

    def test_bad_question_or_truth_is_never_skipped(self):
        for patch in ({"text": " "}, {"id": "private-q1"}, {"relevants": {"private-two": -1}},
                      {"relevants": {"private-two": True}}, {"relevants": {}}):
            with self.subTest(field=next(iter(patch))):
                inputs = corpus()
                inputs["queries"][1].update(patch)
                result, _ = self.evaluate(inputs=inputs)
                self.assertEqual(result["completed_queries"], 0)
                self.assertIsNone(result["ndcg_at_10"])

    def test_missing_reranker_stops_before_indexing(self):
        result, rows = self.evaluate(RERANK="1", STRICT="0")
        self.assertTrue(result["rerank"])
        self.assertEqual(result["warnings"], ["missing-reranker"])
        self.assertEqual([r["status"] for r in rows], ["not-run", "not-run"])

    def test_unknown_truth_cannot_improve_the_ideal_ranking(self):
        inputs = corpus()
        inputs["queries"][0]["relevants"]["private-missing"] = 4
        result, _ = self.evaluate(inputs=inputs)
        self.assertEqual(result["warnings"], ["unknown-truth-id"])
        self.assertIsNone(result["ndcg_at_10"])

    def test_wrong_weights_and_missing_embedders_fail_before_scoring(self):
        result, _ = self.evaluate(broken_bundle=True, RERANK="1", RERANKER="ms-marco-MiniLM-L-6-v2")
        self.assertEqual(result["warnings"], ["invalid-reranker"])
        self.assertNotIn("index_ms", result)
        for mode in ("semantic", "hybrid"):
            with self.subTest(mode=mode):
                result, _ = self.evaluate(MODE=mode)
                self.assertEqual(result["warnings"], ["missing-embedder"])
                self.assertNotIn("index_ms", result)

    def test_query_timeouts_stay_in_the_cohort(self):
        result, rows = self.evaluate(QUERY_TIMEOUT_S="0.000001")
        self.assertEqual(result["warnings"], ["incomplete-cohort"])
        self.assertEqual([r["error"] for r in rows], ["timeout", "timeout"])
        self.assertIsNone(result["latency_ms_p95"])

    def test_no_threshold_bypass_or_implicit_model_substitution(self):
        for flags in ({"NDCG_MIN": "0.249"}, {"NDCG_MIN": "nan"},
                      {"LATENCY_P95_MAX_MS": "501"}, {"LIMIT": "5"}, {"DAEMON": "1"},
                      {"RERANK": "1", "RERANKER": "private-unsupported"},
                      {"MODE": "hybrid", "EMBEDDER": "hash", "MODEL": "minilm"}):
            with self.subTest(**flags):
                result, _ = self.evaluate(**flags)
                self.assertEqual(result["completed_queries"], 0)
                self.assertTrue(result["warnings"])


if __name__ == "__main__":
    unittest.main()
