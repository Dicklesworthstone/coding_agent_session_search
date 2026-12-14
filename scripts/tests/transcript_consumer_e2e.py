#!/usr/bin/env python3
"""Exercise the real supplied-transcript stdin consumer with synthetic input.

Build examples/normalize_transcript.rs first. This independent oracle writes
source, fixture and binary digests, comparisons, and a failing control.
"""

import argparse
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
FIRST = b'{"schema_version":1,"id":"a","role":"user","author":"alice","content":"hello"}'
SECOND = b'{"schema_version":1,"id":"b","parent_id":"a","role":"assistant","content":"reply"}'
FUTURE = b'{"schema_version":2,"id":"future","role":"assistant","content":"not admitted"}'
TAIL = b'{"schema_version":1,"content":"unfinished'


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inspect_view(value):
    return {
        "schema_version": value["schema_version"],
        "source_id": value["source"]["provenance"]["source_id"],
        "owner": value["source"]["owner"],
        "source_path": value["source"]["source_path"],
        "contents": [message["content"] for record in value["records"]
                     for message in record["messages"]],
        "duplicates": [record["duplicate_of"] for record in value["records"]],
        "spans": [record["span"] for record in value["records"]],
        "gaps": [{"kind": gap["kind"], "span": gap["span"]} for gap in value["gaps"]],
    }


def span(start, end, line):
    return {"start_byte": start, "end_byte": end, "line": line}


def expected(owner, contents, spans, duplicates, gaps):
    return {
        "schema_version": 1, "source_id": f"store-{owner}", "owner": owner,
        "source_path": "memory://synthetic/transcript.jsonl", "contents": contents,
        "duplicates": duplicates, "spans": spans, "gaps": gaps,
    }


def compare(want, got):
    if want == got:
        return None
    for key in want:
        if want[key] != got.get(key):
            return {"field": key, "expected": want[key], "observed": got.get(key)}
    return {"field": "unexpected_fields", "expected": want, "observed": got}


