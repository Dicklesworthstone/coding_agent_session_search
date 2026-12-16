"""Check first reads of a synthetic v0.12.0 archive with a second cass binary.

Run under DSR. Both executables must be trusted. The writer is the published
Linux release. Using it as the reader runs a negative control, never a pass.
The private scratch tree is retained for inspection. Receipts omit payloads.
"""

import argparse
from datetime import datetime, timezone
import hashlib
from hmac import compare_digest
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import time
from typing import NamedTuple
import uuid


WRITER = "ea407d986aba4ee9c2e245ae366f7a7c12129b26110002c64732b75cde62b744"
REPO = Path(__file__).resolve().parents[2]
CONTROL = "riverbirchcontrol"
BENIGN = "RiverFinch"
SURFACES = ("search", "view", "expand", "pack", "json", "messages", "html",
            "html-messages", "pages", "stdio", "mcp", "once")


class Fixture(NamedTuple):
    home: Path
    source: Path
    env: dict
    coords: dict
    service: list
    source_hash: str
    body: str
    archive: dict


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def binaries_match(args):
    return compare_digest(digest(args.writer), WRITER) and compare_digest(
        digest(args.reader).encode(), args.reader_sha256.encode())


def archive_image(root):
    # Compare the real files, including the WAL, index and raw mirror.
    files = {str(p.relative_to(root)): digest(p) for p in root.rglob("*") if p.is_file()}
    require("agent_search.db" in files and any(k.startswith("index/") for k in files),
            "archive or published index missing")
    encoded = json.dumps(files, sort_keys=True).encode()
    return {"files": len(files), "sha256": hashlib.sha256(encoded).hexdigest()}


def now():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds")


class CheckFailed(Exception):
    """Only fixed, payload-free messages are allowed in the receipt."""


def require(condition, reason):
    if not condition:
        raise CheckFailed(reason)


def parse(payload):
    def unique(fields):
        obj = dict(fields)
        require(len(obj) == len(fields), "ambiguous JSON response")
        return obj

    try:
        return json.loads(payload, object_pairs_hook=unique)
    except (UnicodeError, ValueError, RecursionError):
        raise CheckFailed("invalid JSON response") from None


def run(binary, home, env, args, frames=()):
    wire = b"".join(json.dumps(f).encode() + b"\n" for f in frames)
    return subprocess.run([binary, *map(str, args)], cwd=home, env=env,
                          input=wire, capture_output=True, timeout=60, check=False)


def prepare(args, root, mode, marker):
    home = root / "home"
    src = home / ".claude/projects/-work-cass/legacy.jsonl"
    src.parent.mkdir(parents=True)
    data = root / "archive"
    env = dict(PATH="/usr/bin:/bin", LANG="C.UTF-8", HOME=str(home), TMPDIR=str(root),
               XDG_DATA_HOME=str(home / "share"), XDG_CONFIG_HOME=str(home / "config"),
               XDG_CACHE_HOME=str(home / "cache"), CASS_DATA_DIR=str(data),
               CLAUDE_CONFIG_DIR=str(home / ".claude"), CASS_AUTO_REFRESH="0",
               CASS_IGNORE_SOURCES_CONFIG="1", CODING_AGENT_SEARCH_NO_UPDATE_PROMPT="1")
    body = (f"{CONTROL}\nconfig:\n  password: |-\n    {marker}first\n\n"
            f"  token: >-\n    {marker}second\n  sibling: visible")
    if mode == "clean":
        body = f"{CONTROL}\nconfig:\n  note: |-\n    ordinary control\n  sibling: visible"
    if mode == "off":
        body += f"\nDB_PASSWORD={marker}third"
    expected = body
    if mode == "masked-header":
        # The published writer misclassified the first long YAML property
        # as the value, leaving a marker in place of the key and property.
        # Require that exact archive shape before checking the new reader.
        body = (body.replace("password: |-", "password: &credential |-")
                .replace("token: >-", "token: !privateTag >-"))
        expected = (expected.replace("password: |-", "[REDACTED] |-")
                    .replace("token: >-", "[REDACTED] >-"))
    with src.open("x", encoding="utf-8") as stream:
        for i, text in enumerate((f"DB_PARAMETER={BENIGN}", body)):
            role = ("user", "assistant")[i]
            record = dict(type=role, sessionId="legacy", cwd="/work/cass",
                          timestamp=f"2026-10-30T12:00:0{i}Z", message=dict(role=role, content=text))
            stream.write(json.dumps(record) + "\n")
    os.utime(src, (time.time() - 7200,) * 2)
    source_hash = digest(src)
    writer_env = dict(env, CASS_INDEX_REDACTION="off") if mode == "off" else env
    indexed = run(args.writer, home, writer_env, ["index", "--full", "--json"])
    require(indexed.returncode == 0 and
            parse(indexed.stdout)["indexing_stats"]["scan_had_errors"] is False,
            "historical index failed")
    found = run(args.writer, home, env, ["search", CONTROL, "--mode", "lexical",
                                         "--no-maintenance", "--json"])
    require(found.returncode == 0, "historical lookup failed")
    hit, = parse(found.stdout)["hits"]
    require(hit["line_number"] == 2 and hit["source_id"] == "local"
            and hit["source_path"] == str(src), "incorrect historical identity")
    coords = {k: hit[k] for k in ("source_id", "source_path", "conversation_id")}
    service = ["serve", "--data-dir", data, "--db", data / "agent_search.db"]
    original = run(args.writer, home, env, [*service, "--transcript", json.dumps(coords)])
    require(original.returncode == 0, "historical transcript failed")
    first, second = parse(original.stdout)["result"]["messages"]
    require(BENIGN in first["content"] and second["content"] == expected
            and compare_digest(digest(src), source_hash), "writer did not retain the expected evidence")
    return Fixture(home, src, env, coords, service, source_hash, expected, archive_image(data))


