import { agents } from "../agents";
import { captured } from "../captured";
import { SAMPLE_ORDER } from "../figures/formats-data";
import { formatsDemo, fusionDemo, grammarDemo, live, rustBadge } from "../figures/live-prerender";
import { escape } from "../layout";
import { chapterClose, chapterOpen, figure, section, specs, spell, type Chapter, type Refs } from "../parts";

export const archive: Chapter = {
  n: 1,
  id: "archive",
  label: "The archive",
  short: "Archive",
  icon: "archive",
  colour: "#7aa2f7",
  title: "The answers are *already on your disk*.",
  thesis:
    "Every coding agent logs what you asked and what it did, each in its own folder and format. cass reads them all into one archive with one index, so last month's fix is milliseconds away, whichever agent wrote it.",
  sections: [
    ["formats", `${spell(agents.length, true)} formats`],
    ["query", "Query syntax"],
    ["modes", "Search modes"],
  ],
  glance: [
    [String(agents.length), "connectors"],
    ["3", "search modes"],
    ["< 60 ms", "engine query"],
    ["0", "session files changed"],
  ],
};

/** How the connectors' agents store sessions, by the format agents.ts names first. */
const storage = (() => {
  const kinds: [name: string, test: (f: string) => boolean, colour: string][] = [
    ["Mixed", (f) => /SQLite/.test(f) && /JSONL/.test(f), "#73daca"],
    ["JSONL", (f) => /JSONL/.test(f), "#cc7722"],
    ["SQLite", (f) => /SQLite/.test(f), "#9370db"],
    ["JSON", (f) => /JSON/.test(f), "#4285f4"],
    ["Other", () => true, "#8088ae"],
  ];
  const counts = kinds.map(([name, , colour]) => ({ name, colour, who: [] as string[] }));
  for (const a of agents) counts[kinds.findIndex(([, test]) => test(a.format))]!.who.push(a.name);
  const order = ["JSONL", "SQLite", "JSON", "Mixed", "Other"];
  return counts.filter((c) => c.who.length).sort((a, b) => order.indexOf(a.name) - order.indexOf(b.name));
})();

/** All 42 connectors at a glance: how their agents store sessions, and where each one looks. */
const overview = () => {
  const kind = new Map(storage.flatMap((k) => k.who.map((name) => [name, k] as const)));
  const sample = new Set(SAMPLE_ORDER);
  const tiles = storage
    .flatMap((k) => agents.filter((a) => kind.get(a.name) === k))
    .map((a) => {
      const k = kind.get(a.name)!;
      const inner = `<span class="cx-name"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><code class="cx-where">${escape(a.where)}</code>`;
      return sample.has(a.slug)
        ? `<li class="cx-live" style="--k:${k.colour};--a:${a.color}"><a href="#fig-formats" data-pick-agent="${a.slug}" title="${escape(`${a.format}. See its sample below`)}">${inner}<span class="cx-s">sample</span></a></li>`
        : `<li style="--k:${k.colour};--a:${a.color}" title="${escape(a.format)}"><div>${inner}</div></li>`;
    })
    .join("");
  return `<div class="cx reveal"><div class="cx-top"><p class="micro">${agents.length} connectors · how their agents store sessions</p><ul class="cx-key">${storage
    .map((k) => `<li style="--k:${k.colour}"><i aria-hidden="true"></i>${escape(k.name === "Mixed" ? "JSONL + SQLite" : k.name)}<b>${k.who.length}</b></li>`)
    .join("")}</ul></div><div class="mix-bar" role="img" aria-label="${escape(storage.map((k) => `${k.who.length} ${k.name}`).join(", "))}">${storage
    .map((k) => `<span style="flex:${k.who.length};--k:${k.colour}"><b>${k.who.length}</b></span>`)
    .join("")}</div><ul class="cx-grid" aria-label="Every connector, and where it looks by default">${tiles}</ul></div>`;
};

