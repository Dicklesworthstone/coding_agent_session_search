import { captured } from "../captured";
import { themes } from "../facts";
import { formula, MODES, rankingRows } from "../figures/ranking-data";
import { escape } from "../layout";
import { chapterClose, chapterOpen, cmd, figure, icon, section, seg, spell, terminal as term, type Chapter, type Refs } from "../parts";

export const terminal: Chapter = {
  n: 3,
  id: "terminal",
  label: "In your terminal",
  short: "Terminal",
  icon: "terminal",
  colour: "#e0af68",
  title: "A search box that *keeps up with you*.",
  thesis:
    "Type cass for a full-screen search interface. Hits arrive as you type, grouped by agent, with up to three lines of context each. Enter opens the whole conversation with Markdown rendered and tool calls folded away.",
  sections: [
    ["screens", "The interface"],
    ["ranking", "Ranking"],
    ["keys", "Keys"],
    ["export", "Export"],
  ],
  glance: [
    ["6", "ranking modes"],
    [String(themes), "themes"],
    ["7", "analytics views"],
    ["1", "file per HTML export"],
  ],
};

const shot = (name: string, w: [number, number], h: [number, number], alt: string, caption: string, sizes: string, cls = "") =>
  `<figure class="shot ${cls} reveal"><a href="/media/${name}-${w[0]}.webp" data-zoom aria-label="Open the full-size screenshot: ${escape(caption)}"><img src="/media/${name}-${w[1]}.webp" srcset="/media/${name}-${w[1]}.webp ${w[1]}w, /media/${name}-${w[0]}.webp ${w[0]}w" sizes="${sizes}" width="${w[1]}" height="${h[1]}" alt="${escape(alt)}" loading="lazy" decoding="async"><span class="zoom" aria-hidden="true">${icon("zoom")}</span></a><figcaption>${escape(caption)}</figcaption></figure>`;

/** Real screenshots only: the TUI on the sample archive, taken by capture/capture.ts. */
const screens = () => `<div class="shots">${shot(
  "tui-detail",
  [1600, 800],
  [940, 470],
  "A Claude Code conversation about a stuck Terraform state lock, open in the detail view: four messages with every “lock” marked, hit 3 of 4 selected, and a find bar at the bottom showing match 1 of 5.",
  "Enter opens the conversation with every hit marked; / searches inside it.",
  "(max-width: 999px) 100vw, 1100px",
  "wide",
)}${shot(
  "tui-search-2",
  [1600, 800],
  [940, 470],
  "A search for “token refresh”: 20 hits in six panes, with an Aider pane and a Claude Code pane side by side, four more panes to the right, and the selected Claude Code conversation in the detail pane.",
  "“token refresh” on the sample archive: 20 hits from six agents, one pane each.",
  "(max-width: 799px) 100vw, 640px",
)}${shot(
  "tui-help",
  [1150, 575],
  [680, 340],
  "The Quick Start dialog: a sketch of the screen's layout, where cass keeps its index and settings, and the agents it reads.",
  "A new archive opens on the Quick Start; F1 brings it back.",
  "(max-width: 799px) 100vw, 460px",
)}${shot(
  "tui-analytics",
  [1600, 800],
  [520, 260],
  "The top of the analytics dashboard for the sample archive: 916.5K API tokens, 270 messages and 26 tool calls, each with a sparkline and its change on the week before, then tokens by agent and by workspace, and tokens per day over 45 days.",
  "Alt+A opens analytics: a dashboard and six more views of tokens, tools, plans and coverage.",
  "(max-width: 999px) 100vw, 1100px",
  "wide",
)}</div>`;

const rankingFigure = () =>
  figure({
    name: "ranking",
    todo: "Pick a mode to re-rank the same eight hits",
    kind: "live",
    note: "The formulas from `src/ui/ranking.rs`, run on eight sample hits: recency = 0.5^(age in days ÷ 14), and relevance is the engine score rescaled so the loaded hits span 0 to 1. Match quality puts exact matches ahead of wildcard ones, so on a set of exact hits it orders like Relevance heavy.",
    body: `<div class="rk">${seg("mode", "Ranking mode", MODES, "balanced")}<p class="rk-formula" aria-live="polite" data-formula>${formula("balanced")}</p><ol class="rk-list" data-list>${rankingRows("balanced")}</ol></div>`,
  });