def wire_requests(mcp, coords):
    if mcp:
        yield dict(jsonrpc="2.0", id=0, method="initialize",
                   params=dict(protocolVersion="2025-11-25", capabilities={},
                               clientInfo=dict(name="privacy-check", version="1")))
        yield dict(jsonrpc="2.0", method="notifications/initialized")
    good = dict(coords, message_index=1)
    guarded = dict(coords, message_index=2)
    for i, (op, args) in enumerate((("view", guarded), ("view_batch", dict(views=[good, guarded])),
                                    ("transcript", coords), ("view", good)), 1):
        if mcp:
            yield dict(jsonrpc="2.0", id=i, method="tools/call",
                       params=dict(name="cass_" + op, arguments=args))
        else:
            yield dict(id=i, op=op, **args)


def verify_wire(payload, mcp, clean, body):
    replies = [parse(line) for line in payload.splitlines()]
    if mcp:
        init = replies.pop(0)
        require(init["id"] == 0 and init["result"]["protocolVersion"] == "2025-11-25",
                "MCP handshake mismatch")
    require([item["id"] for item in replies] == [1, 2, 3, 4], "response IDs or count")
    for reply in replies:
        if mcp:
            envelope = reply["result"]
            value = envelope["structuredContent"]
            require(value == parse(envelope["content"][0]["text"]), "MCP copies differ")
            ok = not envelope.get("isError", False)
        else:
            ok = reply["ok"]
            value = reply["result"] if ok else reply
        if reply["id"] == 4:
            require(ok and value["messages"][0]["content"] == "DB_PARAMETER=" + BENIGN,
                    "following safe request did not recover")
        elif clean:
            require(ok, "benign canonical request refused")
            if reply["id"] == 2:
                value = value["windows"][1]
            message = value["messages"][-1]
            require(message["message_index"] == 2 and message["content"] == body,
                    "benign canonical body or identity changed")
        else:
            require(not ok and value["error"]["kind"] == "canonical_protected_content"
                    and "result" not in value and BENIGN not in json.dumps(value),
                    "missing exact refusal or partial response")


