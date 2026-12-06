/**
 * The live demos at build time. The page's search demos run cass's engine (website/wasm) in a Web Worker;
 * here the same engine.wasm runs under Bun on the same sample archive, so the page carries each demo's
 * first answer before any script runs, and the browser's engine takes over without changing the markup.
 *
 * The archive is src/demo-corpus.json when it exists (conversations as cass normalized them, the shape the
 * engine's `index` takes). Until then it is the sample home from capture/sample-home.ts, read by the
 * engine's own connectors (`parse`): every agent there except Codex, whose reader WASI cannot run.
 */
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative, resolve } from "node:path";
import { brotliCompressSync, constants } from "node:zlib";
import { writeSampleHome } from "../../capture/sample-home";
import { loadEngineSync, type About, type ConversationIn, type IndexReport, type Mode, type SearchReply } from "../../wasm/engine";
import { bySlug } from "../agents";
import { escape, icon, seg } from "../parts";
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
      // Only this build's files: an earlier version of the sample may have left others behind.
      else if (statSync(path).mtimeMs >= since) files.push({ path: relative(home, path), text: readFileSync(path, "utf8") });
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
  /** The build's engine, for tests that compare the page with fresh answers. */
  search: engine.search,
};

const mb = (n: number) => `${(n / 1024 / 1024).toFixed(1)} MB`;
const names = (slugs: string[]) => {
  const n = slugs.map((s) => bySlug.get(s)?.name ?? s);
  return n.length > 1 ? `${n.slice(0, -1).join(", ")} and ${n.at(-1)}` : (n[0] ?? "");
};

/** The badge on engine-backed demos, with what runs behind it. Works without scripts (`<details>`). */
export function rustBadge() {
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
  return `<details class="rust"><summary>${icon("engine")}<span>Runs cass’s Rust in your browser</span><svg class="rust-chev" viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg></summary><div class="rust-pop"><p class="rust-lead">This search is cass’s own Rust, compiled to WebAssembly (${mb(live.wasm.compressed)} over the wire) and running in a worker on this page. Nothing you type leaves the tab.</p><dl>${rows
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
${o.badge ? `<div class="hs-bar"><p class="hs-title"><span class="hs-dots" aria-hidden="true"><i></i><i></i><i></i></span><b>cass</b><span>search</span><span class="hs-arch">${live.corpus.conversations} sample sessions · ${live.corpus.agents.length} agents</span></p>${rustBadge()}</div>` : ""}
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

/** The query-language figure's body. */
export const grammarDemo = () =>
  instrument("grammar", live.grammar, {
    presets: grammarPresets,
    label: "Query the sample archive",
    placeholder: "Try a phrase, AND, OR, NOT or a wildcard",
    modes: false,
    parse: true,
  });
