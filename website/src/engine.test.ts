/**
 * The live engine (website/wasm/pkg/engine.wasm: cass's own source files and the engines cass links,
 * compiled to WebAssembly) run end to end on the sample home the site's screenshots come from:
 * the connectors parse each agent's real on-disk format, cass's indexer path redacts and indexes
 * the result, and searches in every mode return the conversations a person would expect.
 */
import { beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative, resolve } from "node:path";
import { SAMPLE_AGENTS, SAMPLE_CODEX_SESSIONS, SAMPLE_SESSIONS, writeSampleHome } from "../capture/sample-home";
import { loadEngine, type Engine, type IndexReport, type ParseReply } from "../wasm/engine";
import { redact as portRedact, sampleTranscript } from "./figures/redact-logic";
import { storedHtml } from "./figures/redact-view";

const web = resolve(import.meta.dir, "..");
const repo = resolve(web, "..");
let engine: Engine;
let parsed: ParseReply;
let indexed: IndexReport;
const timings: Record<string, number> = {};

/** The sample home, written to one fixed scratch directory (overwritten each run) and read back. */
function sampleFiles() {
  const home = join(tmpdir(), "cass-web-engine-sample-home");
  mkdirSync(home, { recursive: true });
  const since = Date.now() - 1000;
  writeSampleHome(home);
  const files: { path: string; text: string }[] = [];
  const walk = (dir: string) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory()) walk(path);
      // Only this run's files: an earlier version of the sample may have left others behind. By ctime, which
      // writing or re-dating a file sets to now, since the sample backdates the Aider history's mtime.
      else if (statSync(path).ctimeMs >= since) files.push({ path: relative(home, path), text: readFileSync(path, "utf8") });
    }
  };
  walk(home);
  return files;
}

beforeAll(async () => {
  let started = performance.now();
  engine = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
  timings.load = performance.now() - started;
  const files = sampleFiles();
  started = performance.now();
  parsed = engine.parse(files);
  timings.parse = performance.now() - started;
  started = performance.now();
  indexed = engine.index(parsed.conversations);
  timings.index = performance.now() - started;
  timings.indexInside = indexed.ms.total;
});

describe("the module", () => {
  test("is built from the revisions it reports, and from cass's own files", () => {
    const about = engine.about();
    const cargo = readFileSync(join(repo, "Cargo.toml"), "utf8");
    const bridge = readFileSync(join(web, "wasm/Cargo.toml"), "utf8");
    // cass's pins: franken-agent-detection is built at it; frankensearch is reported beside the
    // revision actually built (website/wasm/Cargo.toml says why they differ).
    expect(cargo).toContain(`rev = "${about.franken_agent_detection.rev}"`);
    expect(cargo).toContain(`rev = "${about.frankensearch.cass_pins}"`);
    expect(bridge).toContain(`rev = "${about.frankensearch.rev}"`);
    expect(bridge).toContain(`rev = "${about.franken_agent_detection.rev}"`);
    for (const file of about.cass_sources) expect(statSync(join(repo, file)).isFile()).toBe(true);
    expect(about.embedder).toEqual({ id: "fnv1a-384", dimension: 384 });
    expect(about.redaction.patterns).toBe(16);
    expect(about.redaction.fingerprint).toMatch(/^redact-v[78]:[0-9a-f]{64}$/);
    expect(about.target).toBe("wasm32-wasip1");
  });

  test("imports nothing but WASI", () => {
    const module = new WebAssembly.Module(readFileSync(join(web, "wasm/pkg/engine.wasm")));
    expect(new Set(WebAssembly.Module.imports(module).map((i) => i.module))).toEqual(new Set(["wasi_snapshot_preview1"]));
  });
});