def exercise(reader, fixture, phase, surface, marker, observations, clean):
    home, src, env, coords, service, source_hash, body, archive = fixture
    root = home.parent
    target = root / (phase + "-" + surface)
    lookup = [src, "--source", "local", "--conversation-id", coords["conversation_id"],
              "--message-index", 2, "-C", 0, "--json"]
    commands = {
        "search": ["search", CONTROL, "--mode", "lexical", "--no-maintenance", "--json"],
        "view": ["view", *lookup],
        "expand": ["expand", *lookup],
        "pack": ["pack", CONTROL, "--max-evidence", 1, "--json"],
        "pages": ["pages", "--scan-secrets", "--json"],
        "stdio": [*service, "--stdio"],
        "mcp": [*service, "--stdio", "--mcp"],
        "once": [*service, "--transcript", json.dumps(coords)],
    }
    exports = surface in ("json", "messages", "html", "html-messages")
    if exports:
        if surface.startswith("html"):
            target.mkdir()
            command = ["export-html", src, "--source", "local", "--output-dir", target, "--json"]
        else:
            command = ["export", src, "--source", "local", "--format", "json", "--output", target]
        if surface.endswith("messages"):
            command.append("--messages-only")
    else:
        command = commands[surface]
    wire = surface in ("stdio", "mcp")
    frames = wire_requests(surface == "mcp", coords) if wire else ()
    p = run(reader, home, env, command, frames)
    observations["exit"] = p.returncode
    captured = [p.stdout, p.stderr]
    if exports and p.returncode == 0:
        if surface.startswith("html"):
            target, = target.glob("*.html")
        captured.append(target.read_bytes())
    # Include diagnostics, files, and the decoded contents of JSON frames.
    decoded = []
    for buf in captured:
        try:
            decoded.append(json.dumps(json.loads(buf)))
        except (UnicodeError, ValueError):
            for line in buf.splitlines():
                if line.startswith(b"{"):
                    try:
                        decoded.append(json.dumps(json.loads(line)))
                    except (UnicodeError, ValueError):
                        pass
    observations["exposed"] = any(marker.encode() in b for b in captured) or any(
        marker in s for s in decoded)
    observations["benign_seen"] = any(BENIGN.encode() in b for b in captured)
    observations["archive_unchanged"] = archive_image(root / "archive") == archive
    require(compare_digest(digest(src if phase == "present" else root / "preserved"), source_hash),
            "fixture changed")
    require(observations["archive_unchanged"], "archive changed during inspection")
    require(not observations["exposed"], "protected marker in output")
    if surface == "once":
        if clean:
            require(p.returncode == 0 and not p.stderr, "benign one-shot failed")
            page = parse(p.stdout)["result"]
            require(page["end_of_conversation"] and page["count"] == 2
                    and page["messages"][1]["content"] == body, "incorrect benign page")
            return
        require(p.returncode == 1 and not p.stdout, "expected unsuccessful one-shot")
        reply = parse(p.stderr)
        require(reply["id"] == 1 and reply["ok"] is False and "result" not in reply
                and reply["error"]["kind"] == "canonical_protected_content",
                "missing typed one-shot refusal")
        return
    require(p.returncode == 0, "reader failed")
    if wire:
        verify_wire(p.stdout, surface == "mcp", clean, body)
    elif exports:
        raw = captured[-1]
        if surface.startswith("html"):
            parse(p.stdout)
            require(b"<html" in raw.lower(), "missing HTML document")
        else:
            require(len(parse(raw)) == 2, "generic export message count")
        require(CONTROL.encode() in raw and BENIGN.encode() in raw, "empty or incomplete export")
    elif surface == "pages":
        report = parse(p.stdout)
        findings = report["findings"]
        require(report["summary"]["total"] == len(findings)
                and not report["summary"]["truncated"], "incomplete scan")
        observations["yaml_findings"] = sum(f["kind"] == "sensitive_yaml_field" for f in findings)
        if clean:
            require(observations["yaml_findings"] == 0, "benign YAML rejected")
        else:
            require(observations["yaml_findings"] >= 2, "YAML findings missing")
    else:
        reply = parse(p.stdout)
        if surface == "pack":
            records = reply["evidence"]
        elif surface == "search":
            records = reply["hits"]
            require(len(records) == 1 and records[0]["line_number"] == 2
                    and all(records[0][k] == v for k, v in coords.items()), "wrong search hit")
        else:
            records = reply["lines"] if surface == "view" else reply
            require(len(records) == 1 and records[0]["message_index"] == 2
                    and records[0]["conversation_id"] == coords["conversation_id"]
                    and records[0]["content_source"] == "archive", "wrong archive target")
        require(CONTROL in json.dumps(records), "expected evidence missing")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--writer", required=True, type=Path)
    parser.add_argument("--reader", required=True, type=Path)
    parser.add_argument("--reader-sha256", required=True)
    parser.add_argument("--scratch-root", required=True, type=Path)
    args = parser.parse_args()
    args.writer = args.writer.resolve(strict=True)
    args.reader = args.reader.resolve(strict=True)
    if not binaries_match(args):
        parser.error("binary digest mismatch")
    if not os.environ.get("DSR_RUN_ID"):
        parser.error("run as a DSR quality check")
    os.umask(0o077)
    root = Path(tempfile.mkdtemp(dir=args.scratch_root.resolve(strict=True)))
    run_id = "legacy-privacy-" + uuid.uuid4().hex
    report = REPO / "test-results/e2e/runs" / run_id
    report.mkdir(parents=True)
    # Keep entropy and line lengths reproducible. Different high-entropy
    # neighbours change which excerpts a historical scanner returns.
    marker = "SyntheticIrisLegacy724"
    start = time.monotonic()
    modes = ("clean", "default", "off", "masked-header")
    phases = ("present", "absent")
    cases = [f"{mode}-{phase}-{surface}" for mode in modes
             for phase in phases for surface in SURFACES]
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO,
                                       text=True, timeout=10).strip()
    manifest = dict(run_id=run_id, started_at=now(), worker=platform.node(), revision=revision,
                    dsr_run_id=os.environ["DSR_RUN_ID"], runner_sha256=digest(Path(__file__)),
                    lock_sha256=digest(REPO / "Cargo.lock"),
                    toolchain_sha256=digest(REPO / "rust-toolchain.toml"),
                    writer_sha256=WRITER, reader_sha256=args.reader_sha256,
                    release_control=WRITER == args.reader_sha256, fixtures={}, expected=cases)
    events = report / "events.jsonl"
    passed = 0
    with events.open("x", encoding="utf-8") as log:
        def event(kind, **fields):
            row = dict(ts=now(), run_id=run_id, runner="python", event=kind, **fields)
            print(json.dumps(row), file=log, flush=True)

        event("run_start", env=dict(host=platform.node(), git_sha=revision))
        for mode in modes:
            work = root / mode
            fixture = prepare(args, work, mode, marker)
            manifest["fixtures"][mode] = dict(source_sha256=fixture.source_hash, archive=fixture.archive)
            for phase in phases:
                if phase == "absent":
                    # Preserve our synthetic source outside connector discovery.
                    subprocess.run(["mv", "--no-clobber", fixture.source, work / "preserved"],
                                   check=True, timeout=10)
                    require(not fixture.source.exists(), "source still present")
                for surface in SURFACES:
                    test = dict(name=f"{mode}-{phase}-{surface}", suite="legacy-privacy")
                    clean = mode == "clean"
                    event("test_start", test=test, expected_exit=int(surface == "once" and not clean))
                    began = time.monotonic()
                    observed = {}
                    try:
                        exercise(args.reader, fixture, phase, surface, marker, observed, clean)
                    except CheckFailed as exc:
                        reason = str(exc)
                    except (OSError, KeyError, IndexError, TypeError, ValueError, subprocess.SubprocessError) as exc:
                        # Command text, exception strings and file names may contain private data.
                        reason = type(exc).__name__
                    else:
                        passed += 1
                        reason = None
                    event("test_end", test=test, status="failed" if reason else "passed",
                          duration_ms=round((time.monotonic() - began) * 1000),
                          failure_reason=reason, **observed)
        summary = dict(total=len(cases), passed=passed, failed=len(cases) - passed,
                       skipped=0, duration_ms=round((time.monotonic() - start) * 1000))
        event("run_end", summary=summary)
    require(binaries_match(args), "binary changed during run")
    with (report / "manifest.json").open("x", encoding="utf-8") as stream:
        print(json.dumps(manifest), file=stream)
    success = passed == len(cases) and not manifest["release_control"]
    with (report / "complete.json").open("x", encoding="utf-8") as stream:
        print(json.dumps(dict(run_id=run_id, ended_at=now(), summary=summary, success=success,
                              manifest_sha256=digest(report / "manifest.json"),
                              events_sha256=digest(events))), file=stream)
    print(run_id, summary)
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
