/**
 * The live demos' first answers are rendered into the page at build time (figures/live-prerender.ts) and
 * the browser's engine takes over from them. These tests check that the page carries exactly what a freshly
 * loaded engine answers, so the takeover changes nothing, and that every example still shows what its label
 * says on the archive the build used.
 */
import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { loadEngine, type ConversationIn, type Engine } from "../../wasm/engine";
import { home } from "../home";
import { day, GRAMMAR, grammarPresets, HERO, heroPresets, hitsHtml, marked, place, readoutHtml, signature } from "./live-data";
import { live } from "./live-prerender";

const web = resolve(import.meta.dir, "../..");
let fresh: Engine;

beforeAll(async () => {
  // The browser's path: the async loader, and the corpus file the page fetches.
  fresh = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
  fresh.index(JSON.parse(live.corpus.json) as ConversationIn[]);
});

describe("pre-rendered first answers", () => {
  for (const [name, state] of [
    ["hero", HERO],
    ["query language", GRAMMAR],
  ] as const) {
    test(`${name}: the page holds what a fresh engine answers`, () => {
      const first = name === "hero" ? live.hero : live.grammar;
      const reply = fresh.search(state);
      expect(reply.hits.length).toBeGreaterThan(0);
      expect(hitsHtml(reply)).toBe(first.html);
      expect(signature(hitsHtml(reply))).toBe(first.sig);
      expect(readoutHtml(reply)).toBe(readoutHtml(first.reply));
    });
  }

  test("the home page carries both answers, with their signatures", () => {
    const page = home((slug) => `/docs/#${slug}`);
    expect(page).toContain(`data-sig="${live.hero.sig}"`);
    expect(page).toContain(`data-hits>${live.hero.html}</ol>`);
    expect(page).toContain(`data-sig="${live.grammar.sig}"`);
    expect(page).toContain(`data-hits>${live.grammar.html}</ol>`);
    // The engine badge names cass's own files, from the module itself.
    for (const file of live.about.cass_sources) expect(page).toContain(file.replace(/^src\//, ""));
  });

  test("the corpus the page fetches is the one the build indexed", () => {
    const conversations = JSON.parse(live.corpus.json) as ConversationIn[];
    expect(conversations.length).toBe(live.corpus.conversations);
    expect(conversations.reduce((n, c) => n + c.messages.length, 0)).toBe(live.indexed.messages);
    expect(live.corpus.agents.length).toBeGreaterThanOrEqual(4);
  });
});

describe("the hero's examples show what they say", () => {
  const preset = (label: string) => heroPresets.find((p) => p.label === label)!.q;

  test("Across agents: one query, answers from several agents, found by both legs", () => {
    const r = live.search({ q: preset("Across agents"), mode: "hybrid", limit: HERO.limit });
    expect(new Set(r.hits.map((h) => h.agent)).size).toBeGreaterThanOrEqual(3);
    expect(r.hits.some((h) => h.lexical && h.semantic)).toBe(true);
  });

  test("In other words: keywords find nothing, hybrid finds it by meaning", () => {
    const q = preset("In other words");
    expect(live.search({ q, mode: "lexical", limit: HERO.limit }).hits).toHaveLength(0);
    const r = live.search({ q, mode: "hybrid", limit: HERO.limit });
    expect(r.hits.length).toBeGreaterThan(0);
    expect(r.hits[0]!.lexical).toBeNull();
    expect(r.hits[0]!.semantic?.rank).toBe(0);
  });

  test("An exact error: the phrase is the top lexical hit, highlighted", () => {
    const q = preset("An exact error");
    const phrase = q.replaceAll('"', "").toLowerCase();
    for (const mode of ["lexical", "hybrid"] as const) {
      const top = live.search({ q, mode, limit: HERO.limit }).hits[0]!;
      expect(top.snippet.toLowerCase()).toContain(phrase);
      expect(top.highlights.length).toBeGreaterThan(0);
    }
  });

  test("Half a word: too few hits, so cass retries it as *word*", () => {
    const q = preset("Half a word");
    const r = live.search({ q, mode: "lexical", limit: HERO.limit });
    expect(r.wildcard_fallback).toBe(true);
    expect(r.lexical_query).toBe(`*${q}*`);
    expect(r.hits.length).toBeGreaterThan(0);
  });
});

describe("the query-language examples", () => {
  const run = (q: string) => live.search({ q, mode: "lexical", limit: GRAMMAR.limit });
  test("every example finds something", () => {
    for (const p of grammarPresets) expect(run(p.q).hits.length).toBeGreaterThan(0);
  });
  test("each shows its part of the grammar", () => {
    expect(run("refres*").hits[0]!.match_type).toBe("prefix");
    expect(run("*lock*").hits[0]!.match_type).toBe("substring");
    expect(run("ocked").lexical_query).toBe("*ocked*");
    for (const h of run("lock NOT terraform").hits) expect(`${h.title} ${h.snippet}`.toLowerCase()).not.toContain("terraform");
    // Every hit has "lock" and one of the grouped words, in its text or its session's title.
    for (const h of run(GRAMMAR.q).hits) {
      const text = `${h.title} ${h.snippet}`.toLowerCase();
      expect(text).toContain("lock");
      expect(text).toMatch(/sync|stale/);
    }
  });
});

describe("markup helpers", () => {
  test("highlights become marks, and the text stays text", () => {
    expect(marked("a <b> & lock", [[8, 12]])).toBe("a &lt;b&gt; &amp; <mark>lock</mark>");
    expect(marked("lock lock", [[5, 9], [0, 4]])).toBe("<mark>lock</mark> <mark>lock</mark>");
  });
  test("days print the same everywhere (UTC), from seconds or milliseconds", () => {
    expect(day(Date.parse("2026-12-02T23:30:00Z"))).toBe("Dec 2");
    expect(day(Date.parse("2026-12-02T23:30:00Z") / 1000)).toBe("Dec 2");
    expect(day(null)).toBe("");
  });
  test("the home directory prints as ~", () => {
    expect(place("/Users/me/src/billing-api")).toBe("~/src/billing-api");
    expect(place("/home/me")).toBe("~");
    expect(place("~/.gemini/tmp/4e8c2d55")).toBe("~/.gemini/tmp/4e8c2d55");
  });
});
