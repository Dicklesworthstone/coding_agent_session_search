/**
 * The TUI's ranking modes, ported from src/ui/ranking.rs: relevance is the
 * engine score min-max normalized over the loaded hits, recency halves every
 * 14 days, and the blended modes mix the two with fixed weights.
 */
export interface RankHit {
  title: string;
  agent: string;
  score: number;
  /** Days old, or null when the session has no date. */
  age: number | null;
}

export const hits: RankHit[] = [
  { title: "Users get logged out every hour", agent: "claude_code", score: 9.8, age: 40 },
  { title: "Rotate refresh tokens on every use", agent: "codex", score: 8.6, age: 9 },
  { title: "axios interceptor retries 401 forever", agent: "cursor", score: 7.7, age: 120 },
  { title: "JWT rejected right after login", agent: "gemini", score: 6.9, age: 2 },
  { title: "Store the refresh token in a cookie", agent: "aider", score: 6.1, age: 21 },
  { title: "Login fails after password reset", agent: "codex", score: 5.2, age: 0 },
  { title: "Retry the export when the token expires", agent: "gemini", score: 4.3, age: 64 },
  { title: "Notes on refresh token storage", agent: "pi_agent", score: 3.1, age: null },
];

export type Mode = "recent" | "balanced" | "relevance" | "quality" | "newest" | "oldest";
export const MODES: [Mode, string][] = [
  ["recent", "Recent heavy"],
  ["balanced", "Balanced"],
  ["relevance", "Relevance heavy"],
  ["quality", "Match quality"],
  ["newest", "Date newest"],
  ["oldest", "Date oldest"],
];
const WEIGHTS: Partial<Record<Mode, [number, number]>> = {
  recent: [0.3, 0.7],
  balanced: [0.5, 0.5],
  relevance: [0.8, 0.2],
  quality: [0.8, 0.2],
};
export const HALF_LIFE = 14;
export const recency = (age: number | null) => (age === null ? 0 : 0.5 ** (Math.max(0, age) / HALF_LIFE));

export interface Ranked {
  hit: RankHit;
  relevance: number;
  recency: number;
  blend: number | null;
}

export function rank(mode: Mode): Ranked[] {
  const scores = hits.map((h) => h.score);
  const min = Math.min(...scores);
  const max = Math.max(...scores);
  const rows: Ranked[] = hits.map((hit) => ({
    hit,
    relevance: max > min ? (hit.score - min) / (max - min) : 1,
    recency: recency(hit.age),
    blend: null,
  }));
  const w = WEIGHTS[mode];
  if (!w) {
    const newest = mode === "newest";
    // Stable sort; undated hits last in both date modes.
    return [...rows].sort((a, b) => {
      if (a.hit.age === null) return b.hit.age === null ? 0 : 1;
      if (b.hit.age === null) return -1;
      return newest ? a.hit.age - b.hit.age : b.hit.age - a.hit.age;
    });
  }
  for (const r of rows) r.blend = w[0] * r.relevance + w[1] * r.recency;
  // Every hit of one search shares a match class, so match quality orders like relevance heavy here.
  return [...rows].sort((a, b) => b.blend! - a.blend!);
}

export const weights = (mode: Mode) => WEIGHTS[mode];

/* ---------- View ---------- */
import { bySlug } from "../agents";
import { escape } from "../parts";

export function rankingRows(mode: Mode) {
  const w = weights(mode);
  return rank(mode)
    .map((r, i) => {
      const a = bySlug.get(r.hit.agent)!;
      const age = r.hit.age === null ? "no date" : r.hit.age === 0 ? "today" : `${r.hit.age}d ago`;
      const bars = w
        ? `<span class="rk-bars" aria-hidden="true"><i class="rel" style="width:${(w[0] * r.relevance * 100).toFixed(1)}%"></i><i class="rec" style="width:${(w[1] * r.recency * 100).toFixed(1)}%"></i></span><span class="rk-score">${r.blend!.toFixed(3)}</span>`
        : `<span class="rk-bars" aria-hidden="true"></span><span class="rk-score">${age}</span>`;
      return `<li data-key="${escape(r.hit.title)}"><span class="rank">${i + 1}</span><span class="rk-t"><span class="glyph" style="color:${a.color}" aria-hidden="true">${a.glyph}</span>${escape(r.hit.title)}</span><span class="rk-nums"><span title="Normalized relevance">rel ${r.relevance.toFixed(2)}</span><span title="Recency factor">rec ${r.recency.toFixed(2)}</span><span>${age}</span></span>${bars}</li>`;
    })
    .join("");
}

export function formula(mode: Mode) {
  const w = weights(mode);
  if (!w) return mode === "newest" ? "Sorted by message time, newest first; undated hits last." : "Sorted by message time, oldest first; undated hits last.";
  const q = mode === "quality" ? "Match class first, then " : "";
  return `${q}score = <b class="rel">${w[0]} × relevance</b> + <b class="rec">${w[1]} × recency</b>`;
}
