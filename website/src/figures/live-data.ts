/**
 * The live search demos' markup, as HTML strings: the result list, the line under it and the query read-out.
 * The build draws each demo's first answer with these (figures/live-prerender.ts) and the page draws every
 * later one with the same functions (figures/live.ts), so one engine answer gives one markup whichever side
 * drew it, and the page can tell from a signature that it already shows an answer.
 *
 * Nothing here computes a result: every hit, score, rank and highlight comes from cass's engine.
 */
import type { Hit, Mode, SearchReply } from "../../wasm/engine";
import { bySlug } from "../agents";
import { escape } from "../parts";

export type Demo = "hero" | "grammar";

/** An example query: what it is, and what it shows about cass. */
export interface Preset {
  q: string;
  label: string;
}

/** The hero's first state, which the build renders into the page. */
export const HERO = { q: "token refresh", mode: "hybrid" as Mode, limit: 5 };
/** One query per thing that sets cass apart; src/figures/live.test.ts checks each still shows it. */
export const heroPresets: Preset[] = [
  { q: "token refresh", label: "Across agents" },
  { q: "logging out in one tab keeps the others signed in", label: "In other words" },
  { q: '"database is locked"', label: "An exact error" },
  { q: "ocked", label: "Half a word" },
];

/** The query-language figure's first state. Lexical only: the grammar is the lexical leg's. */
export const GRAMMAR = { q: "lock AND (sync OR stale)", mode: "lexical" as Mode, limit: 6 };
export const grammarPresets: Preset[] = [
  { q: "lock AND (sync OR stale)", label: "grouping" },
  { q: '"state lock"', label: "a phrase" },
  { q: "lock NOT terraform", label: "NOT" },
  { q: "deadlock OR race", label: "OR" },
  { q: "refres*", label: "a prefix" },
  { q: "*lock*", label: "a substring" },
  { q: "tok", label: "prefixes are indexed" },
  { q: "ocked", label: "automatic *ocked* retry" },
];

const unknown = { name: "", color: "#8088ae", glyph: "•" };
const agentOf = (slug: string) => {
  const a = bySlug.get(slug);
  return a ?? { ...unknown, name: slug };
};

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/** A message's day, in UTC so the build and every reader print the same thing. Seconds or milliseconds. */
export function day(ts: number | null | undefined) {
  if (!ts || ts <= 0) return "";
  const d = new Date(Math.abs(ts) < 1e11 ? ts * 1000 : ts);
  return `${MONTHS[d.getUTCMonth()]} ${d.getUTCDate()}`;
}

