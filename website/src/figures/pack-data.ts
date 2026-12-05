/**
 * A simplified answer-pack planner for the figure: candidates in rank order,
 * each selected or omitted for one of the reasons cass's planner reports
 * (src/search/pack_planner.rs, PackOmittedReason).
 */
export interface Candidate {
  agent: string;
  session: string;
  excerpt: string;
  tokens: number;
  age: number;
  trust: "likely" | "unverified" | "stale";
  duplicate?: boolean;
}

export const candidates: Candidate[] = [
  { agent: "codex", session: "rollout-…09-14", excerpt: "A killed indexer leaves a stale lock; check the pid in it before removing it.", tokens: 380, age: 2, trust: "likely" },
  { agent: "claude_code", session: "7d0e…", excerpt: "busy_timeout only covers SQLite's own lock, not index-run.lock.", tokens: 520, age: 6, trust: "unverified" },
  { agent: "codex", session: "workstation mirror", excerpt: "A killed indexer leaves a stale lock; check the pid in it before removing it.", tokens: 380, age: 2, trust: "likely", duplicate: true },
  { agent: "gemini", session: "a81e…", excerpt: "Remove the lock only after confirming no indexer process holds it.", tokens: 640, age: 21, trust: "likely" },
  { agent: "claude_code", session: "7d0e…", excerpt: "The stale lock came back after the laptop slept mid-index.", tokens: 700, age: 4, trust: "unverified" },
  { agent: "cursor", session: "5be1…", excerpt: "Wrapping the indexer in timeout 30s killed it before its first commit.", tokens: 1100, age: 12, trust: "unverified" },
  { agent: "opencode", session: "ses_7Hq…", excerpt: "Exit code 7 means another indexer holds the lock: retry later.", tokens: 450, age: 33, trust: "likely" },
  { agent: "aider", session: ".aider.chat…", excerpt: "Deleted the lock file by hand and the index was half written.", tokens: 900, age: 75, trust: "unverified" },
  { agent: "codex", session: "rollout-…06-30", excerpt: "Old notes on lock handling before the detached background rebuild.", tokens: 1600, age: 158, trust: "unverified" },
];

export type Reason =
  | "token_budget_exhausted"
  | "max_sessions_reached"
  | "duplicate_content"
  | "stale_under_strict_policy";

export interface Planned {
  c: Candidate;
  selected: boolean;
  reason?: Reason;
}

/** Tokens the pack's own envelope costs before any evidence. */
export const ENVELOPE = 240;
/** The figure's starting settings, chosen so every omission reason but staleness shows. */
export const PACK_TOKENS = 3500;
export const PACK_SESSIONS = 4;

export function plan(maxTokens: number, maxSessions: number, strictDays: number | null) {
  const sessions = new Set<string>();
  let used = ENVELOPE;
  const out: Planned[] = [];
  for (const c of candidates) {
    let reason: Reason | undefined;
    if (strictDays !== null && c.age > strictDays) reason = "stale_under_strict_policy";
    else if (c.duplicate) reason = "duplicate_content";
    else if (!sessions.has(c.session) && sessions.size >= maxSessions) reason = "max_sessions_reached";
    else if (used + c.tokens > maxTokens) reason = "token_budget_exhausted";
    if (reason) out.push({ c, selected: false, reason });
    else {
      used += c.tokens;
      sessions.add(c.session);
      out.push({ c, selected: true });
    }
  }
  return { rows: out, used, sessions: sessions.size };
}

/* ---------- View ---------- */
import { bySlug } from "../agents";
import { escape, icon } from "../parts";

export function packRows(maxTokens: number, maxSessions: number, strict: boolean) {
  const p = plan(maxTokens, maxSessions, strict ? 30 : null);
  const row = (x: Planned, i: number) => {
    const a = bySlug.get(x.c.agent)!;
    return `<li class="${x.selected ? "in" : "out"}"><span class="rank">${i + 1}</span><span class="pk-body"><span class="pk-top"><span class="agent" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><span class="pk-age">${x.c.age}d old</span><span class="tier ${x.c.trust}">${x.c.trust}</span><span class="pk-tok">${x.c.tokens.toLocaleString("en-US")} tok</span></span><span class="pk-ex">${escape(x.c.excerpt)}</span></span><span class="pk-state">${x.selected ? `${icon("check")}selected` : `<code>${x.reason}</code>`}</span></li>`;
  };
  const selected = p.rows.filter((r) => r.selected).length;
  return {
    list: p.rows.map(row).join(""),
    summary: `<span><b>${selected}</b> selected</span><span><b>${p.rows.length - selected}</b> omitted</span><span><b>${p.sessions}</b> ${p.sessions === 1 ? "session" : "sessions"}</span><span><b>${p.used.toLocaleString("en-US")}</b> of ${maxTokens.toLocaleString("en-US")} tokens</span>`,
    used: p.used,
  };
}