describe("connectors", () => {
  test("find every sample session in its agent's own format, except Codex's and OpenCode's", () => {
    // Codex: the rollouts are there, but franken-agent-detection's Codex reader duplicates its file handle
    // (codex/reader.rs: File::try_clone), which WASI preview 1 cannot do.
    // OpenCode: FAD compiles its OpenCode connector only with the `opencode` feature, which links
    // FrankenSQLite for OpenCode's v1.2+ database. That build reads these sessions, but it quadruples
    // engine.wasm, so the page's module leaves the feature off (website/wasm/Cargo.toml).
    const absent = ["codex", "opencode"];
    const agents = new Map<string, number>();
    for (const c of parsed.conversations) agents.set(c.agent, (agents.get(c.agent) ?? 0) + 1);
    expect(Object.fromEntries(agents)).toEqual(Object.fromEntries(Object.entries(SAMPLE_AGENTS).filter(([slug]) => !absent.includes(slug))));
    expect(parsed.conversations.length).toBe(SAMPLE_SESSIONS - SAMPLE_CODEX_SESSIONS - SAMPLE_AGENTS.opencode!);
    expect(parsed.connectors.find((c) => c.slug === "codex")?.error).toContain("duplicate opened Codex rollout handle");
    expect(parsed.connectors.some((c) => c.slug === "opencode")).toBe(false);
  });

  test("keep roles, timestamps and workspaces", () => {
    for (const c of parsed.conversations) {
      expect(c.messages.length).toBeGreaterThan(0);
      expect(c.messages.some((m) => m.role === "user")).toBe(true);
    }
    const claude = parsed.conversations.find((c) => c.messages.some((m) => m.text.includes("SKIP LOCKED")))!;
    expect(claude.agent).toBe("claude_code");
    expect(claude.workspace).toBe("/Users/me/src/billing-api");
    expect(claude.started_at).toBe(Date.parse("2026-11-15T13:30:05.000Z"));
    expect(parsed.conversations.find((c) => c.agent === "aider")!.workspace).toBe("~");
  });

  test("index every message the connectors produced", () => {
    const messages = parsed.conversations.reduce((n, c) => n + c.messages.length, 0);
    expect(indexed.conversations).toBe(parsed.conversations.length);
    expect(indexed.messages).toBe(messages);
    expect(indexed.lexical_docs + indexed.skipped_noise).toBe(messages);
    expect(indexed.passages).toBeGreaterThan(0);
  });
});

describe("search", () => {
  test("lexical: BM25 over cass's schema finds the exact phrase, highlighted", () => {
    const r = engine.search({ q: "SKIP LOCKED", mode: "lexical", limit: 5 });
    timings.lexical = r.ms.total!;
    const h = r.hits[0]!;
    expect(h.workspace).toBe("/Users/me/src/billing-api");
    expect(h.snippet).toContain("SKIP LOCKED");
    const marked = h.highlights.map(([s, e]) => h.snippet.slice(s, e).toLowerCase()).join(" ");
    expect(marked).toContain("skip");
    expect(marked).toContain("locked");
    expect(h.lexical).toEqual({ rank: 0, score: h.score });
    expect(h.semantic).toBeNull();
    expect(r.wildcard_fallback).toBe(false);
  });

  test("lexical: a sparse result retries every word as *word*", () => {
    // "ocked" is no word's prefix, so the plain query finds nothing and the retry finds "LOCKED".
    const r = engine.search({ q: "ocked", mode: "lexical", limit: 5 });
    expect(r.wildcard_fallback).toBe(true);
    expect(r.lexical_query).toBe("*ocked*");
    expect(r.hits.length).toBeGreaterThan(0);
    for (const h of r.hits) expect(h.match_type).toBe("implicit_wildcard");
    // A prefix already matches ("unlo" finds "force-unlock"), and a retry that finds no more is dropped.
    const prefix = engine.search({ q: "unlo", mode: "lexical", limit: 5 });
    expect(prefix.hits.length).toBeGreaterThan(0);
    expect(prefix.wildcard_fallback).toBe(false);
  });

  test("semantic: the hash embedder ranks by shared words, not exact phrases", () => {
    const r = engine.search({ q: "same invoice charged twice by two workers", mode: "semantic", limit: 5 });
    timings.semantic = r.ms.total!;
    expect(r.class).toBe("NaturalLanguage");
    expect(r.hits[0]!.workspace).toBe("/Users/me/src/billing-api");
    for (const h of r.hits) expect(h.lexical).toBeNull();
    const scores = r.hits.map((h) => h.score);
    expect([...scores].sort((a, b) => b - a)).toEqual(scores);
  });

  test("hybrid: reciprocal rank fusion (k = 60) across agents", () => {
    const r = engine.search({ q: "token refresh", mode: "hybrid", limit: 10 });
    timings.hybrid = r.ms.total!;
    expect(r.class).toBe("ShortKeyword");
    // ShortKeyword asks each leg for 4x the page; the lexical budget is capped at the index size.
    expect(r.budgets).toEqual({ lexical: Math.min(40, indexed.lexical_docs), semantic: 40 });
    expect(new Set(r.hits.map((h) => h.agent)).size).toBeGreaterThanOrEqual(3);
    for (const h of r.hits) {
      const rrf = (h.lexical ? 1 / (60 + h.lexical.rank + 1) : 0) + (h.semantic ? 1 / (60 + h.semantic.rank + 1) : 0);
      expect(h.score).toBeCloseTo(rrf, 9);
    }
    expect(r.hits.some((h) => h.lexical && h.semantic)).toBe(true);
  });

  test("filters: an agent filter applies to both legs", () => {
    const r = engine.search({ q: "token refresh", mode: "hybrid", limit: 10, agents: ["gemini"] });
    expect(r.hits.length).toBeGreaterThan(0);
    for (const h of r.hits) expect(h.agent).toBe("gemini");
    expect(r.hits.some((h) => h.lexical) && r.hits.some((h) => h.semantic)).toBe(true);
    // Snippets are the message's own text (Quill escapes them for HTML; the bridge undoes it).
    expect(r.hits.some((h) => h.snippet.includes("isn't"))).toBe(true);
    for (const h of r.hits) expect(h.snippet).not.toContain("&#x27;");
  });
});