/** The three modes, side by side, in the colours the fusion figure draws them in. */
const modes: [cls: string, name: string, tag: string, finds: string, how: string, setup: string][] = [
  ["lx", "Lexical", "", "Exact words, prefixes, phrases, wildcards", "BM25 over the Quill index", "Ready after the first index"],
  ["sm", "Semantic", "", "The same idea in other words", "MiniLM embeddings, computed on your machine", "One 90 MB model, one vector build"],
  ["hy", "Hybrid", "default", "Both, in one ranked list", "Reciprocal rank fusion, K = 60", "Lexical from day one, fused once MiniLM is in"],
];
const modeCards = () =>
  `<ul class="mcards reveal">${modes
    .map(
      ([cls, name, tag, finds, how, setup]) =>
        `<li class="mc-${cls}"><h4><i aria-hidden="true"></i>${name}${tag ? `<span>${tag}</span>` : ""}</h4><p class="mc-finds">${escape(finds)}</p><p class="mc-how">${escape(how)}<span>${escape(setup)}</span></p></li>`,
    )
    .join("")}</ul>`;

/** Each agent's session as written, beside what cass's connector made of it, parsed in the page (figures/formats.ts). */
const formatsFigure = () => {
  const parsed = Object.values(live.formats.samples).filter((s) => s.source === "live").length;
  return figure({
    name: "formats",
    todo: "Pick an agent: its session as written to disk, and what cass makes of it",
    badge: rustBadge("The connectors reading these files are"),
    note: `Sample sessions in each agent's own format. ${spell(parsed, true)} are parsed right here by the connectors cass runs (franken-agent-detection, compiled to WebAssembly): edit a file and it is read again. Codex and OpenCode show what ${captured.version} stored.`,
    body: formatsDemo(),
  });
};

/** The query language, run by cass's own engine on the sample archive (figures/live.ts). */
const searchFigure = () =>
  figure({
    name: "grammar",
    todo: `Write a query, or pick one: ${live.corpus.messages} messages, searched on every keystroke`,
    badge: rustBadge(),
    note: "cass’s own query parser and Quill’s BM25, running in your browser: `NOT` binds tightest, then `AND`, then `OR`, and parentheses group. When a query finds fewer than three messages, cass retries every word as `*word*` on its own.",
    body: grammarDemo(),
  });

/** One query in all three modes, fused by the engine as the reader watches (figures/fusion.ts). */
const fusionFigure = () =>
  figure({
    name: "fusion",
    todo: "Type a query, then move K: two ranked lists, fused live",
    badge: rustBadge("Each search and fusion is"),
    note: "Every rank and score comes from cass’s engine in this tab: its query parser and Quill’s BM25 on the left, its hash embedder on the right (`--embedder hash`: instant, nothing to download), and frankensearch’s `rrf_fuse` in the middle, adding 1 / (K + rank) from each list. `cass models install` swaps in MiniLM, which matches meaning itself.",
    body: fusionDemo(),
  });

export const renderArchive = (ref: Refs) =>
  chapterOpen(archive) +
  section({
    ref,
    id: "formats",
    eyebrow: "Connectors",
    title: `${spell(agents.length, true)} formats, *one schema*.`,
    kicker:
      "Each connector finds its agent's sessions and maps them to one schema: conversations, messages, roles, timestamps and tool calls. A Codex rollout, a Cursor database and an Aider log answer the same query.",
    more: ["How normalization works", "the-normalization-pipeline"],
    body: overview() + formatsFigure(),
  }) +
  section({
    ref,
    id: "query",
    eyebrow: "Search as you type",
    title: "Results on *every keystroke*.",
    kicker:
      "Word prefixes are indexed ahead of time, so `cal` already finds `calculate` and every key reruns the query. Boolean operators, phrases and wildcards work the same in the TUI and in robot mode.",
    more: ["Query language reference", "query-language-reference"],
    body:
      specs([
        ["2–20", "character prefixes indexed"],
        ["4 KiB", "of each message, prefix-indexed"],
        ["< 60 ms", "typical engine query"],
        ["16,384", "terms per wildcard, at most"],
      ]) + searchFigure(),
  }) +
  section({
    ref,
    id: "modes",
    eyebrow: "Search modes",
    title: "Exact words, similar meaning, *or both*.",
    kicker:
      "Hybrid, the default, runs both searches and fuses their rankings: a session both agree on rises to the top, and your own words still find the one phrased differently. Alt+S or `--mode` switches.",
    more: ["Search modes in the docs", "search-modes"],
    body: modeCards() + fusionFigure(),
  }) +
  chapterClose;
