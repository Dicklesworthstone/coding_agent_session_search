/**
 * The redaction and ranking figures render the engine's answer into the page at build time, and the page's
 * engine takes over from it. These tests load engine.wasm afresh, the way the page's worker does, and check
 * that the page holds exactly what it answers (so the takeover changes nothing), that the redaction samples
 * lose every credential planted in them, and that each ranking mode orders the rows as the engine says.
 */
import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { PLANTED_SECRETS } from "../../capture/sample-home";
import { loadEngine, type ConversationIn, type Engine, type RankingMode } from "../../wasm/engine";
import { captured } from "../captured";
import { secretPatterns } from "../facts";
import { home } from "../home";
import { archiveNow } from "./engine-build";
import { ago, day } from "./engine-view";
import { RANKING, rankingQueries, firstRanking } from "./ranking-prerender";
import { formulaHtml, MODES, noteHtml, rowsHtml } from "./ranking-view";
import { firstRedaction, patternNames, samples } from "./redact-prerender";
import { countHtml, inputHtml, MARKER, signature, storedHtml, tallyHtml } from "./redact-view";
import { sampleTranscript } from "./redact-logic";

const web = resolve(import.meta.dir, "../..");
let fresh: Engine;
let page: string;

beforeAll(async () => {
  // The browser's path: the async loader and the corpus file the page fetches.
  fresh = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
  const { live } = await import("./live-prerender");
  fresh.index(JSON.parse(live.corpus.json) as ConversationIn[]);
  page = home((slug) => `/docs/#${slug}`);
});

const hitsOf = (q: string) => fresh.search({ q, mode: RANKING.mode, limit: RANKING.limit });
const rankOf = (q: string, mode: RankingMode) => {
  const s = hitsOf(q);
  return { s, r: fresh.rank({ mode, now: archiveNow, hits: s.hits.map((h) => ({ score: h.score, created_at: h.created_at, match_type: h.match_type })) }) };
};

describe("redaction figure", () => {
  test("the page holds what a fresh engine stores for the first sample", () => {
    const r = fresh.redact(firstRedaction.sample.text);
    expect(r.spans.length).toBeGreaterThan(0);
    expect(storedHtml(r)).toBe(firstRedaction.html);
    expect(signature(storedHtml(r))).toBe(firstRedaction.sig);
    expect(page).toContain(`data-sig="${firstRedaction.sig}"`);
    expect(page).toContain(`data-out>${firstRedaction.html}</pre>`);
    expect(page).toContain(`data-back>${inputHtml(firstRedaction.sample.text, r.spans)}</div>`);
    expect(page).toContain(countHtml(r));
    expect(page).toContain(tallyHtml(patternNames, r));
  });

  test("cass's sixteen patterns, as cass's source lists them", () => {
    expect(patternNames).toHaveLength(secretPatterns);
    expect(fresh.redact("", { sources: true }).patterns!.map((p) => p.name)).toEqual(patternNames);
    expect(fresh.redact("nothing here").fingerprint_matches).toBe(true);
  });

  test("the tally has a separate row for multiline YAML credentials", () => {
    const input = "password: &credential |-\n  syntheticcobaltavocado\npublic: visible";
    const r = fresh.redact(input);
    expect(page).toContain('data-p="yaml_block_scalar"');
    expect(tallyHtml(patternNames, r)).toContain('data-p="yaml_block_scalar" data-on><code>yaml_block_scalar</code><b>1</b>');
    expect(r.text).toBe("password: &credential |-\n  [REDACTED]\npublic: visible");
  });

  test("the samples come from several agents of the sample archive, plus the pasted .env", () => {
    expect(samples[0]!.text).toBe(sampleTranscript());
    const archive = samples.slice(1);
    expect(archive.length).toBeGreaterThanOrEqual(5);
    expect(new Set(archive.map((s) => s.agent)).size).toBeGreaterThanOrEqual(3);
    for (const s of archive) expect(s.planted.length).toBeGreaterThan(0);
  });

  for (const s of samples)
    test(`"${s.label}": every planted secret is caught and gone from what cass stores`, () => {
      const r = fresh.redact(s.text);
      expect(r.spans.length).toBeGreaterThan(0);
      const secrets = s.planted.length
        ? s.planted.map((k) => PLANTED_SECRETS[k])
        : // The pasted .env: each credential-shaped value in it.
          r.spans.map((sp) => sp.text);
      for (const secret of secrets) {
        const at = s.text.indexOf(secret);
        expect(at).toBeGreaterThanOrEqual(0);
        // A span covers the whole secret, names at least one pattern, and the stored text no longer holds it.
        const span = r.spans.find((sp) => sp.start <= at && sp.end >= at + secret.length);
        expect(span).toBeDefined();
        expect(span!.patterns.length).toBeGreaterThan(0);
        expect(r.text).not.toContain(secret);
      }
      // The hidden animation layer and its attributes are also part of the output.
      const html = storedHtml(r);
      expect(html.split(`<span class="rx-r">${MARKER}</span>`).length - 1).toBe(r.spans.length);
      for (const secret of secrets) expect(html).not.toContain(secret);
      for (const sp of r.spans) expect(html).not.toContain(sp.text);
    });

  test("the .env sample trips at least eight patterns", () => {
    const fired = new Set(fresh.redact(samples[0]!.text).spans.flatMap((s) => s.patterns));
    expect(fired.size).toBeGreaterThanOrEqual(8);
  });

  test("JSON is redacted field by field, and the figure marks each marker", () => {
    const r = fresh.redact(JSON.stringify({ tool: "psql", env: { PGPASSWORD: "correct horse battery" } }));
    expect(r.structured).toBe(true);
    const html = storedHtml(r);
    expect(html).not.toContain("correct horse");
    expect(html).toContain("json-aware pass");
  });
});

