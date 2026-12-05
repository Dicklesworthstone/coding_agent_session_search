import { agents } from "../agents";
import { commits, firstCommit, fuzzTargets, goldens, migrations, testFiles } from "../facts";
import { scenarioDetail, scenarios } from "../figures/recovery-data";
import { escape } from "../layout";
import { chapterClose, chapterOpen, figure, icon, section, type Chapter, type Refs } from "../parts";

export const engine: Chapter = {
  n: 6,
  id: "engine",
  label: "The engine",
  short: "Engine",
  icon: "engine",
  colour: "#bb9af7",
  title: "History in SQLite, *indexes on demand*.",
  thesis:
    "Conversations live in a SQLite database written by FrankenSQLite, a SQLite engine in Rust. The search index and the vectors are derived from it, so when one is missing, stale or damaged, cass rebuilds it from the archive in the background. No conversation depends on an index surviving.",
  sections: [
    ["pipeline", "Architecture"],
    ["recovery", "Self-repair"],
    ["suite", "The Franken suite"],
    ["receipts", "Receipts"],
  ],
  glance: [
    ["1", "source of truth: SQLite"],
    [String(migrations), "schema migrations"],
    ["2", "index generations kept"],
    [String(fuzzTargets), "fuzz targets"],
  ],
};

const stages: [title: string, lib: string, lines: string[]][] = [
  ["Sources", "franken_agent_detection", [`${agents.length} connectors find and parse local sessions`, "SSH mirrors from your other machines"]],
  ["Archive", "frankensqlite", ["The source of truth: conversations, messages, provenance", `WAL mode, ${migrations} versioned migrations, secrets already redacted`]],
  ["Indexes", "frankensearch", ["Quill BM25 with prefix and Unicode terms", "Optional MiniLM vectors, fused with RRF", "Rebuilt from the archive, published atomically"]],
  ["Interfaces", "FrankenTUI", ["The terminal UI", "Robot CLI and an MCP server", "HTML and Pages exports"]],
];

const pipeline = () =>
  `<ol class="pl reveal">${stages
    .map(
      ([t, lib, lines], i) =>
        `<li style="--i:${i}"><p class="micro">${String(i + 1).padStart(2, "0")} · ${escape(lib)}</p><h4>${escape(t)}</h4><ul>${lines.map((l) => `<li>${escape(l)}</li>`).join("")}</ul></li>`,
    )
    .join("")}</ol><p class="pl-note reveal">The archive is the only part that has to survive. cass removes conversations from it only on your command: <code>forget --apply</code>, or excluding an agent with <code>sources agents exclude</code>.</p>`;

const recoveryFigure = () =>
  figure({
    name: "recovery",
    todo: "Pick a failure to see how cass handles it",
    kind: "example",
    note: "Where the sample archive could reproduce a case, the output shown is real; the others state the documented result. Every repair path rebuilds derived data from the archive, and corrupt artifacts are quarantined for inspection, not deleted.",
    body: `<div class="rc"><div class="rc-tabs" role="group" aria-label="Failure">${scenarios
      .map((s, i) => `<button type="button" data-s="${s.id}" aria-pressed="${i === 0}">${escape(s.label)}</button>`)
      .join("")}</div><div class="rc-detail" aria-live="polite" data-detail>${scenarioDetail(scenarios[0]!)}</div></div>`,
  });

const suite: [name: string, repo: string, what: string][] = [
  ["frankensqlite", "frankensqlite", "A SQLite engine in Rust with concurrent writers. It reads the stock SQLite files that Cursor and OpenCode write."],
  ["frankensearch", "frankensearch", "Lexical BM25, semantic embeddings, RRF fusion and reranking in one library, with a pure-Rust MiniLM."],
  ["franken_agent_detection", "franken_agent_detection", `Finds and parses sessions from ${agents.length} coding agents.`],
  ["FrankenTUI", "frankentui", "The terminal UI framework: Elm-style updates, frame budgets and diffed rendering."],
  ["asupersync", "asupersync", "The async runtime, with structured concurrency."],
  ["toon", "toon_rust", "A token-efficient encoding for robot output, selected with --robot-format toon."],
];

const suiteBody = () =>
  `<ul class="su reveal">${suite
    .map(
      ([n, r, w]) =>
        `<li><a href="https://github.com/Dicklesworthstone/${r}"><strong>${escape(n)}</strong><span>${escape(w)}</span><span class="su-go" aria-hidden="true">${icon("out")}</span></a></li>`,
    )
    .join("")}</ul>`;

const receipts = () => {
  const items: [n: string, label: string, note: string][] = [
    [commits.toLocaleString("en-US") + "+", "commits", `Since ${firstCommit}, in the open.`],
    [String(testFiles), "integration test files", "Connectors, search, robot output, TUI snapshots, crash recovery."],
    [String(goldens), "golden files", "The exact JSON and docs agents read."],
    [String(fuzzTargets), "fuzz targets", "The CLI parser, query parser, connectors, redaction and decryption."],
  ];
  return `<ul class="rx reveal">${items.map(([n, l, note]) => `<li><b>${escape(n)}</b><strong>${escape(l)}</strong><span>${escape(note)}</span></li>`).join("")}</ul>`;
};

export const renderEngine = (ref: Refs) =>
  chapterOpen(engine) +
  section({
    ref,
    id: "pipeline",
    eyebrow: "Architecture",
    title: "From session files *to answers*.",
    kicker:
      "Discovery and parsing run in parallel across your CPU cores. New messages are written to SQLite first and indexed second, so the index can always be rebuilt from the archive.",
    more: ["Architecture and engineering", "architecture-engineering"],
    body: pipeline(),
  }) +
  section({
    ref,
    id: "recovery",
    eyebrow: "Self-repair",
    title: "What happens *when something breaks*.",
    kicker:
      "Every index publish is one atomic swap, and the previous generation stays for a one-step rollback. Repairs that need judgment go through `cass doctor`, which applies only the plan whose fingerprint you approved.",
    more: ["Index resilience and recovery", "index-resilience-recovery"],
    body: recoveryFigure(),
  }) +
  section({
    ref,
    id: "suite",
    eyebrow: "The Franken suite",
    title: "Built on *its own libraries*.",
    kicker: "cass is the main user of a set of Rust libraries by the same author. Each is a separate project you can use on its own.",
    body: suiteBody(),
  }) +
  section({
    ref,
    id: "receipts",
    eyebrow: "Receipts",
    title: "Numbers from *the repository itself*.",
    kicker:
      "Recounted each time this site is built. Releases ship checksummed binaries for Linux x86_64 and ARM64, Apple Silicon and Windows.",
    body: receipts(),
  }) +
  chapterClose;
