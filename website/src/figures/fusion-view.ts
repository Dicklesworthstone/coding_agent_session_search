/**
 * The search-modes figure's markup: one query answered by cass's engine (website/wasm) in hybrid mode, drawn
 * as the lexical list, the semantic list and the list reciprocal rank fusion makes of them, with a wire from
 * every leg row to the place it took in the fused list.
 *
 * The build draws the first answer with these functions (figures/live-prerender.ts) and the page draws every
 * later one with the same functions (figures/fusion.ts), so the takeover changes nothing on screen.
 *
 * Nothing here computes a result. Every rank, score and RRF term is what the engine returned: frankensearch's
 * `rrf_fuse` adds 1 / (K + rank) from each list that holds a hit, and the reply carries each list's term.
 * The geometry is fixed (rows of one height), so the wires are drawn from ranks alone, never measured.
 */
import type { Hit, SearchReply } from "../../wasm/engine";
import { bySlug } from "../agents";
import { escape } from "../parts";
import { marked, place } from "./live-data";

/** How many hits each column shows. */
export const ROWS = 7;
/** The figure's first state, which the build renders into the page. K = 60 is cass's. */
export const FUSION = { q: "refresh token expires", k: 60 };
export const fusionRequest = (q: string, k: number) => ({ q, mode: "hybrid" as const, limit: ROWS, legs: ROWS, k });

/** Example queries, each showing one thing fusion does; src/figures/fusion.test.ts checks each still does. */
export const fusionPresets = [
  { q: "refresh token expires", label: "Paraphrase" },
  { q: "lock timeout", label: "Agreement wins" },
  { q: "charged twice", label: "No exact words" },
  { q: '"SKIP LOCKED"', label: "Exact phrase" },
];

const unknown = { name: "", color: "#8088ae", glyph: "•" };
const agentOf = (slug: string) => bySlug.get(slug) ?? { ...unknown, name: slug };

/** Scores as the TUI's columns print them: BM25 to two places, cosine and RRF to more. */
const bm25 = (s: number) => s.toFixed(2);
const cos = (s: number) => s.toFixed(3);
const rrf = (s: number) => s.toFixed(4).replace(/^0/, "");

function who(h: Hit) {
  const a = agentOf(h.agent);
  return `<span class="agent" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span>`;
}

/** One row of a leg's own list: its rank, the hit, its own score, and where fusion put it. */
function legRow(h: Hit, i: number, leg: "lexical" | "semantic", fusedAt: number) {
  const score = leg === "lexical" ? `<span class="fx-own" title="BM25 score">${bm25(h.score)}</span>` : `<span class="fx-own" title="Cosine similarity">${cos(h.score)}</span>`;
  const to = fusedAt >= 0 ? `<span class="fx-to" title="Its place in the fused list">→ ${fusedAt + 1}</span>` : `<span class="fx-to out" title="Not in the fused top ${ROWS}">cut</span>`;
  const sr = fusedAt >= 0 ? `fused at ${fusedAt + 1}` : `not in the fused top ${ROWS}`;
  return `<li class="fx-row${fusedAt < 0 ? " fx-out" : ""}" data-key="${h.message}" style="--a:${agentOf(h.agent).color}"><span class="fx-n">${i + 1}</span><div class="fx-main"><p class="fx-meta">${who(h)}<span class="fx-ws">${escape(place(h.workspace))}</span></p><p class="fx-snip">${marked(h.snippet, h.highlights)}</p></div><div class="fx-side">${score}${to}<span class="sr">, ${sr}</span></div></li>`;
}