describe("ranking figure", () => {
  test("the page holds a fresh engine's Balanced order for the first query", () => {
    const { s, r } = rankOf(RANKING.q, RANKING.ranking);
    expect(rowsHtml(s, r)).toBe(firstRanking.html);
    expect(signature(rowsHtml(s, r))).toBe(firstRanking.sig);
    expect(page).toContain(`data-sig="${firstRanking.sig}"`);
    expect(page).toContain(`data-list>${firstRanking.html}</ol>`);
    expect(page).toContain(`data-formula>${formulaHtml(r)}</span>`);
    expect(page).toContain(`data-note>${noteHtml(r)}</p>`);
  });

  test("the page and the build rank as of the archive's capture date", () => {
    expect(archiveNow).toBe(Date.parse(`${captured.captured}T00:00:00Z`) / 1000);
    expect(page).toContain(`data-now="${archiveNow}"`);
  });

  for (const [mode, label] of MODES)
    test(`${label}: the rows run in the engine's order, numbered and moved as it says`, () => {
      const { s, r } = rankOf(RANKING.q, mode);
      const keys = [...rowsHtml(s, r).matchAll(/<li data-key="(\d+)"/g)].map((m) => Number(m[1]));
      expect(keys).toEqual(r.order.map((p) => s.hits[p]!.message));
      const html = rowsHtml(s, r);
      r.order.forEach((p, i) => {
        const moved = p - i;
        expect(html).toContain(`title="Engine rank ${p + 1}${moved ? `, ${moved > 0 ? "up" : "down"} ${Math.abs(moved)}` : ", unmoved"}"`);
      });
      const ranked = r.hits;
      if (mode === "date_newest" || mode === "date_oldest") {
        const t = ranked.map((h) => h.created_at ?? 0);
        for (let i = 1; i < t.length; i++) (mode === "date_newest" ? expect(t[i]!).toBeLessThanOrEqual(t[i - 1]!) : expect(t[i]!).toBeGreaterThanOrEqual(t[i - 1]!));
        expect(r.weights).toBeNull();
      } else {
        for (let i = 1; i < ranked.length; i++) expect(ranked[i]!.blend!).toBeLessThanOrEqual(ranked[i - 1]!.blend! + 1e-12);
        const w = r.weights!;
        expect(w.relevance + w.recency).toBeCloseTo(1, 12);
        // The bars are the blend's two terms, so each row's bar ends at its score.
        for (const h of ranked) expect(w.relevance * h.relevance + w.recency * h.recency).toBeCloseTo(h.blend!, 9);
      }
    });

  test("the modes disagree on the first query, so pressing one visibly moves rows", () => {
    const orders = new Set(MODES.map(([m]) => rankOf(RANKING.q, m).r.order.join()));
    expect(orders.size).toBeGreaterThanOrEqual(4);
    expect(rankOf(RANKING.q, "balanced").r.order).not.toEqual(rankOf(RANKING.q, "relevance_heavy").r.order);
  });

  test("every example query finds a full list across agents and weeks", () => {
    for (const q of rankingQueries) {
      const s = hitsOf(q);
      expect(s.hits.length).toBe(RANKING.limit);
      expect(new Set(s.hits.map((h) => h.agent)).size).toBeGreaterThanOrEqual(3);
      expect(new Set(s.hits.map((h) => day(h.created_at))).size).toBeGreaterThanOrEqual(3);
    }
  });
});

describe("why cass", () => {
  test("seven capabilities, three answers each, and cass checks every one", () => {
    const table = page.slice(page.indexOf('<div class="why-table'), page.indexOf("</table>", page.indexOf('<div class="why-table')));
    const rows = table.split('<tr role="row"><th scope="row"').slice(1);
    expect(rows).toHaveLength(7);
    for (const row of rows) {
      expect(row.match(/<td role="cell"/g)).toHaveLength(3);
      expect(row).toMatch(/<td role="cell" class="us"><span class="m yes">/);
    }
  });
});

describe("helpers", () => {
  test("days and ages print the same everywhere (UTC), from seconds or milliseconds", () => {
    const now = Date.parse("2026-12-06T00:00:00Z") / 1000;
    expect(day(Date.parse("2026-12-04T18:40:09Z"))).toBe("Dec 4");
    expect(day(Date.parse("2026-12-04T18:40:09Z") / 1000)).toBe("Dec 4");
    expect(ago(Date.parse("2026-12-04T18:40:09Z"), now)).toBe("1d ago");
    expect(ago(Date.parse("2026-12-05T20:00:00Z"), now)).toBe("4h ago");
    expect(ago(null, now)).toBe("undated");
  });
  test("the input layer marks the engine's spans and keeps the text as text", () => {
    expect(inputHtml("a <b> key", [{ start: 6, end: 9 }])).toBe("a &lt;b&gt; <mark>key</mark>\n");
  });
});