/** A workspace as the TUI prints it: the home directory as `~`. */
export const place = (ws: string | null) => (ws ? ws.replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~") : "");

/** The engine's own timing. The browser's clock steps in tenths of a millisecond, so faster reads as < 0.1. */
export const fmtMs = (ms: number) => (ms < 0.1 ? "< 0.1 ms" : ms < 10 ? `${ms.toFixed(2)} ms` : `${ms.toFixed(1)} ms`);

/** The snippet with the engine's highlight ranges (UTF-16 offsets) as `<mark>`. */
export function marked(text: string, ranges: [number, number][]) {
  let out = "";
  let at = 0;
  for (const [s, e] of [...ranges].sort((a, b) => a[0] - b[0])) {
    if (s < at || e <= s) continue;
    out += `${escape(text.slice(at, s))}<mark>${escape(text.slice(s, e))}</mark>`;
    at = e;
  }
  return out + escape(text.slice(at));
}

/** Where a hit ranked in each leg (hybrid), or its own leg's score. */
function legs(h: Hit, mode: Mode) {
  if (mode === "lexical") return `<span class="lh-legs"><i class="lx" title="BM25 score">BM25 ${h.score.toFixed(2)}</i></span>`;
  if (mode === "semantic") return `<span class="lh-legs"><i class="sm" title="Cosine similarity">cos ${h.score.toFixed(3)}</i></span>`;
  // A phone shows "lex #2" and "sem #1" (home.css hides `.long`).
  const lx = h.lexical ? `<i class="lx" title="Rank in the lexical (BM25) results">lex<span class="long">ical</span> #${h.lexical.rank + 1}</i>` : "";
  const sm = h.semantic
    ? `<i class="sm${h.lexical ? "" : " only"}" title="${h.lexical ? "Rank in the semantic results" : "Found by meaning: no keyword match"}">sem<span class="long">antic</span> #${h.semantic.rank + 1}</i>`
    : "";
  return `<span class="lh-legs">${lx}${sm}</span>`;
}

function hit(h: Hit, i: number, mode: Mode) {
  const a = agentOf(h.agent);
  const when = day(h.created_at);
  return `<li class="lh" style="--a:${a.color}"${h.title ? ` title="${escape(h.title)}"` : ""}><p class="lh-meta"><span class="lh-n" aria-hidden="true">${i + 1}</span><span class="agent"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><span class="lh-ws">${escape(place(h.workspace))}</span>${when ? `<span class="lh-when">${when}</span>` : ""}<span class="lh-role">${escape(h.role)}</span>${legs(h, mode)}</p><p class="lh-snip">${marked(h.snippet, h.highlights)}</p></li>`;
}

/** The result list's items. */
export function hitsHtml(r: SearchReply) {
  if (r.hits.length) return r.hits.map((h, i) => hit(h, i, r.mode)).join("");
  if (r.mode === "lexical")
    return `<li class="lh-none"><p>No message has every word of that.</p><p>Hybrid adds meaning: <button type="button" data-set-mode="hybrid">search it in Hybrid</button></p></li>`;
  return `<li class="lh-none"><p>Nothing found.</p></li>`;
}

/** Placeholder for an empty box: no engine call. */
export const promptHtml = (messages: number) => `<li class="lh-none"><p>Type to search ${messages} messages, or pick an example.</p></li>`;

/** The line under the results: how many, from how many agents, and how each leg contributed. */
export function readoutHtml(r: SearchReply) {
  const n = r.hits.length;
  const agents = new Set(r.hits.map((h) => h.agent)).size;
  const parts = [`<span><b>${n}</b> ${n === 1 ? "hit" : "hits"}${n ? `<span class="hs-agents"> from <b>${agents}</b> ${agents === 1 ? "agent" : "agents"}</span>` : ""}</span>`];
  // The retry first: when the line runs out of room, the mix is what gets cut.
  if (r.wildcard_fallback && r.lexical_query) parts.push(`<span class="hs-retry">retried as <code>${escape(r.lexical_query)}</code></span>`);
  else if (r.mode === "lexical" && r.lexical_total != null && r.lexical_total > n) parts.push(`<span class="hs-mix">of ${r.lexical_total} matches</span>`);
  if (r.mode === "hybrid" && n) {
    const both = r.hits.filter((h) => h.lexical && h.semantic).length;
    const meaning = r.hits.filter((h) => !h.lexical).length;
    parts.push(`<span class="hs-mix">${both ? `<i class="lx-sm"></i>${both} by both` : ""}${meaning ? `<i class="sm"></i>${meaning} by meaning alone` : ""}</span>`);
  }
  return parts.join("");
}

/** How the lexical leg read the query: what ran, how it matched, how many messages matched. */
export function parseHtml(r: SearchReply) {
  const ran = r.lexical_query ?? r.query;
  const matchType = r.hits[0]?.match_type ?? "exact";
  return `<div><dt>Ran</dt><dd><code>${escape(ran)}</code>${r.wildcard_fallback ? ` <span class="hs-why">too few hits, so every word became <code>*word*</code></span>` : ""}</dd></div><div><dt>match_type</dt><dd><code>${matchType}</code></dd></div><div><dt>Matches</dt><dd>${r.lexical_total ?? 0}</dd></div>`;
}

/** FNV-1a of a rendered list: equal signatures mean equal markup, so the page leaves the list alone. */
export function signature(html: string) {
  let h = 0x811c9dc5;
  for (let i = 0; i < html.length; i++) {
    h ^= html.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h.toString(36);
}
