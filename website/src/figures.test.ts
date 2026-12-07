/**
 * The arithmetic behind the figures, checked against the behavior the cass
 * README and source describe, so a demo cannot quietly drift from the tool.
 */
import { describe, expect, test } from "bun:test";
import { PLANTED_SECRETS, SAMPLE_AGENTS, SAMPLE_SESSIONS } from "../capture/sample-home";
import { captured } from "./captured";
import demoCorpus from "./demo-corpus.json";
import { corrections } from "./figures/forgive-rules";
import { apply, rewrite } from "./figures/mapping-logic";
import { plan } from "./figures/pack-data";
import { find, PATTERNS, redact, sampleTranscript } from "./figures/redact-logic";

describe("path mappings (PathMapping::apply)", () => {
  test("exact path", () => expect(apply({ from: "/a/b", to: "/x" }, "/a/b")).toBe("/x"));
  test("prefix must end on a separator", () => expect(apply({ from: "/a", to: "/x" }, "/ab")).toBeNull());
  test("one separator at the splice", () => {
    expect(apply({ from: "/a/", to: "/x/" }, "/a/c")).toBe("/x/c");
    expect(apply({ from: "/a", to: "/x/" }, "/a/c")).toBe("/x/c");
    expect(apply({ from: "/a/", to: "/x" }, "/a/c")).toBe("/x/c");
  });
  test("a Windows prefix keeps its backslash", () => expect(apply({ from: "C:\\work\\", to: "D:\\w" }, "C:\\work\\a.rs")).toBe("D:\\w\\a.rs"));
  test("the longest prefix wins, filtered by agent", () => {
    const m = [
      { from: "/home/dev", to: "/Users/me" },
      { from: "/home/dev/legacy", to: "/Archive", agents: ["codex"] },
    ];
    expect(rewrite(m, "/home/dev/legacy/x", "codex").path).toBe("/Archive/x");
    expect(rewrite(m, "/home/dev/legacy/x", "claude_code").path).toBe("/Users/me/legacy/x");
    expect(rewrite(m, "/home/dev/legacy/x").path).toBe("/Archive/x");
  });
});

describe("secret redaction (redact_secrets.rs)", () => {
  const j = (...p: string[]) => p.join("");
  test("sixteen patterns, all compiling", () => expect(PATTERNS.length).toBe(16));
  test("credentials are replaced", () => {
    expect(redact(j("key ", "AKIA", "IOSFODNN7", "EXAMPLE", " end"))).toBe("key [REDACTED] end");
    expect(redact(j("postgres", "://u:p@host:5432/db"))).toBe("[REDACTED]");
    expect(redact("password = hunter2hunter2")).toBe("[REDACTED]");
  });
  test("ordinary text is untouched", () => {
    for (const s of ["token_count = 12", "the password field is required", "see https://example.com/docs"]) expect(redact(s)).toBe(s);
  });
  test("overlapping matches become one marker", () => {
    const spans = find(j("Authorization: Bearer ", "eyJ", "a.b", ".c"));
    expect(spans.length).toBe(1);
  });
  test("the sample transcript redacts every planted value", () => {
    const out = redact(sampleTranscript());
    expect(out).not.toContain("hunter2");
    expect(out).not.toContain(j("gh", "p_"));
    expect(out).not.toContain(j("sk-", "ant"));
  });
});

describe("captured output (capture/capture.ts)", () => {
  test("every recorded mistake printed a correction note and succeeded", () => {
    expect(corrections.length).toBeGreaterThan(0);
    for (const c of corrections) {
      expect(c.notes.length).toBeGreaterThan(0);
      expect(c.notes.every((n) => n.startsWith("note: auto-corrected:"))).toBe(true);
      expect(c.exit).toBe(0);
    }
  });
  test("the error step is a real missing-index envelope", () => {
    const e = JSON.parse(captured.replay.error.out) as { error: { kind: string; code: number } };
    expect(e.error.kind).toBe("missing-index");
    expect(captured.replay.error.exit).toBe(e.error.code);
  });
  test("the archive holds only the sample sessions", () => {
    expect(captured.archive.conversations).toBe(SAMPLE_SESSIONS);
    expect(captured.archive.agents).toEqual(SAMPLE_AGENTS);
  });
  test("the archive was healthy and searched in hybrid mode", () => {
    expect((JSON.parse(captured.replay.triage.out) as { status: string }).status).toBe("healthy");
    expect((JSON.parse(captured.replay.pack.out) as { realized: { search_mode: string; selected_evidence_count: number } }).realized).toMatchObject({ search_mode: "hybrid", selected_evidence_count: 3 });
    expect((JSON.parse(captured.exportHtml.out) as { privacy: { redaction_applied: boolean } }).privacy.redaction_applied).toBe(true);
  });
  test("the demo corpus is the archive cass stored, with the planted credentials redacted", () => {
    expect(demoCorpus.length).toBe(SAMPLE_SESSIONS);
    expect(demoCorpus.reduce((n, c) => n + c.messages.length, 0)).toBe(captured.archive.messages);
    const agents: Record<string, number> = {};
    for (const c of demoCorpus) agents[c.agent] = (agents[c.agent] ?? 0) + 1;
    expect(agents).toEqual(SAMPLE_AGENTS);
    for (const c of demoCorpus) expect(c.messages.every((m) => ["user", "assistant", "tool", "system"].includes(m.role))).toBe(true);
    const all = JSON.stringify(demoCorpus);
    for (const secret of Object.values(PLANTED_SECRETS)) expect(all).not.toContain(secret);
    expect(demoCorpus.filter((c) => c.messages.some((m) => m.text.includes("[REDACTED]"))).length).toBeGreaterThanOrEqual(6);
    expect(all).not.toMatch(/\/Users\/(?!me\/)[^/"]+/);
  });
  test("semantic mode without a model is a real exit-15 error", () => {
    const e = JSON.parse(captured.semanticError.out) as { error: { kind: string; code: number } };
    expect(e.error.kind).toBe("semantic-unavailable");
    expect(captured.semanticError.exit).toBe(15);
  });
  test("no captured text leaks a real home directory", () => {
    const all = JSON.stringify(captured);
    expect(all).not.toMatch(/\/Users\/(?!me\/)[^/"]+/);
    expect(all).not.toContain("/home/");
  });
});

describe("answer packs", () => {
  test("pack budget is never exceeded", () => {
    for (const budget of [1000, 2500, 4000, 8000]) expect(plan(budget, 6, null).used).toBeLessThanOrEqual(budget);
  });
  test("strict freshness drops old evidence", () =>
    expect(plan(8000, 6, 30).rows.some((r) => r.reason === "stale_under_strict_policy")).toBe(true));
});
