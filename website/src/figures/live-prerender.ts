/**
 * The live demos at build time. The page's demos run cass's engine (website/wasm) in a Web Worker; here the
 * same engine.wasm runs under Bun on the same sample archive, so the page carries each demo's first answer
 * before any script runs, and the browser's engine takes over without changing the markup. That covers the
 * hero's search, the query-language figure, the search-modes figure (one hybrid search with both legs, at
 * cass's K) and the connectors figure (each sample session parsed by the module's connectors).
 *
 * The archive is src/demo-corpus.json when it exists (conversations as cass normalized them, the shape the
 * engine's `index` takes). Until then it is the sample home from capture/sample-home.ts, read by the
 * engine's own connectors (`parse`): every agent there except Codex, whose reader WASI cannot run.
 */
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { brotliCompressSync, constants } from "node:zlib";
import { sampleFiles, writeSampleHome } from "../../capture/sample-home";
import { loadEngineSync, type About, type ConversationIn, type IndexReport, type Mode, type SearchReply } from "../../wasm/engine";
import { bySlug } from "../agents";
import { captured } from "../captured";
import { escape, icon, range, seg } from "../parts";
import { conversationHtml, FIRST, formatsReadout, SAMPLE_ORDER, sampleHtml, tabsHtml, type FormatSample } from "./formats-data";
import { FUSION, fusionHtml, fusionPresets, fusionReadout, fusionRequest } from "./fusion-view";
import { GRAMMAR, grammarPresets, HERO, heroPresets, hitsHtml, parseHtml, readoutHtml, signature, type Demo, type Preset } from "./live-data";

const web = resolve(import.meta.dir, "../..");
export const engineFile = join(web, "wasm/pkg/engine.wasm");
const corpusFile = join(web, "src/demo-corpus.json");

/** The sample home, written to one scratch directory (overwritten each build) and read back as files. */
function sampleHomeFiles() {
  const home = join(tmpdir(), "cass-web-demo-home");
  mkdirSync(home, { recursive: true });
  const since = Date.now() - 1000;
  writeSampleHome(home);
  const files: { path: string; text: string }[] = [];
  const walk = (dir: string) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory()) walk(path);
      // Only this build's files: an earlier version of the sample may have left others behind. By ctime,
      // which writing or re-dating a file sets to now: the sample backdates the Aider history's mtime.
      else if (statSync(path).ctimeMs >= since) files.push({ path: relative(home, path), text: readFileSync(path, "utf8") });
    }
  };
  walk(home);
  return files.sort((a, b) => a.path.localeCompare(b.path));
}

/** Only what `index` reads, so the file the page fetches stays small. */
const slim = (c: ConversationIn): ConversationIn => ({
  agent: c.agent,
  workspace: c.workspace ?? null,
  title: c.title ?? null,
  source_path: c.source_path ?? null,
  started_at: c.started_at ?? null,
  messages: c.messages.map((m) => ({ role: m.role, text: m.text, created_at: m.created_at ?? null, idx: m.idx ?? null })),
});

if (!existsSync(engineFile)) throw new Error(`${engineFile} is missing; run \`bun run wasm\``);
const engineBytes = readFileSync(engineFile);
const engine = loadEngineSync(engineBytes);

function archive(): { conversations: ConversationIn[]; source: string } {
  if (existsSync(corpusFile)) {
    const data = JSON.parse(readFileSync(corpusFile, "utf8")) as ConversationIn[] | { conversations: ConversationIn[] };
    const conversations = Array.isArray(data) ? data : data.conversations;
    if (!Array.isArray(conversations) || !conversations.length || !conversations.every((c) => c.agent && Array.isArray(c.messages)))
      throw new Error(`${corpusFile} is not a list of conversations in the shape the engine's index() takes`);
    return { conversations: conversations.map(slim), source: "src/demo-corpus.json" };
  }
  return { conversations: engine.parse(sampleHomeFiles()).conversations.map(slim), source: "capture/sample-home.ts" };
}

const { conversations, source } = archive();
const indexed: IndexReport = engine.index(conversations);
const about: About = engine.about();

