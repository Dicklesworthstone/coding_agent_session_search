import { captured, provenance } from "../captured";
import { errorKinds, goldens, readme } from "../facts";
import { corrections, forgiveOut } from "../figures/forgive-rules";
import { candidates, PACK_SESSIONS, PACK_TOKENS, packRows } from "../figures/pack-data";
import { steps } from "../figures/replay-data";
import { escape } from "../layout";
import { chapterClose, chapterOpen, figure, icon, range, section, terminal, toggle, type Chapter, type Refs } from "../parts";

export const robots: Chapter = {
  n: 2,
  id: "agents",
  label: "For agents",
  short: "Agents",
  icon: "robot",
  colour: "#9ece6a",
  title: "Your agents can *search it too*.",
  thesis:
    "A coding agent starts each session with no memory of the last one. With cass it can look up what earlier sessions already tried, its own or another tool's, before it starts. Every command has a JSON mode with a fixed schema, stable exit codes and errors that name the next step.",
  sections: [
    ["session", "An agent's session"],
    ["forgive", "Forgiving syntax"],
    ["packs", "Answer packs"],
    ["contracts", "Contracts"],
  ],
  glance: [
    [String(goldens), "golden files"],
    [String(errorKinds), "error kinds"],
    ["0–14", "exit codes"],
    ["6", "MCP tools"],
  ],
};

const flags: [flag: string, what: string][] = [
  ["--robot", "JSON on stdout, diagnostics on stderr"],
  ["--fields minimal", "Only the fields the agent needs"],
  ["--limit · --max-tokens", "A response sized for a context window"],
  ["--robot-meta", "What ran: database, time window, filters, search mode"],
];
const flagGrid = () =>
  `<ul class="flags reveal">${flags.map(([f, w]) => `<li><code>${escape(f)}</code><span>${escape(w)}</span></li>`).join("")}</ul>`;

const replayFigure = () =>
  figure({
    name: "replay",
    todo: "Step through a real session, or press play",
    kind: "example",
    note: `${provenance} A jq filter, where shown, trims long output; its exact filter is part of the command.`,
    body: `<div class="rp"><ol class="rp-steps">${steps
      .map((s, i) => `<li><button type="button" data-step="${i}" aria-pressed="${i === 0}"><span class="n">${String(i + 1).padStart(2, "0")}</span>${escape(s.title)}</button></li>`)
      .join("")}</ol><div class="rp-main">${terminal(steps[0]!, "cass")}<div class="rp-foot"><div aria-live="polite"><p class="micro" data-count>Step 1 of ${steps.length}</p><p class="rp-why" data-why>${escape(steps[0]!.why)}</p></div><div class="btnrow"><button type="button" class="btn sm" data-prev disabled>${icon("left")}Back</button><button type="button" class="btn sm go" data-next>Next${icon("right")}</button><button type="button" class="btn sm" data-play>${icon("play")}<span>Play</span></button></div></div></div></div>`,
  });

const forgiveFigure = () =>
  figure({
    name: "forgive",
    todo: "Pick a common mistake to see what cass ran and what it printed",
    kind: "example",
    note: `${provenance} The notes go to stderr, so stdout stays clean JSON. In robot mode a command that still fails prints its JSON error instead.`,
    body: `<div class="fg"><div class="fg-presets" role="group" aria-label="Common mistakes">${corrections
      .map((c, i) => `<button type="button" data-i="${i}" aria-pressed="${i === 0}">${escape(c.label)}</button>`)
      .join("")}</div><div class="fg-out" aria-live="polite" data-out>${forgiveOut(0)}</div></div>`,
  });

const packFigure = () => {
  const [tokens, sessions] = [PACK_TOKENS, PACK_SESSIONS];
  const r = packRows(tokens, sessions, false);
  return figure({
    name: "pack",
    todo: "Change the budget, the session limit and the freshness policy",
    kind: "example",
    note: `${candidates.length} invented candidates in rank order, with invented excerpts and token counts. The omission reasons are the planner's own names; the selection here is simplified. Trust tiers are advisory and never reorder evidence.`,
    body: `<div class="pk"><div class="pk-controls">${range("tokens", "--max-tokens", 1000, 8000, 250, tokens, tokens.toLocaleString("en-US"))}${range("sessions", "--max-sessions", 1, 6, 1, sessions, String(sessions))}${toggle("strict", "Strict freshness, 30 days")}</div><div class="pk-meter" aria-hidden="true"><i data-meter style="width:${((r.used / tokens) * 100).toFixed(1)}%"></i></div><p class="pk-sum" aria-live="polite" data-sum>${r.summary}</p><ol class="pk-list" data-list>${r.list}</ol></div>`,
  });
};