describe("redaction", () => {
  // Assembled at run time so no credential-shaped string sits in the repository.
  const j = (...p: string[]) => p.join("");
  const secrets = {
    aws: j("AKIA", "IOSFODNN7", "EXAMPLE"),
    github: j("gh", "p_", "AbCd1234".repeat(5).slice(0, 36)),
    db: j("postgres", "://deploy:", "hunter2", "@db.internal:5432/app"),
    bearer: j("Bearer ", "abc123def456", "ghi789"),
  };
  const text = [
    `export AWS_ACCESS_KEY_ID=${secrets.aws}`,
    `CI uses ${secrets.github} to push`,
    `DATABASE_URL=${secrets.db}`,
    `curl -H 'Authorization: ${secrets.bearer}' https://api.example.com`,
  ].join("\n");

  test("removes each secret and names the patterns that caught it", () => {
    const r = engine.redact(text);
    timings.redact = r.ms;
    expect(r.changed).toBe(true);
    for (const s of Object.values(secrets)) expect(r.text).not.toContain(s.slice(4));
    const by = (needle: string) => r.spans.find((s) => s.text.includes(needle))!.patterns;
    expect(by(secrets.aws)).toContain("aws_access_key");
    expect(by(secrets.github)).toContain("github_token");
    expect(by("hunter2")).toContain("database_url");
    expect(by("abc123def456")).toContain("bearer_token");
    for (const s of r.spans) {
      expect(text.slice(s.start, s.end)).toBe(s.text);
      expect(r.plain_text.slice(...s.output)).toBe("[REDACTED]");
    }
  });

  test("uses cass's pattern list, in cass's order", () => {
    expect(engine.redact("nothing secret here").fingerprint_matches).toBe(true);
    expect(engine.redact("nothing secret here").changed).toBe(false);
  });

  test("YAML spans preserve siblings, UTF-16 coordinates and overlapping evidence", () => {
    const body = `${secrets.github}\r\n  opaquevalue`;
    const input = `note: 🍐\r\npassword: |2-\r\n  ${body}\r\npublic: visible`;
    const r = engine.redact(input);
    expect(r.fingerprint).toBe(engine.about().redaction.fingerprint);
    expect(r.text).toBe(input.replace(body, "[REDACTED]"));
    expect(r.spans).toHaveLength(1);
    const span = r.spans[0]!;
    expect(input.slice(span.start, span.end)).toBe(body);
    expect(r.plain_text.slice(...span.output)).toBe("[REDACTED]");
    expect(span.patterns).toContain("yaml_block_scalar");
    expect(span.patterns).toContain("github_token");
    expect(engine.redact(r.text).changed).toBe(false);
    const html = storedHtml(r);
    expect(html).not.toContain(secrets.github);
    expect(html).not.toContain("opaquevalue");
    expect(html).toContain("public: visible");
    expect(html).toBe(storedHtml(engine.redact(input.replace("opaquevalue", "another"))));
  });

  test("index and snippets exclude multiline credentials while sibling values stay searchable", async () => {
    const isolated = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
    const plantedTerm = "syntheticcobaltavocado";
    const visible = "neighborhoodpigeon";
    const inputs = [
      `password: |-\n  ${plantedTerm}\npublic: ${visible}`,
      `secrets:\n  - "api_key": >-\n      ${plantedTerm}\n      continuationhere\n    title: ${visible}`,
      `DB_PASSWORD=${plantedTerm}\npublic: ${visible}`,
      `caption: |\n  ordinarytext\npublic: ${visible}`,
    ];
    const report = isolated.index(inputs.map((text, i) => ({
      agent: "codex", source_path: `/synthetic/${i}`, messages: [{ role: "user", text }],
    })));
    expect(report.messages).toBe(4);
    expect(report.redacted_fields).toBe(3);
    const lookup = (q: string) => isolated.search({ q, mode: "lexical", limit: 8 }).hits;
    expect(lookup(plantedTerm)).toHaveLength(0);
    expect(lookup("continuationhere")).toHaveLength(0);
    expect(lookup("ordinarytext")).toHaveLength(1);
    const controls = lookup(visible);
    expect(controls).toHaveLength(4);
    expect(JSON.stringify(controls)).not.toContain(plantedTerm);
    expect(JSON.stringify(controls)).not.toContain("continuationhere");
  });

  test("agrees with the redaction figure's TypeScript port on its sample transcript", () => {
    const transcript = sampleTranscript();
    expect(engine.redact(transcript).text).toBe(portRedact(transcript));
  });

  test("redacts JSON fields by name, as cass's indexer does", () => {
    const r = engine.redact(JSON.stringify({ user: "me", password: "correct horse" }));
    expect(r.structured).toBe(true);
    expect(r.text).not.toContain("correct horse");
  });
});