/** Agents in the archive, most conversations first. */
const agentCounts = [...conversations.reduce((m, c) => m.set(c.agent, (m.get(c.agent) ?? 0) + 1), new Map<string, number>())].sort(
  (a, b) => b[1] - a[1] || a[0].localeCompare(b[0]),
);

export interface FirstAnswer {
  q: string;
  mode: Mode;
  limit: number;
  reply: SearchReply;
  /** The result list's items, exactly as the page draws that reply. */
  html: string;
  sig: string;
}
const first = (s: { q: string; mode: Mode; limit: number }): FirstAnswer => {
  const reply = engine.search(s);
  const html = hitsHtml(reply);
  return { ...s, reply, html, sig: signature(html) };
};

/** The search-modes figure's first state: one hybrid search, with both legs, at cass's K. */
const fusionFirst = (() => {
  const reply = engine.search(fusionRequest(FUSION.q, FUSION.k));
  const html = fusionHtml(reply);
  return { ...FUSION, reply, html, sig: signature(html) };
})();

/**
 * The connectors figure's samples: each agent's session files from the sample home, and the conversation cass
 * made of them. For the agents the module's connectors read, that is this engine's `parse` of exactly those
 * files; for Codex and OpenCode, what cass stored at capture time (src/demo-corpus.json).
 */