/** The paste-ready AGENTS.md blurb, taken from the README so the two never disagree. */
export const blurb = (() => {
  const m = readme.match(/### Ready-to-paste blurb for AGENTS\.md \/ CLAUDE\.md\s*\n+```\n([\s\S]*?)\n```/);
  if (!m) throw new Error("The README's AGENTS.md blurb was not found");
  return m[1]!.replace(/^ /gm, "");
})();

/** Exit codes, grouped by what an agent should do next. */
const exits: [code: string, meaning: string, act: "ok" | "fix" | "input" | "retry" | "stop" | "kind"][] = [
  ["0", "Success. stdout holds the JSON.", "ok"],
  ["1", "Health check failed; run cass index --full.", "fix"],
  ["2", "Usage error; the hint shows the right syntax.", "input"],
  ["3", "No index or database yet; run cass index --full.", "fix"],
  ["4", "I/O failure, or an unsafe operation refused.", "stop"],
  ["5", "Corruption or maintenance; follow recommended_action.", "fix"],
  ["6", "Required input missing, such as a password.", "input"],
  ["7", "Busy: another process holds the lock. Retry later.", "retry"],
  ["8", "Partial result: some sources failed to sync.", "retry"],
  ["9", "Unknown error; check retryable.", "stop"],
  ["10–14", "Config, sources, SSH and mappings: branch on err.kind.", "kind"],
];
const acts: [act: string, label: string][] = [
  ["ok", "Use the result"],
  ["fix", "Rebuild or repair"],
  ["input", "Fix the call"],
  ["retry", "Retry"],
  ["stop", "Report"],
  ["kind", "Branch on kind"],
];

const contractsBody = () => `<div class="ct"><div class="ct-col"><div class="ct-card"><p class="micro">Exit codes, by what to do next</p><ul class="exits">${exits
  .map(([c, m, a]) => `<li class="x-${a}"><b>${c}</b><span>${escape(m)}</span></li>`)
  .join("")}</ul><ul class="exits-key">${acts.map(([a, l]) => `<li class="x-${a}"><i aria-hidden="true"></i>${l}</li>`).join("")}</ul></div><div class="ct-card"><p class="micro">The same API over MCP</p><p><code>cass serve --stdio --mcp --data-dir DIR</code> keeps one index reader open and answers MCP tool calls, each with a deadline, under a memory cap. <code>cass_search</code> and <code>cass_status</code> are always there. Starting it with <code>--db</code> adds <code>cass_view</code>, <code>cass_view_batch</code> and <code>cass_transcript</code>; <code>--semantic-embedder</code> adds <code>cass_semantic_search</code>.</p></div></div><div class="ct-col"><div class="ct-card"><p class="micro">Every error, one shape</p><pre class="ct-err" tabindex="0"><code>${escape(captured.replay.error.out)}</code></pre><p>Exactly what <code>${escape(captured.version)}</code> prints on a machine with no index yet. For codes 10 and up the number is shared between domains, so agents branch on <code>kind</code>.</p></div><div class="ct-card"><p class="micro">Self-describing</p><ul class="ct-self"><li><code>cass capabilities --json</code><span>Workflows, recoveries, commands, exit codes, settings</span></li><li><code>cass introspect --json</code><span>Every argument and response schema</span></li><li><code>cass robot-docs guide</code><span>A walkthrough written for models</span></li></ul></div></div></div>`;

export const renderRobots = (ref: Refs) =>
  chapterOpen(robots) +
  section({
    ref,
    id: "session",
    eyebrow: "Robot mode",
    title: "From a question to *cited evidence*.",
    kicker: "Four flags cover most of what an agent needs. The figure replays a real session: check readiness, search, read around a hit, build a handoff, recover from an error.",
    more: ["Agent quickstart", "agent-quickstart-robot-mode"],
    body: flagGrid() + replayFigure(),
  }) +
  section({
    ref,
    id: "forgive",
    eyebrow: "Forgiving parser",
    title: "It fixes the flags *agents get wrong*.",
    kicker:
      "Models write `-robot`, `--max_results 5` and `cass find`. When the intent is clear, cass runs the canonical command and prints a teaching note on stderr. Typos within two edits are fixed; `forget` and `upgrade` run only when spelled exactly.",
    more: ["All the corrections", "forgiving-syntax-agent-friendly-parsing"],
    body: forgiveFigure(),
  }) +
  section({
    ref,
    id: "packs",
    eyebrow: "Answer packs",
    title: "Hand over evidence, *with citations*.",
    kicker:
      "`cass pack` turns a question into a bundle of cited excerpts that fits a token budget. It ranks by relevance, freshness and source diversity, and reports what it left out and why.",
    more: ["Answer packs and trust tiers", "structured-output-formats"],
    body: packFigure(),
  }) +
  section({
    ref,
    id: "contracts",
    eyebrow: "Contracts",
    title: "A JSON API that *stays put*.",
    kicker: `${goldens} golden files pin the robot output, so a renamed field fails the test suite before a release. Errors carry one of ${errorKinds} kebab-case kinds to branch on, and the binary describes its own interface.`,
    more: ["Error handling for agents", "error-handling-for-agents"],
    body: contractsBody(),
  }) +
  chapterClose;