def run(args):
    binary = args.binary.resolve(strict=True)
    base = [
        str(binary), "--format", "messages-v1", "--provider", "synthetic",
        "--source-path", "memory://synthetic/transcript.jsonl",
        "--session-id", "synthetic-session",
    ]
    first_span = span(0, len(FIRST), 1)
    duplicate_span = span(len(FIRST) + 1, len(FIRST) * 2 + 1, 2)
    future_span = span(len(FIRST) + 1, len(FIRST) + len(FUTURE) + 1, 2)
    tail_span = span(len(FIRST) + 1, len(FIRST) + len(TAIL) + 1, 2)
    second_span = span(len(FIRST) + 1, len(FIRST) + len(SECOND) + 1, 2)
    fixtures = [
        ("principal_alice", "alice", FIRST + b"\n", [],
         expected("alice", ["hello"], [first_span], [None], [])),
        ("principal_bob", "bob", FIRST + b"\n", [],
         expected("bob", ["hello"], [first_span], [None], [])),
        ("exact_duplicate_retained", "alice", FIRST + b"\n" + FIRST + b"\n", [],
         expected("alice", ["hello", "hello"], [first_span, duplicate_span], [None, 0], [])),
        ("version_refusal", "alice", FIRST + b"\n" + FUTURE + b"\n", [],
         expected("alice", ["hello"], [first_span, future_span], [None, None],
                  [{"kind": "unsupported_version", "span": future_span}])),
        ("truncated_tail", "alice", FIRST + b"\n" + TAIL, [],
         expected("alice", ["hello"], [first_span], [None],
                  [{"kind": "truncated_json", "span": tail_span}])),
        ("stable_prefix", "alice", FIRST + b"\n" + SECOND, ["--stable-prefix"],
         expected("alice", ["hello"], [first_span], [None],
                  [{"kind": "incomplete_tail", "span": second_span}])),
        ("complete_snapshot_tail", "alice", FIRST + b"\n" + SECOND, [],
         expected("alice", ["hello", "reply"], [first_span, second_span], [None, None], [])),
    ]
    cases = []
    for name, owner, payload, flags, want in fixtures:
        command = base + ["--source-id", f"store-{owner}", "--owner", owner] + flags
        result = subprocess.run(command, input=payload, capture_output=True, timeout=30, check=False)
        got = None
        failure = None
        if result.returncode:
            failure = {"field": "exit_status", "expected": 0, "observed": result.returncode}
        else:
            try:
                got = inspect_view(json.loads(result.stdout))
                failure = compare(want, got)
            except (ValueError, TypeError, KeyError) as error:
                failure = {"field": "output_shape", "error": type(error).__name__}
        cases.append({
            "case": name, "fixture_sha256": digest(payload), "fixture_bytes": len(payload),
            "expected": want, "observed": got, "passed": failure is None,
            "first_divergence": failure,
        })

    # Exercise an actual executable refusal before any partial JSON is printed.
    limit_payload = FIRST + b"\n"
    limit_result = subprocess.run(
        base + ["--source-id", "store-alice", "--owner", "alice", "--max-input-bytes", "8"],
        input=limit_payload, capture_output=True, timeout=30, check=False,
    )
    refused = limit_result.returncode != 0 and not limit_result.stdout
    cases.append({
        "case": "input_limit_refusal", "fixture_sha256": digest(limit_payload),
        "expected": {"nonzero_exit": True, "empty_stdout": True},
        "observed": {"nonzero_exit": limit_result.returncode != 0, "empty_stdout": not limit_result.stdout},
        "passed": refused, "first_divergence": None if refused else {"field": "input_limit"},
    })

    packet_payload = FIRST + b"\n" + FUTURE + b"\n"
    packet_result = subprocess.run(
        base + ["--source-id", "store-alice", "--owner", "alice", "--packet"],
        input=packet_payload, capture_output=True, timeout=30, check=False,
    )
    packet_expected = {
        "provider": "synthetic", "session_id": "synthetic-session",
        "source_path": "memory://synthetic/transcript.jsonl",
        "source_id": "store-alice", "owner": "alice", "complete": False,
        "contents": ["hello"], "coordinate_ids": ["a"],
        "refusal": {"kind": "unsupported_version", "span": future_span},
    }
    packet_observed = None
    packet_failure = None
    if packet_result.returncode:
        packet_failure = {"field": "exit_status", "expected": 0, "observed": packet_result.returncode}
    else:
        try:
            payload = json.loads(packet_result.stdout)["payload"]
            metadata = payload["metadata_json"]["transcript"]
            refusal = metadata["gaps"][0]
            packet_observed = {
                "provider": payload["identity"]["agent_slug"],
                "session_id": payload["identity"]["external_id"],
                "source_path": payload["identity"]["source_path"],
                "source_id": payload["provenance"]["source_id"],
                "owner": metadata["source"]["owner"], "complete": metadata["complete"],
                "contents": [message["content"] for message in payload["messages"]],
                "coordinate_ids": [item["native_id"] for item in metadata["message_coordinates"]],
                "refusal": {"kind": refusal["kind"], "span": refusal["span"]},
            }
            packet_failure = compare(packet_expected, packet_observed)
        except (ValueError, TypeError, KeyError, IndexError) as error:
            packet_failure = {"field": "packet_shape", "error": type(error).__name__}
    cases.append({
        "case": "packet_ownership_and_refusal", "fixture_sha256": digest(packet_payload),
        "expected": packet_expected, "observed": packet_observed,
        "passed": packet_failure is None, "first_divergence": packet_failure,
    })

    # The independent comparison must also reject plausible but wrong ordering.
    control = dict(fixtures[-1][-1])
    control["contents"] = ["reply", "hello"]
    control_rejected = compare(fixtures[-1][-1], control) is not None
    source_paths = [
        "Cargo.lock", "src/connectors/mod.rs", "src/connectors/transcript.rs",
        "src/connectors/codex/modern_projection.rs", "src/model/conversation_packet.rs",
        "src/model/types.rs", "examples/normalize_transcript.rs", "tests/transcript_boundary.rs",
        "tests/transcript_native.rs",
        "scripts/tests/transcript_consumer_e2e.py",
    ]
    source_paths.extend(str(path.relative_to(ROOT)) for path in sorted(
        (ROOT / "src/connectors/transcript").glob("*.rs")
    ))
    revision = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
        timeout=30, check=True,
    ).stdout.strip()
    source_status = subprocess.run(
        ["git", "status", "--porcelain", "--untracked-files=normal", "--", *source_paths],
        cwd=ROOT, capture_output=True, text=True, timeout=30, check=True,
    ).stdout
    passed = sum(case["passed"] for case in cases)
    receipt = {
        "schema_version": 1, "contract": "cass.supplied_transcript.v1", "revision": revision,
        "source_tree_dirty": bool(source_status.strip()),
        "declared_build": {"target": args.target, "features": args.features},
        "binary_sha256": digest(binary.read_bytes()),
        "source_sha256": {path: digest((ROOT / path).read_bytes()) for path in source_paths},
        "case_count": len(cases), "passed_count": passed, "failed_count": len(cases) - passed,
        "failing_control_rejected": control_rejected,
        "first_divergence": next((case for case in cases if not case["passed"]), None),
        "cases": cases,
        "replay_command": shlex.join([sys.executable, str(Path(__file__).resolve()), *sys.argv[1:]]),
    }
    rendered = json.dumps(receipt, indent=2, ensure_ascii=False) + "\n"
    if args.receipt:
        args.receipt.write_text(rendered, encoding="utf-8")
    print(rendered, end="")
    return 0 if passed == len(cases) and control_rejected else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--target", required=True, help="Actual target used to build the consumer")
    parser.add_argument("--features", default="default", help="Features used to build the consumer")
    parser.add_argument("--receipt", type=Path)
    args = parser.parse_args()
    try:
        return run(args)
    except (OSError, subprocess.SubprocessError) as error:
        print(f"transcript consumer check failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
