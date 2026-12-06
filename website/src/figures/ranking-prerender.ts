/**
 * The ranking figure at build time: a real hybrid search of the sample archive and the engine's `rank` over
 * its hits (cass's src/ui/ranking.rs), drawn into the page so the figure reads complete before any script
 * runs. "Now" is the archive's capture date, which the page passes too, so its engine draws the same order.
 */
import type { ConversationIn, RankingMode, RankReply, SearchReply } from "../../wasm/engine";
import { escape, icon } from "../parts";
import { archiveNow, engine, engineBadge, live, source } from "./engine-build";
import { day, signature } from "./engine-view";
import { formulaHtml, FOR, MODES, noteHtml, readHtml, relevanceShare, rowsHtml } from "./ranking-view";

/** The figure's first state: the hero's own first query, ordered by the TUI's default mode. */
export const RANKING = { q: "token refresh", mode: "hybrid" as const, limit: 8, ranking: "balanced" as RankingMode };
/** Searches to try. Each finds eight hits across several agents and weeks, so the modes disagree. */
export const rankingQueries = ["token refresh", "timeout", "lock", "migration"];

export interface RankedState {
  search: SearchReply;
  rank: RankReply;
  html: string;
  sig: string;
}
/** One state of the figure, as the engine answers it. */
export function rankedState(q: string, ranking: RankingMode): RankedState {
  const search = engine.search({ q, mode: RANKING.mode, limit: RANKING.limit });
  const rank = engine.rank({ mode: ranking, now: archiveNow, hits: search.hits.map((h) => ({ score: h.score, created_at: h.created_at, match_type: h.match_type })) });
  const html = rowsHtml(search, rank);
  return { search, rank, html, sig: signature(html) };
}
export const firstRanking = rankedState(RANKING.q, RANKING.ranking);
if (firstRanking.search.hits.length < 4) throw new Error(`The ranking figure's query "${RANKING.q}" found only ${firstRanking.search.hits.length} hits`);

/** The archive's first and last message times, Unix milliseconds. */
const times = (JSON.parse(live.corpus.json) as ConversationIn[]).flatMap((c) => c.messages.map((m) => m.created_at ?? 0)).filter((t) => t > 0);
const [firstMessage, lastMessage] = [Math.min(...times), Math.max(...times)];

export const rankingBadge = () =>
  engineBadge("These orders are cass’s own <code>rank_hits</code>, what the TUI runs when you press F12, over a real hybrid search of the sample archive.", [
    ["cass’s own source, compiled in", `${source("src/ui/ranking.rs")}: <code>rank_hits</code>, <code>recency_factor</code>, <code>blend_weights</code>`],
    ["The hits", "Quill BM25 over cass’s schema and cass’s hash embeddings, fused by reciprocal rank (k = 60)"],
    [
      "Sample archive",
      `${live.corpus.conversations} sessions, ${live.corpus.messages} messages from ${day(firstMessage)} to ${day(lastMessage)}. Recency counts from ${day(archiveNow)}, the day it was captured<span class="rust-here" data-indexed></span>`,
    ],
  ]);

const modeButtons = (on: RankingMode) =>
  `<div class="rk2-modes" role="group" aria-label="Ranking mode (F12 in the TUI)">${MODES.map(
    ([m, label]) => `<button type="button" data-v="${m}" aria-pressed="${m === on}" title="${escape(FOR[m])}">${escape(label)}</button>`,
  ).join("")}</div>`;

const chips = (on: string) =>
  rankingQueries.map((q) => `<button type="button" data-q="${escape(q)}" aria-pressed="${q === on}">${escape(q)}</button>`).join("");

/** The figure's body: a query, the six modes, the rule in force and the eight hits in its order. */
export function rankingBody() {
  const s = firstRanking;
  return `<div class="rk2" data-rk data-mode="${RANKING.ranking}" data-limit="${RANKING.limit}" data-now="${archiveNow}" data-sig="${s.sig}" data-state="idle">
<div class="rk2-top"><form class="rk2-q" role="search" action="#" data-form><label class="rk2-box">${icon("search")}<span class="sr">Search the sample archive, then rank the hits</span><input type="search" value="${escape(RANKING.q)}" maxlength="120" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="search" aria-controls="rk2-list" data-input></label><div class="rk2-try" role="group" aria-label="Example searches">${chips(RANKING.q)}</div></form>
${modeButtons(RANKING.ranking)}</div>
<div class="rk2-rule"><p class="rk2-for"><span class="micro">Best for</span><span data-for-text>${escape(FOR[RANKING.ranking])}</span></p><p class="rk2-formula"><span class="micro">score =</span><span data-formula>${formulaHtml(s.rank)}</span></p><span class="rk2-split" style="--wr:${relevanceShare(s.rank)}" aria-hidden="true" data-split><i></i><i></i></span><p class="rk2-note" data-note>${noteHtml(s.rank)}</p></div>
<div class="rk2-cols" aria-hidden="true"><span>#</span><span>Moved</span><span>Hit</span><span>Terms</span><span><i class="rel">relevance</i> + <i class="rec">recency</i></span><span>Score</span></div>
<ol class="rk2-list" id="rk2-list" aria-label="Hits in ranked order" data-list>${s.html}</ol>
<div class="rk2-read"><p data-read>${readHtml(s.search)}</p><p class="rk2-ms" data-ms><i aria-hidden="true"></i><span data-ms-text>Live on first change</span></p></div>
<p class="sr" role="status" data-status></p><noscript><p class="rk2-nojs">This is the engine’s Balanced order for the first query. Changing it needs JavaScript.</p></noscript></div>`;
}
