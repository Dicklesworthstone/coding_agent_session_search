/**
 * The search-modes figure runs cass's engine: the page carries the engine's answer for the first state, the K
 * slider reaches frankensearch's `rrf_fuse` through the module, and each example query still shows what its
 * label says on the archive the build used.
 */
import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { loadEngine, type ConversationIn, type Engine } from "../../wasm/engine";
import { home } from "../home";
import { FUSION, fusionHtml, fusionPresets, fusionReadout, fusionRequest, ROWS, signature } from "./fusion-view";
import { live } from "./live-prerender";

const web = resolve(import.meta.dir, "../..");
let fresh: Engine;

beforeAll(async () => {
  // The browser's path: the async loader, and the corpus file the page fetches.
  fresh = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
  fresh.index(JSON.parse(live.corpus.json) as ConversationIn[]);
});

const fuse = (q: string, k: number) => fresh.search(fusionRequest(q, k));
const order = (q: string, k: number) => fuse(q, k).hits.map((h) => h.message);

describe("pre-rendered first state", () => {
  test("the page holds exactly what a fresh engine answers", () => {
    const r = fuse(FUSION.q, FUSION.k);
    expect(r.hits.length).toBe(ROWS);
    expect(fusionHtml(r)).toBe(live.fusion.html);
    expect(signature(fusionHtml(r))).toBe(live.fusion.sig);
    expect(fusionReadout(r)).toBe(fusionReadout(live.fusion.reply));
  });

  test("the home page carries it, with its signature and cass's K", () => {
    const page = home((slug) => `/docs/#${slug}`);
    expect(page).toContain(`data-fx data-k="60" data-sig="${live.fusion.sig}"`);
    expect(page).toContain(`data-fx-grid data-show="hybrid">${live.fusion.html}</div>`);
  });
});

describe("K runs in the engine", () => {
  test("K = 60 is what cass uses when none is given", () => {
    const given = fuse(FUSION.q, 60);
    const unset = fresh.search({ q: FUSION.q, mode: "hybrid", limit: ROWS });
    expect(unset.k).toBe(60);
    expect(given.hits.map((h) => [h.message, h.score])).toEqual(unset.hits.map((h) => [h.message, h.score]));
  });

  test("each fused score is its two terms, each 1 / (K + rank) for the K asked", () => {
    for (const k of [0, 1, 7, 60, 120]) {
      const r = fuse(FUSION.q, k);
      expect(r.k).toBe(k);
      for (const h of r.hits) {
        const term = (leg: { rank: number } | null) => (leg ? 1 / (k + leg.rank + 1) : null);
        expect(h.rrf!.lexical === null ? null : h.rrf!.lexical).toEqual(h.lexical ? expect.closeTo(term(h.lexical)!, 12) : null);
        expect(h.rrf!.semantic === null ? null : h.rrf!.semantic).toEqual(h.semantic ? expect.closeTo(term(h.semantic)!, 12) : null);
        expect(h.score).toBeCloseTo((h.rrf!.lexical ?? 0) + (h.rrf!.semantic ?? 0), 12);
      }
      const scores = r.hits.map((h) => h.score);
      expect([...scores].sort((a, b) => b - a)).toEqual(scores);
    }
  });

  test("a small K lets one list's first hit outrank a hit both lists hold", () => {
    // At K = 60 a hit both lists hold beats the semantic list's own first hit; at K = 1 it no longer does.
    const k60 = fuse(FUSION.q, 60).hits;
    const k1 = fuse(FUSION.q, 1).hits;
    expect(order(FUSION.q, 1)).not.toEqual(order(FUSION.q, 60));
    const top = (hits: typeof k60) => hits.find((h) => h.semantic?.rank === 0 && !h.lexical)!;
    const agreed = (hits: typeof k60) => hits.find((h) => h.lexical && h.semantic && h.lexical.rank > 0 && h.semantic.rank > 0)!;
    expect(k60.indexOf(agreed(k60))).toBeLessThan(k60.indexOf(top(k60)));
    expect(k1.indexOf(top(k1))).toBeLessThan(k1.indexOf(agreed(k1)));
  });

  test("a K frankensearch cannot use is refused, not quietly replaced", () => {
    // (JSON has no NaN or infinity: those arrive as null, which means cass's default.)
    for (const k of [-1, -0.5]) expect(() => fresh.search({ ...fusionRequest(FUSION.q, 60), k })).toThrow("k must be a finite number");
  });

  test("the legs are each list's own ranking, as fusion received it", () => {
    const r = fuse(FUSION.q, 60);
    for (const leg of ["lexical", "semantic"] as const) {
      const hits = r.legs![leg];
      expect(hits.length).toBeGreaterThan(0);
      expect(hits.length).toBeLessThanOrEqual(ROWS);
      hits.forEach((h, i) => expect(h[leg]!.rank).toBe(i));
      const scores = hits.map((h) => h.score);
      expect([...scores].sort((a, b) => b - a)).toEqual(scores);
    }
    // The lexical leg ranks as lexical search does on its own.
    expect(r.legs!.lexical.map((h) => h.message)).toEqual(fresh.search({ q: FUSION.q, mode: "lexical", limit: ROWS }).hits.map((h) => h.message));
    // Without `legs`, or outside hybrid, there are none.
    expect(fresh.search({ q: FUSION.q, mode: "hybrid", limit: ROWS }).legs).toBeNull();
    expect(fresh.search({ q: FUSION.q, mode: "lexical", limit: ROWS, legs: ROWS }).legs).toBeNull();
  });
});

describe("the examples show what they say", () => {
  const preset = (label: string) => fusionPresets.find((p) => p.label === label)!.q;
  const lifted = (q: string) => fuse(q, 60).hits.filter((h, i) => h.lexical && h.semantic && i < Math.min(h.lexical.rank, h.semantic.rank));

  test("Paraphrase: few messages hold every word, and meaning finds the rest", () => {
    const r = fuse(preset("Paraphrase"), 60);
    expect(r.lexical_total!).toBeLessThan(ROWS);
    expect(r.hits.length).toBe(ROWS);
    expect(r.hits.some((h) => !h.lexical)).toBe(true);
    expect(lifted(preset("Paraphrase")).length).toBeGreaterThan(0);
  });

  test("Agreement wins: hits both lists hold rise above where either list had them", () => {
    expect(lifted(preset("Agreement wins")).length).toBeGreaterThanOrEqual(2);
  });

  test("No exact words: lexical finds nothing, hybrid still answers", () => {
    const r = fuse(preset("No exact words"), 60);
    expect(r.legs!.lexical).toHaveLength(0);
    expect(r.hits.length).toBe(ROWS);
  });

  test("Exact phrase: the message with the phrase comes first, held by both lists", () => {
    const top = fuse(preset("Exact phrase"), 60).hits[0]!;
    expect(top.snippet).toContain("SKIP LOCKED");
    expect(top.lexical?.rank).toBe(0);
    expect(top.semantic).not.toBeNull();
  });
});
