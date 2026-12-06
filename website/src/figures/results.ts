/**
 * The hero's result list as an HTML string. The build calls it to put real
 * results in the page before any script runs; the figure calls it on each keystroke.
 */
import { agents } from "../agents";
import { corpus } from "./corpus";
import { ago, Index, mark, snippet, type Result } from "./engine";

export const index = new Index(corpus);
export const DEFAULT_QUERY = "token refresh";
/** Example queries, each showing one part of the grammar. */
export const suggestions: [query: string, shows: string][] = [
  ["token refresh", "two words, both required"],
  ['"database is locked"', "a phrase"],
  ["refresh token OR cookie", "AND before OR"],
  ["auth AND (error OR failure) NOT test", "grouping and NOT"],
  ["docker* -compose", "a prefix, and an exclusion"],
  ["*lock*", "a substring"],
  ["flak", "the last word as a prefix"],
];

const meta = new Map(agents.map((a) => [a.slug, a]));
const esc = (s: string) => s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");

/** Agents that appear in the demo sessions, most sessions first. */
export const demoAgents = [...new Set(corpus.map((d) => d.agent))]
  .map((slug) => ({ slug, n: corpus.filter((d) => d.agent === slug).length }))
  .sort((a, b) => b.n - a.n)
  .map(({ slug }) => meta.get(slug)!);

export function agentTag(slug: string) {
  const a = meta.get(slug)!;
  return `<span class="agent" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${esc(a.name)}</span>`;
}

/** Results grouped by agent, the way the TUI's default grouping shows them. */
export function renderResults(r: Result, limit = 8) {
  if (r.note) return `<p class="empty">${esc(r.note)}</p>`;
  if (!r.hits.length)
    return `<p class="empty">Nothing in this sample matches yet. Try a shorter word: the last word also matches as a prefix, so <code>flak</code> finds “flaky”.</p>`;
  const shown = r.hits.slice(0, limit);
  const groups = new Map<string, typeof shown>();
  for (const h of shown) {
    const g = groups.get(h.doc.agent) ?? [];
    g.push(h);
    groups.set(h.doc.agent, g);
  }
  let html = "";
  for (const [slug, hits] of groups) {
    const total = r.hits.filter((h) => h.doc.agent === slug).length;
    html += `<li class="lane" style="--a:${meta.get(slug)!.color}"><p class="lane-head">${agentTag(slug)}<span class="count">${total}</span></p><ol>${hits
      .map(
        (h) =>
          `<li class="hit"><p class="hit-title">${mark(h.doc.title, r.matched)}</p><p class="hit-snip">${snippet(h.doc.text, r.matched)}</p><p class="hit-meta"><span>${esc(h.doc.workspace)}</span><span>${ago(h.doc.age)}</span><span>${h.doc.role}</span><span>line ${h.doc.line}</span><span class="score">${h.score.toFixed(2)}</span></p></li>`,
      )
      .join("")}</ol></li>`;
  }
  return `<ol class="lanes">${html}</ol>`;
}

export function status(r: Result, limit = 8) {
  const n = r.hits.length;
  const lanes = new Set(r.hits.map((h) => h.doc.agent)).size;
  const more = n > limit ? ` · showing ${limit}` : "";
  return `${n} ${n === 1 ? "result" : "results"} across ${lanes} ${lanes === 1 ? "agent" : "agents"}${more}`;
}
