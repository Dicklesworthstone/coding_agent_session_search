import { agents } from "../agents";
import { captured, provenance } from "../captured";
import { corpus } from "../figures/corpus";
import { sampleDetail, samples } from "../figures/formats-data";
import { fusionMeta, fusionRows } from "../figures/fusion-data";
import { parseInfo } from "../figures/query";
import { DEFAULT_QUERY, demoAgents, index, renderResults, status, suggestions } from "../figures/results";
import { escape } from "../layout";
import { chapterClose, chapterOpen, figure, range, section, seg, specs, spell, toggle, type Chapter, type Refs } from "../parts";

export const archive: Chapter = {
  n: 1,
  id: "archive",
  label: "The archive",
  short: "Archive",
  icon: "archive",
  colour: "#7aa2f7",
  title: "The answers are *already on your disk*.",
  thesis:
    "Every coding agent writes down what you asked and what it did, each in its own folder and format. Last month's fix might sit in a Codex rollout, a Cursor SQLite database or an Aider Markdown log. cass reads all of them into one archive and one index.",
  sections: [
    ["formats", "Thirty-five formats"],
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

const storageBar = () =>
  `<div class="mix reveal"><p class="micro">How the ${agents.length} agents store their sessions</p><div class="mix-bar" role="img" aria-label="${escape(storage.map((k) => `${k.who.length} ${k.name}`).join(", "))}">${storage
    .map((k) => `<span style="flex:${k.who.length};--k:${k.colour}"><b>${k.who.length}</b></span>`)
    .join("")}</div><ul class="mix-key">${storage
    .map(
      (k) =>
        `<li style="--k:${k.colour}"><strong><i aria-hidden="true"></i>${escape(k.name === "Mixed" ? "JSONL and SQLite" : k.name)}</strong><span>${escape(k.who.slice(0, 3).join(", "))}${k.who.length > 3 ? ` and ${k.who.length - 3} more` : ""}</span></li>`,
    )
    .join("")}</ul></div>`;

const modes: [name: string, tag: string, rows: [string, string][]][] = [
  ["Lexical", "", [["Finds", "Exact words, prefixes, phrases and wildcards"], ["How", "BM25 over the Quill index"], ["Needs", "Nothing; always available"]]],
  ["Semantic", "", [["Finds", "The same idea in other words"], ["How", "MiniLM embeddings, computed on your machine"], ["Needs", "An opt-in 90 MB model and its vectors"]]],
  ["Hybrid", "default", [["Finds", "Both, in one ranked list"], ["How", "Reciprocal rank fusion, K = 60"], ["Needs", "Runs lexical alone without the model, and says so"]]],
];
const modeCards = () =>
  `<ul class="modes reveal">${modes
    .map(
      ([name, tag, rows]) =>
        `<li${tag ? ' class="on"' : ""}><h4>${name}${tag ? `<span>${tag}</span>` : ""}</h4><dl>${rows.map(([k, v]) => `<div><dt>${k}</dt><dd>${escape(v)}</dd></div>`).join("")}</dl></li>`,
    )
    .join("")}</ul>`;

const formatsFigure = () => {
  const list = agents
    .map(
      (a) =>
        `<li><button type="button" data-agent="${a.slug}" aria-pressed="${a.slug === "claude_code"}" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span><span class="name">${escape(a.name)}</span>${samples[a.slug] ? '<span class="has" title="Real sample"></span>' : ""}</button></li>`,
    )
    .join("");
  return figure({
    name: "formats",
    todo: "Pick an agent to see where it keeps sessions and what cass stores",
    kind: "example",
    note: `${provenance} \`cass capabilities --json\` lists the connectors in your build.`,
    body: `<div class="fmt"><div class="fmt-list"><p class="micro">${agents.length} connectors · <span class="has-key"></span> with a real sample</p><ul role="list">${list}</ul></div><div class="fmt-detail" aria-live="polite" data-detail>${sampleDetail("claude_code")}</div></div>`,
  });
};

/** The query language on invented sessions, searched in the browser. */
const searchFigure = () => {
  const r = index.search(DEFAULT_QUERY);
  const chips = demoAgents
    .slice(0, 6)
    .map((a) => `<button type="button" data-agent="${a.slug}" aria-pressed="false" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</button>`)
    .join("");
  return figure({
    name: "search",
    todo: `Type a query, or pick an example, to search ${corpus.length} invented sessions`,
    kind: "live",
    note: "A small BM25 index in this page, over sessions written for it. It follows cass's query grammar: `NOT` binds tightest, then `AND`, then `OR`, and parentheses group. It is not cass's engine; cass runs Quill, and expands suffix and substring wildcards over the term dictionary, at most 16,384 terms per pattern.",
    body: `<div class="win sx"><form class="win-search" role="search" action="#" data-search><label class="win-label" for="demo-q">Query</label><input id="demo-q" type="search" value="${escape(DEFAULT_QUERY)}" autocomplete="off" spellcheck="false" maxlength="120" aria-describedby="demo-status"></form><div class="win-try" role="group" aria-label="Example queries">${suggestions
      .map(([q, shows]) => `<button type="button" data-q="${escape(q)}" title="${escape(shows)}">${escape(q)}</button>`)
      .join("")}</div><dl class="sx-parse" data-parse>${parseInfo(r)}</dl><div class="win-chips" role="group" aria-label="Filter by agent"><button type="button" data-agent="" aria-pressed="true">All agents</button>${chips}</div><div class="win-results" data-results tabindex="0" aria-label="Results">${renderResults(r)}</div><div class="win-status"><span id="demo-status" data-status aria-live="polite">${status(r)}</span><span data-ms>BM25 in your browser</span></div></div>`,
  });
};

const fusionFigure = () =>
  figure({
    name: "fusion",
    todo: "Switch modes and move K to see how the two lists combine",
    kind: "example",
    note: `Each list contributes 1 / (K + rank) for every result it holds; cass uses K = 60. The sessions and their ranks in the table are illustrative. With the model switched off, the output shown is real: ${captured.version} on the sample archive, which has no model installed.`,
    body: `<div class="fu"><div class="fu-controls">${seg(
      "mode",
      "Search mode",
      [
        ["lexical", "Lexical"],
        ["semantic", "Semantic"],
        ["hybrid", "Hybrid"],
      ],
      "hybrid",
    )}${range("k", "K", 1, 120, 1, 60, "60 (cass)")}${toggle("model", "MiniLM installed", true)}</div><p class="fu-q"><span class="micro">Query</span><code>login keeps failing after the token expires</code></p><div class="fu-table" data-table>${fusionRows("hybrid", 60, true)}</div><div class="fu-meta" data-meta>${fusionMeta("hybrid", true)}</div></div>`,
  });

export const renderArchive = (ref: Refs) =>
  chapterOpen(archive) +
  section({
    ref,
    id: "formats",
    eyebrow: "Connectors",
    title: `${spell(agents.length, true)} formats, *one schema*.`,
    kicker:
      "Each connector finds its agent's sessions and maps them to one schema: conversations, messages, roles, timestamps and tool calls. Session files are only ever read.",
    more: ["How normalization works", "the-normalization-pipeline"],
    body: storageBar() + formatsFigure(),
  }) +
  section({
    ref,
    id: "query",
    eyebrow: "Search as you type",
    title: "Results on *every keystroke*.",
    kicker:
      "Word prefixes are indexed ahead of time, so `cal` already finds `calculate` and the TUI can rerun the query on every key. Boolean operators, phrases and wildcards work the same in the TUI and in robot mode.",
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
      "Semantic search is opt-in: `cass models install` downloads the model once and `cass index --semantic` builds the vectors. Alt+S in the TUI, or `--mode` in robot mode, switches between the three.",
    more: ["Search modes in the docs", "search-modes"],
    body: modeCards() + fusionFigure(),
  }) +
  chapterClose;
