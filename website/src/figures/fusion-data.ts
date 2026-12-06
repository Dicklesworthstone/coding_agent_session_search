/**
 * Reciprocal rank fusion over two sample ranked lists. The arithmetic is
 * the one cass uses: each list adds 1 / (K + rank) for every result it holds.
 */
import { bySlug } from "../agents";
import { captured } from "../captured";
import { escape, terminal } from "../parts";

export interface FusionDoc {
  title: string;
  agent: string;
  /** Rank in the lexical (BM25) list, if present. */
  lex?: number;
  /** Rank in the semantic (MiniLM) list, if present. */
  sem?: number;
}

export const fusionDocs: FusionDoc[] = [
  { title: "Login fails after password reset", agent: "codex", lex: 1, sem: 4 },
  { title: "Rate limit the login endpoint", agent: "cursor", lex: 2 },
  { title: "Users get logged out every hour", agent: "claude_code", lex: 3, sem: 1 },
  { title: "JWT rejected right after login", agent: "gemini", lex: 4, sem: 2 },
  { title: "Retry the export when the token expires", agent: "gemini", lex: 5, sem: 6 },
  { title: "axios interceptor retries 401 forever", agent: "cursor", sem: 3 },
  { title: "Store the refresh token in a cookie", agent: "aider", lex: 6, sem: 5 },
];

export type Mode = "lexical" | "semantic" | "hybrid";

/** A result's fused score from the lists that take part. */
export const rrf = (d: FusionDoc, k: number, lexical: boolean, semantic: boolean) =>
  (lexical && d.lex ? 1 / (k + d.lex) : 0) + (semantic && d.sem ? 1 / (k + d.sem) : 0);

/** The mode that actually runs: hybrid without a model is lexical. */
export function ranked(mode: Mode, k: number, model: boolean) {
  const effective: Mode = mode === "hybrid" && !model ? "lexical" : mode;
  const lexical = effective !== "semantic";
  const semantic = effective !== "lexical" && model;
  const rows = fusionDocs
    .filter((d) => (lexical && d.lex) || (semantic && d.sem))
    .map((d) => ({ d, score: rrf(d, k, lexical, semantic) }))
    .sort((a, b) => b.score - a.score);
  return { effective, lexical, semantic, rows };
}

const part = (rank: number | undefined, k: number, on: boolean) =>
  rank && on ? `<span class="contrib">1/(${k}+${rank}) = ${(1 / (k + rank)).toFixed(4)}</span>` : `<span class="contrib none">–</span>`;

/** The table for one setting of the figure. */
export function fusionRows(mode: Mode, k: number, model: boolean) {
  const { lexical, semantic, rows } = ranked(mode, k, model);
  if (!rows.length) return `<p class="fu-empty">The MiniLM ranking appears once the model is installed.</p>`;
  const max = rows[0]!.score;
  const body = rows
    .map(
      ({ d, score }, i) =>
        `<tr><td class="rank">${i + 1}</td><td class="t"><span class="dotted" style="--a:${bySlug.get(d.agent)!.color}"></span>${escape(d.title)}</td><td class="num">${d.lex ?? "–"}</td><td class="num">${d.sem ?? "–"}</td><td><div class="calc">${part(d.lex, k, lexical)}${part(d.sem, k, semantic)}</div></td><td class="fu-score"><div><i style="width:${((score / max) * 100).toFixed(1)}%"></i><span>${score.toFixed(4)}</span></div></td></tr>`,
    )
    .join("");
  return `<div class="table-wrap" tabindex="0" role="region" aria-label="Ranked results"><table class="fu-t"><thead><tr><th scope="col">#</th><th scope="col">Session</th><th scope="col" class="num">BM25 rank</th><th scope="col" class="num">MiniLM rank</th><th scope="col">Contributions</th><th scope="col">Score</th></tr></thead><tbody>${body}</tbody></table></div>`;
}

/** Under the table: what the setting means, and the real fallback output when there is no model. */
export function fusionMeta(mode: Mode, model: boolean) {
  if (!model && mode === "hybrid")
    return `<p>Hybrid works from the first index: before the model arrives it answers with lexical results and records exactly what ran in <code>_meta</code>. Real output of ${escape(captured.version)}:</p>${terminal(captured.fallback, "cass")}`;
  if (!model && mode === "semantic")
    return `<p>Ask for semantic by name and cass returns semantic results or an exact error, whose hint names the two commands that enable it. Real output of ${escape(captured.version)}:</p>${terminal(captured.semanticError, "cass")}`;
  if (mode === "hybrid") return `<p>Both lists fused into one ranking. Hybrid is the default mode.</p>`;
  return `<p>${mode === "lexical" ? "BM25 alone: exact words and prefixes." : "MiniLM alone: similar meaning, even without shared words."}</p>`;
}
