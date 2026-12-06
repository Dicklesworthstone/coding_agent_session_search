/**
 * The ranking figure's markup, as HTML strings, drawn from two engine replies: a hybrid `search` of the sample
 * archive, and `rank` (cass's src/ui/ranking.rs, the TUI's F12 modes) over those hits. The build draws the
 * first state with these (figures/ranking-prerender.ts) and the page every later one (figures/ranking.ts).
 *
 * Nothing here orders or scores a hit: the order, relevance, recency, weights and blend all come from the engine.
 */
import type { RankingMode, RankReply, SearchReply } from "../../wasm/engine";
import { escape } from "../parts";
import { agentOf, ago, day } from "./engine-view";

/** The six modes in the TUI's F12 order, with the TUI's own labels (src/ui/app.rs `ranking_mode_label`). */
export const MODES: [mode: RankingMode, label: string][] = [
  ["recent_heavy", "Recent"],
  ["balanced", "Balanced"],
  ["relevance_heavy", "Relevance"],
  ["match_quality_heavy", "Quality"],
  ["date_newest", "Newest"],
  ["date_oldest", "Oldest"],
];

/** What each mode is for, as the README's "Ranking & Scoring Explained" puts it. */
export const FOR: Record<RankingMode, string> = {
  recent_heavy: "What was I working on?",
  balanced: "General-purpose search (the default)",
  relevance_heavy: "Find the best explanation of this",
  match_quality_heavy: "Precise technical searches",
  date_newest: "Show me recent activity",
  date_oldest: "When did I first work on this?",
};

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

const f = (n: number, d: number) => n.toFixed(d);

/**
 * The hits in the mode's order. Each row carries its weighted relevance and recency as custom properties, so
 * the bars (scaled, never resized) can glide from one mode's values to the next.
 */
export function rowsHtml(s: SearchReply, r: RankReply) {
  const w = r.weights;
  return r.hits
    .map((x, i) => {
      const h = s.hits[x.position]!;
      const a = agentOf(h.agent);
      // Date modes order by time alone: the bar shows recency at full weight.
      const rel = w ? w.relevance * x.relevance : 0;
      const rec = w ? w.recency * x.recency : x.recency;
      const moved = x.position - i;
      const mv = moved > 0 ? ["up", `▲${moved}`] : moved < 0 ? ["down", `▼${-moved}`] : ["same", "="];
      const why = `Engine rank ${x.position + 1}${moved ? `, ${moved > 0 ? "up" : "down"} ${Math.abs(moved)}` : ", unmoved"}`;
      return `<li data-key="${h.message}" style="--a:${a.color};--rel:${f(rel, 4)};--rec:${f(rec, 4)}"><span class="rk2-n">${i + 1}</span><span class="rk2-mv ${mv[0]}" title="${why}"><span class="sr">${why}. </span><span aria-hidden="true">${mv[1]}</span></span><div class="rk2-hit"><p class="rk2-meta"><span class="agent"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><span class="rk2-when">${day(h.created_at)}<span> · ${ago(h.created_at, r.now)}</span></span></p><p class="rk2-snip">${marked(h.snippet, h.highlights)}</p></div><p class="rk2-terms"><span title="Relevance: the engine score, min-max normalized over these hits">rel <b>${f(x.relevance, 2)}</b></span><span title="Recency: 0.5 ^ (age in days ÷ ${r.half_life_days})">rec <b>${f(x.recency, 2)}</b></span></p><span class="rk2-bar" aria-hidden="true"><i class="r"></i><i class="c"></i></span><span class="rk2-score">${w ? f(x.blend ?? 0, 3) : day(h.created_at)}</span></li>`;
    })
    .join("");
}

/** The mode's rule, with the weights the engine reports. */
export function formulaHtml(r: RankReply) {
  const w = r.weights;
  if (!w) return `<b class="rec">message time</b>, ${r.mode === "date_newest" ? "newest" : "oldest"} first`;
  return `${r.mode === "match_quality_heavy" ? "match class, then " : ""}<b class="rel">${w.relevance} × relevance</b> + <b class="rec">${w.recency} × recency</b>`;
}

/** What the hits themselves say about the rule. */
export function noteHtml(r: RankReply) {
  if (!r.weights) return "Undated hits go last; ties keep the engine’s order.";
  if (r.mode !== "match_quality_heavy") return `Recency halves every ${r.half_life_days} days.`;
  const types = [...new Set(r.hits.map((h) => h.match_type.replace(/_/g, " ")))];
  return types.length === 1
    ? `Every hit here is a${/^[aeiou]/.test(types[0]!) ? "n" : ""} ${types[0]} match, so the blend decides.`
    : `Match classes here: ${types.join(", ")}.`;
}

/** The share of relevance in the mode's blend: 0 for the date modes, which order by time alone. */
export const relevanceShare = (r: RankReply) => r.weights?.relevance ?? 0;

/** The line under the list: what was searched, and how. */
export function readHtml(s: SearchReply) {
  const agents = new Set(s.hits.map((h) => h.agent)).size;
  const sessions = new Set(s.hits.map((h) => h.conversation)).size;
  return `<span><b>${s.hits.length}</b> hits</span><span><b>${sessions}</b> sessions</span><span><b>${agents}</b> agents</span><span class="rk2-how">${escape(s.mode)} search</span>`;
}