describe("ranking modes", () => {
  const now = Date.parse("2026-12-06T00:00:00Z") / 1000;
  const day = 86_400;
  const hits = [
    { id: "strong-old", score: 9, created_at: now - 60 * day, match_type: "exact" as const },
    { id: "weak-new", score: 6, created_at: now - 1 * day, match_type: "exact" as const },
    { id: "fallback", score: 9.5, created_at: now - 2 * day, match_type: "implicit_wildcard" as const },
  ];
  const order = (mode: Parameters<Engine["rank"]>[0]["mode"]) => engine.rank({ mode, now, hits }).hits.map((h) => h.id);

  test("modes disagree where relevance and recency disagree", () => {
    expect(order("relevance_heavy")[0]).toBe("fallback");
    expect(order("recent_heavy")[0]).toBe("fallback");
    expect(order("recent_heavy").indexOf("weak-new")).toBeLessThan(order("recent_heavy").indexOf("strong-old"));
    expect(order("match_quality_heavy").at(-1)).toBe("fallback");
    expect(order("date_newest")).toEqual(["weak-new", "fallback", "strong-old"]);
    expect(order("date_oldest")).toEqual(["strong-old", "fallback", "weak-new"]);
  });

  test("recency halves every 14 days", () => {
    const r = engine.rank({ mode: "balanced", now, hits: [{ score: 1, created_at: now - 14 * day }] });
    expect(r.hits[0]!.recency).toBeCloseTo(0.5, 12);
    expect(r.weights).toEqual({ relevance: 0.5, recency: 0.5 });
  });
});

test("timings (ms)", () => {
  const queries = ["token refresh", "stale lock after sleep", "SKIP LOCKED", "why does the cron run twice", "lockfile"];
  for (const mode of ["lexical", "semantic", "hybrid"] as const) {
    const started = performance.now();
    for (let i = 0; i < 20; i++) for (const q of queries) engine.search({ q, mode, limit: 10 });
    timings[`${mode}Avg`] = (performance.now() - started) / (20 * queries.length);
  }
  console.log("engine timings (ms):", Object.fromEntries(Object.entries(timings).map(([k, v]) => [k, Math.round(v * 100) / 100])));
  expect(timings.index).toBeGreaterThan(0);
});