function formatSamples(): Record<string, FormatSample> {
  const home = new Map(sampleHomeFiles().map((f) => [f.path, f.text]));
  const file = (path: string) => {
    const text = home.get(path);
    if (text === undefined) throw new Error(`The sample home has no ${path}`);
    return { path, text };
  };
  const under = (dir: string) => [...home.keys()].filter((p) => dirname(p) === dir).sort();
  const stored = (path: string) => {
    const c = conversations.find((c) => c.source_path === `~/${path}`);
    if (!c) throw new Error(`${source} holds no conversation from ~/${path}; the connectors figure needs src/demo-corpus.json`);
    return c;
  };
  // OpenCode keeps a session as one file for the session, one per message and one per message part.
  const opencode = () => {
    const session = conversations.find((c) => c.agent === "opencode" && c.title === "Invoice total one cent off");
    if (!session?.source_path) throw new Error("The corpus has no OpenCode session titled “Invoice total one cent off”");
    const main = session.source_path.replace(/^~\//, "");
    const id = main.split("/").at(-1)!.replace(/\.json$/, "");
    const root = ".local/share/opencode/storage";
    const messages = under(`${root}/message/${id}`);
    return [main, ...messages.flatMap((m) => [m, ...under(`${root}/part/${m.split("/").at(-1)!.replace(/\.json$/, "")}`)])];
  };
  const paths: Record<string, string[]> = {
    // Cline keeps the task's title and folder beside the conversation.
    cline: [sampleFiles.cline!, `${dirname(sampleFiles.cline!)}/task_metadata.json`],
    opencode: opencode(),
  };
  const out: Record<string, FormatSample> = {};
  for (const slug of SAMPLE_ORDER) {
    const files = (paths[slug] ?? [sampleFiles[slug]!]).map(file);
    if (slug === "codex" || slug === "opencode") {
      out[slug] = { slug, files, source: "captured", conversation: stored(files[0]!.path) };
      continue;
    }
    const parsed = engine.parse(files);
    const found = parsed.conversations.filter((c) => c.agent === slug);
    if (found.length !== 1) throw new Error(`The engine's connectors read ${found.length} ${slug} conversations from its sample, not 1`);
    const connector = parsed.connectors.find((c) => (c.conversations ?? 0) > 0)?.slug;
    out[slug] = { slug, files, source: "live", conversation: found[0]!, connector };
  }
  return out;
}
const samples = formatSamples();

export const live = {
  about,
  /** What the page fetches for its worker to index. */
  corpus: {
    json: JSON.stringify(conversations),
    source,
    conversations: conversations.length,
    messages: indexed.messages,
    agents: agentCounts.map(([slug]) => slug),
  },
  indexed,
  wasm: {
    bytes: engineBytes.byteLength,
    // About what the CDN sends: Cloudflare's on-the-fly brotli lands near quality 5.
    compressed: brotliCompressSync(engineBytes, { params: { [constants.BROTLI_PARAM_QUALITY]: 5 } }).byteLength,
  },
  hero: first(HERO),
  grammar: first(GRAMMAR),
  fusion: fusionFirst,
  formats: {
    samples,
    /** What the connectors figure fetches: every sample's files, and the conversation the build drew. */
    json: JSON.stringify(samples),
    first: { slug: FIRST, html: conversationHtml(samples[FIRST]!.conversation), sig: signature(conversationHtml(samples[FIRST]!.conversation)) },
  },
  /** The build's engine, for tests that compare the page with fresh answers. */
  search: engine.search,
  parse: engine.parse,
};

const mb = (n: number) => `${(n / 1024 / 1024).toFixed(1)} MB`;
const names = (slugs: string[]) => {
  const n = slugs.map((s) => bySlug.get(s)?.name ?? s);
  return n.length > 1 ? `${n.slice(0, -1).join(", ")} and ${n.at(-1)}` : (n[0] ?? "");
};

/** The badge on engine-backed demos, with what runs behind it. Works without scripts (`<details>`). */
export function rustBadge(what = "This search is") {
  const files = about.cass_sources.map((f) => `<code>${escape(f.replace(/^src\//, ""))}</code>`).join(" ");
  const rows: [string, string][] = [
    ["cass’s own source, compiled in", files],
    ["Search engine", "frankensearch: Quill BM25 bound to cass’s schema and query parser, an f16 vector index, reciprocal rank fusion (k = 60)"],
    ["Embeddings", `cass’s hash embedder, <code>${escape(about.embedder.id)}</code>`],
    ["Redaction", `cass’s ${about.redaction.patterns} secret patterns, applied before anything is indexed`],
    ["Also compiled in", `franken-agent-detection’s ${about.franken_agent_detection.connectors.length} session connectors and the TUI’s ranking modes`],
    [
      "Sample archive",
      `${live.corpus.conversations} sessions, ${live.corpus.messages} messages from ${escape(names(live.corpus.agents))}<span class="rust-here" data-indexed></span>`,
    ],
  ];
  return `<details class="rust"><summary>${icon("engine")}<span>Runs cass’s Rust in your browser</span><svg class="rust-chev" viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg></summary><div class="rust-pop"><p class="rust-lead">${what} cass’s own Rust, compiled to WebAssembly (${mb(live.wasm.compressed)} over the wire) and running in a worker on this page. Nothing you type leaves the tab.</p><dl>${rows
    .map(([k, v]) => `<div><dt>${k}</dt><dd>${v}</dd></div>`)
    .join("")}</dl></div></details>`;
}

const chips = (presets: Preset[], on: string) =>
  presets
    .map((p) => `<button type="button" data-q="${escape(p.q)}" aria-pressed="${p.q === on}"><span class="hs-k">${escape(p.label)}</span><code>${escape(p.q)}</code></button>`)
    .join("");

/** The search instrument both demos share: a query box, examples, the results and the line under them. */
function instrument(demo: Demo, a: FirstAnswer, o: { presets: Preset[]; label: string; placeholder: string; modes: boolean; parse?: boolean; badge?: boolean }) {
  const id = `${demo}-q`;
  const mode = o.modes
    ? seg(
        "mode",
        "Search mode",
        [
          ["lexical", "Lexical"],
          ["semantic", "Semantic"],
          ["hybrid", "Hybrid"],
        ],
        a.mode,
      )
    : "";
  return `<div class="hs" data-live="${demo}" data-mode="${a.mode}" data-limit="${a.limit}" data-sig="${a.sig}" data-messages="${live.corpus.messages}" data-state="idle">
${o.badge ? `<div class="hs-bar"><p class="hs-title"><span class="hs-dots" aria-hidden="true"><i></i><i></i><i></i></span><b>cass</b><span>search</span><span class="hs-arch">${live.corpus.conversations} sessions · ${live.corpus.agents.length} agents</span></p>${rustBadge()}</div>` : ""}
<form class="hs-q" role="search" action="#" data-form><label class="hs-box" for="${id}">${icon("search")}<span class="sr">${escape(o.label)}</span><input id="${id}" type="search" value="${escape(a.q)}" placeholder="${escape(o.placeholder)}" maxlength="160" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="search" aria-controls="${demo}-hits"></label>${mode}</form>
<div class="hs-try" role="group" aria-label="Example searches">${chips(o.presets, a.q)}</div>
${o.parse ? `<dl class="hs-parse" data-parse>${parseHtml(a.reply)}</dl>` : ""}<ol class="hs-hits" id="${demo}-hits" aria-label="Results" data-hits>${a.html}</ol>
<div class="hs-read"><p data-read>${readoutHtml(a.reply)}</p><p class="hs-ms" data-ms><i aria-hidden="true"></i><span data-ms-text>Live on first search</span></p></div>
<p class="sr" role="status" data-status></p><noscript><p class="hs-nojs">These are cass’s real results for the first query. Searching needs JavaScript.</p></noscript></div>`;
}

/** The hero's live search. */
export const heroDemo = () =>
  `<div class="hero-live" data-fig="live">${instrument("hero", live.hero, {
    presets: heroPresets,
    label: "Search the sample archive",
    placeholder: `Search ${live.corpus.messages} messages from ${live.corpus.agents.length} agents…`,
    modes: true,
    badge: true,
  })}</div>`;

/** The search-modes figure's body: one query in all three modes, fused live (figures/fusion.ts). */
export function fusionDemo() {
  const f = live.fusion;
  const show = seg(
    "show",
    "Which list to show",
    [
      ["hybrid", "Hybrid"],
      ["lexical", "Lexical"],
      ["semantic", "Semantic"],
    ],
    "hybrid",
  );
  return `<div class="fx" data-fx data-k="${f.k}" data-sig="${f.sig}" data-state="idle">
<div class="fx-ctl"><form class="fx-q" role="search" action="#" data-form><label class="hs-box" for="fx-q">${icon("search")}<span class="sr">Search the sample archive in all three modes</span><input id="fx-q" type="search" value="${escape(f.q)}" placeholder="Search ${live.corpus.messages} messages in three modes…" maxlength="160" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="search"></label></form>${range("k", "K", 0, 120, 1, f.k, "60 · cass")}</div>
<div class="hs-try fx-try" role="group" aria-label="Example searches">${chips(fusionPresets, f.q)}</div>
<div class="fx-show">${show}</div>
<div class="fx-grid" data-fx-grid data-show="hybrid">${f.html}</div>
<div class="fx-read"><p data-fx-read>${fusionReadout(f.reply)}</p><p class="hs-ms" data-ms><i aria-hidden="true"></i><span data-ms-text>Live on first search</span></p></div>
<p class="sr" role="status" data-status></p><noscript><p class="hs-nojs">This is cass’s real answer for the first query at K = 60. Searching and moving K need JavaScript.</p></noscript></div>`;
}

/** The connectors figure's body: tabs, the first sample drawn, and the line under it (figures/formats.ts). */
export function formatsDemo() {
  const s = live.formats.samples[FIRST]!;
  return `<div class="fmx" data-fmx data-agent="${FIRST}" data-sig="${live.formats.first.sig}" data-version="${escape(captured.version)}" data-state="idle">
<div class="fmx-tabs" role="group" aria-label="Agents with a sample session">${tabsHtml(FIRST)}</div>
<div class="fmx-panel" data-fmx-panel>${sampleHtml(s, captured.version)}</div>
<div class="fx-read fmx-read"><p data-fmx-read>${formatsReadout(s)}</p><p class="hs-ms" data-ms><i aria-hidden="true"></i><span data-ms-text>${s.source === "live" ? "Live on first pick" : `Stored by ${escape(captured.version)}`}</span></p></div>
<p class="sr" role="status" data-status></p><noscript><p class="hs-nojs">This is what cass’s connector made of the first sample. The other agents, and editing the file, need JavaScript.</p></noscript></div>`;
}

/** The query-language figure's body. */
export const grammarDemo = () =>
  instrument("grammar", live.grammar, {
    presets: grammarPresets,
    label: "Query the sample archive",
    placeholder: "Try a phrase, AND, OR, NOT or a wildcard",
    modes: false,
    parse: true,
  });