/** One row of the fused list: the two terms as a bar, the sum, and the ranks they came from. */
function fusedRow(h: Hit, i: number, k: number) {
  // The bar's full width is the best score a hit can have: first in both lists, 2 / (K + 1).
  const best = 2 / (k + 1);
  const lt = h.rrf?.lexical ?? null;
  const st = h.rrf?.semantic ?? null;
  const pct = (t: number | null) => (t == null ? 0 : (t / best) * 100);
  const term = (cls: "lx" | "sm", leg: Hit["lexical"], t: number | null, name: string) =>
    leg && t != null
      ? `<i class="${cls}" title="${name} rank ${leg.rank + 1}: 1 / (${k} + ${leg.rank + 1}) = ${t.toFixed(5)}">${cls === "lx" ? "L" : "S"}${leg.rank + 1}<b>${rrf(t)}</b></i>`
      : `<i class="${cls} none" title="Not in the ${name} list">${cls === "lx" ? "L" : "S"}–</i>`;
  return `<li class="fx-row fx-f${h.lexical ? " l" : ""}${h.semantic ? " s" : ""}" data-key="${h.message}" style="--a:${agentOf(h.agent).color}"><span class="fx-n">${i + 1}</span><div class="fx-main"><p class="fx-meta">${who(h)}<span class="fx-ws">${escape(place(h.workspace))}</span></p><p class="fx-snip">${marked(h.snippet, h.highlights)}</p></div><div class="fx-side"><span class="fx-sum">${rrf(h.score)}</span><span class="fx-bar" aria-hidden="true"><i class="lx" style="width:${pct(lt).toFixed(2)}%"></i><i class="sm" style="width:${pct(st).toFixed(2)}%"></i></span><span class="fx-terms">${term("lx", h.lexical, lt, "lexical")}${term("sm", h.semantic, st, "semantic")}</span></div></li>`;
}

/** Row centre in the wire's coordinates: one unit per pixel of a row (home.css sets --fx-row to match). */
export const ROW_PX = 64;
const mid = (i: number) => i * ROW_PX + ROW_PX / 2;

/**
 * The wires between a leg's column and the fused column: one per fused hit the leg holds. A hit ranked
 * below the leg's visible rows enters from the column's foot, dashed. Its width follows its term's share of
 * the largest possible term, 1 / (K + 1), so a small K visibly favours each list's top rows.
 */
function wires(r: SearchReply, leg: "lexical" | "semantic") {
  const k = r.k ?? 60;
  const h = ROWS * ROW_PX;
  const paths = r.hits.flatMap((hit, j) => {
    const at = hit[leg];
    const t = hit.rrf?.[leg];
    if (!at || t == null) return [];
    const below = at.rank >= ROWS;
    const from = below ? h + 6 : mid(at.rank);
    const to = mid(j);
    // Lexical wires run left to right into the fused column; semantic ones leave it to the right.
    const [y0, y1] = leg === "lexical" ? [from, to] : [to, from];
    const width = 1 + 3.2 * Math.min(1, t * (k + 1));
    return [
      `<path class="${leg === "lexical" ? "lx" : "sm"}${below ? " far" : ""}${hit.lexical && hit.semantic ? " both" : ""}" data-key="${hit.message}" d="M0 ${y0}C50 ${y0} 50 ${y1} 100 ${y1}" stroke-width="${width.toFixed(2)}"/>`,
    ];
  });
  return `<svg class="fx-wire ${leg === "lexical" ? "lx" : "sm"}" viewBox="0 0 100 ${h}" preserveAspectRatio="none" aria-hidden="true" focusable="false">${paths.join("")}</svg>`;
}