const keys: [k: string[], what: string][] = [
  [["F3"], "Filter by agent"],
  [["F4"], "Filter by project"],
  [["Shift", "F5"], "Last 24 h, 7 d, 30 d, all"],
  [["F12"], "Cycle the six rankings"],
  [["Alt", "S"], "Lexical, semantic or hybrid"],
  [["Ctrl", "P"], "Command palette"],
  [["Alt", "A"], "Analytics, seven views"],
  [["/"], "Find inside a conversation"],
  [["Ctrl", "Enter"], "Queue a hit; Ctrl+O opens all"],
  [["Ctrl", "E"], "Export as HTML; with Shift, Markdown"],
  [["Alt", "E"], "Bookmark the hit"],
  [["F2"], `Next of ${themes} themes`],
];
const keysBody = () =>
  `<ul class="keys reveal">${keys
    .map(([k, what]) => `<li><span class="caps">${k.map((x) => `<kbd>${escape(x)}</kbd>`).join("<span>+</span>")}</span><span>${escape(what)}</span></li>`)
    .join("")}</ul><p class="keys-note reveal">The ${spell(themes)} themes include high-contrast and colorblind-safe presets. <code>cass tui --inline</code> keeps your scrollback, and <code>--asciicast</code> records a session as a shareable demo.</p>`;

/** The recorded export's own report of what it wrote. */
const exported = (JSON.parse(captured.exportHtml.out) as { exported: { messages_count: number; size_bytes: number } }).exported;

const exportBody = () => `<div class="ex"><div class="ex-card reveal"><p class="micro">One conversation</p>${term(captured.exportHtml, "cass")}<p class="ex-prov">Real output of ${escape(captured.version)}: ${exported.messages_count} messages in one ${Math.round(exported.size_bytes / 1000)} KB file.</p><ul class="ex-facts"><li><b>One file</b><span>Layout, styles and conversation inlined, so it opens straight from disk with no server.</span></li><li><b>Encrypted</b><span><code>--encrypt --password-stdin</code>: AES-256-GCM, a PBKDF2 key of 600,000 iterations, decrypted in the browser.</span></li><li><b>Redacted</b><span>Credentials removed by default; <code>--messages-only</code> keeps just prompts and replies.</span></li></ul></div><div class="ex-card reveal"><p class="micro">A whole archive</p>${cmd("cass pages")}<ul class="ex-facts"><li><b>Deploys</b><span>A searchable static site of your sessions, to GitHub Pages or Cloudflare Pages.</span></li><li><b>Key slots</b><span>AES-256-GCM with Argon2id (64 MiB). Each password or recovery secret wraps the data key in its own slot, so you revoke one without re-encrypting.</span></li><li><b>Fails closed</b><span>The public profile strips usernames, hosts, emails and home paths, and a credential found by the final scan stops the export.</span></li></ul></div></div>`;

export const renderTerminal = (ref: Refs) =>
  chapterOpen(terminal) +
  section({
    ref,
    id: "screens",
    eyebrow: "The interface",
    title: "Every agent, *side by side*.",
    kicker:
      "Each agent gets its own color, so a mixed list reads at a glance. Built on FrankenTUI, it holds a fixed frame budget and trims borders and animation on its own to stay responsive under load. On a first run it indexes in the background, and search goes live the moment that lands.",
    more: ["Keyboard reference", "complete-keyboard-reference"],
    body: screens(),
  }) +
  section({
    ref,
    id: "ranking",
    eyebrow: "Ranking",
    title: "Six ways to *order the same hits*.",
    kicker:
      "F12 cycles the ranking. The blended modes mix the engine's relevance score with a recency factor that halves every 14 days, so “what was I doing last week” and “the best explanation of this” are one key apart.",
    more: ["Ranking and scoring", "ranking-scoring-explained"],
    body: rankingFigure(),
  }) +
  section({
    ref,
    id: "keys",
    eyebrow: "Keys",
    title: "The keys *worth learning first*.",
    more: ["Every key", "complete-keyboard-reference"],
    body: keysBody(),
  }) +
  section({
    ref,
    id: "export",
    eyebrow: "Export",
    title: "Share a session as *one HTML file*.",
    kicker:
      "Ctrl+E on a conversation, or `cass export-html`, writes one page with dark and light themes, folded tool calls and its own search box. `cass pages` publishes a whole archive as a searchable static site, encrypted on request.",
    more: ["HTML export", "html-session-export"],
    body: exportBody(),
  }) +
  chapterClose;