/** A leg's column. */
function legColumn(r: SearchReply, leg: "lexical" | "semantic") {
  const hits = r.legs?.[leg] ?? [];
  const at = new Map(r.hits.map((h, i) => [h.message, i]));
  const rows = hits.map((h, i) => legRow(h, i, leg, at.get(h.message) ?? -1)).join("");
  const empty =
    leg === "lexical"
      ? `<li class="fx-empty"><p>No message holds every word.</p><p>Fusion runs on the semantic list alone.</p></li>`
      : `<li class="fx-empty"><p>Nothing to embed in this query.</p></li>`;
  const count =
    leg === "lexical"
      ? `<b>${r.lexical_total ?? 0}</b> ${r.lexical_total === 1 ? "match" : "matches"}`
      : `<b>${r.semantic_count ?? 0}</b> nearest`;
  const how = leg === "lexical" ? "BM25 · Quill" : "hash embedder";
  // A short lexical list is the whole story: nothing else matched.
  const end = hits.length && hits.length < ROWS && leg === "lexical" && (r.lexical_total ?? 0) <= hits.length ? `<li class="fx-end">No other message matches.</li>` : "";
  return `<section class="fx-col fx-${leg === "lexical" ? "lx" : "sm"}" data-col="${leg}" aria-labelledby="fx-h-${leg}"><header class="fx-head"><h4 id="fx-h-${leg}" title="${leg === "lexical" ? "Quill BM25 with cass's query parser" : "cass's FNV-1a hash embedder, 384 dimensions"}"><i aria-hidden="true"></i>${leg === "lexical" ? "Lexical" : "Semantic"}<span>${how}</span></h4><p>${count}</p></header><ol class="fx-list" aria-label="${leg === "lexical" ? "Lexical" : "Semantic"} results, best first">${rows ? rows + end : empty}</ol></section>`;
}

/** The fused column. */
function fusedColumn(r: SearchReply) {
  const k = r.k ?? 60;
  const rows = r.hits.map((h, i) => fusedRow(h, i, k)).join("");
  return `<section class="fx-col fx-hy" data-col="hybrid" aria-labelledby="fx-h-hybrid"><header class="fx-head"><h4 id="fx-h-hybrid"><i aria-hidden="true"></i>Hybrid<span>RRF · K = ${k}</span></h4><p class="fx-formula"><span class="lx">1/(K+L)</span> + <span class="sm">1/(K+S)</span></p></header><ol class="fx-list" aria-label="Hybrid results, fused, best first" data-fused>${rows || `<li class="fx-empty"><p>Nothing found.</p></li>`}</ol></section>`;
}

/** Everything the engine's answer decides: the three columns and the wires between them. */
export function fusionHtml(r: SearchReply) {
  return `${legColumn(r, "lexical")}${wires(r, "lexical")}${fusedColumn(r)}${wires(r, "semantic")}${legColumn(r, "semantic")}`;
}

/** The line under the columns: what fusion did with this query. */
export function fusionReadout(r: SearchReply) {
  const n = r.hits.length;
  const both = r.hits.filter((h) => h.lexical && h.semantic).length;
  const sem = r.hits.filter((h) => !h.lexical).length;
  const lex = r.hits.filter((h) => !h.semantic).length;
  const agents = new Set(r.hits.map((h) => h.agent)).size;
  // A hit both lists hold that fusion placed above where either list had it.
  const lifted = r.hits.filter((h, i) => h.lexical && h.semantic && i < Math.min(h.lexical.rank, h.semantic.rank)).length;
  const parts = [`<span><b>${n}</b> fused from <b>${agents}</b> ${agents === 1 ? "agent" : "agents"}</span>`];
  if (both) parts.push(`<span class="fx-mix"><i class="both"></i><b>${both}</b> in both lists${lifted ? `, <b>${lifted}</b> lifted above either` : ""}</span>`);
  if (sem) parts.push(`<span class="fx-mix"><i class="sm"></i><b>${sem}</b> by meaning alone</span>`);
  if (lex) parts.push(`<span class="fx-mix"><i class="lx"></i><b>${lex}</b> by keyword alone</span>`);
  return parts.join("");
}

/** The status line for screen readers. */
export const fusionSay = (r: SearchReply) =>
  `${r.hits.length} fused results at K ${r.k}; ${r.hits.filter((h) => h.lexical && h.semantic).length} in both lists`;

/** FNV-1a of the drawn answer: equal signatures mean equal markup, so the page leaves it alone. */
export { signature } from "./live-data";
