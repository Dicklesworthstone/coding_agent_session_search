import { agents } from "./agents";
import { archive, renderArchive } from "./chapters/archive";
import { engine, renderEngine } from "./chapters/engine";
import { fleet, renderFleet } from "./chapters/fleet";
import { privacy, renderPrivacy } from "./chapters/privacy";
import { blurb, renderRobots, robots } from "./chapters/robots";
import { renderTerminal, terminal } from "./chapters/terminal";
import { captured } from "./captured";
import { install, secretPatterns, themes, version } from "./facts";
import { escape } from "./layout";
import { heroDemo } from "./figures/live-prerender";
import { cmd, icon, quantity, spell, type Refs } from "./parts";
import { converge, ilArchive, ilEngine, ilFleet, ilRedact, ilRobot } from "./visuals";

export const chapters = [archive, robots, terminal, fleet, privacy, engine];

export const homeNav = chapters
  .map((c) => `<a href="#${c.id}" data-spy="${c.id}" style="--chapter:${c.colour}"><span class="dot" aria-hidden="true"></span>${c.short}</a>`)
  .join("");

const stats: [n: string, label: string, note: string, to: string][] = [
  [String(agents.length), "agent formats", "JSONL, SQLite, Markdown and JSON, read in place.", "#formats"],
  ["< 60 ms", "engine query", "Fast enough to rerun on every keystroke.", "#query"],
  ["3", "search modes", "Exact words, similar meaning, or both fused.", "#modes"],
  [String(secretPatterns), "secret patterns", "Scrubbed before anything is indexed.", "#redact"],
  ["0", "servers to run", "Index, search and embeddings stay local.", "#network"],
];

const hero = () => `
<section class="hero" aria-labelledby="hero-title"><div class="glow" aria-hidden="true"></div><div class="wrap hero-grid"><div class="hero-copy">
<p class="pill"><span class="dot on" aria-hidden="true"></span>Open source<i></i><span class="v">v${escape(version)}</span><i class="os"></i><span class="os">Linux · macOS · Windows</span></p>
<h1 class="d1" id="hero-title"><span>Every coding agent’s history,</span> <em class="g">in one search.</em></h1>
<p class="lede">cass indexes the sessions Claude Code, Codex, Cursor, Gemini CLI, Aider and ${agents.length - 5} other coding agents leave on your disk, and finds any of them in milliseconds as you type. Your agents search the same index as JSON or over MCP. Nothing leaves your machine.</p>
<div class="cta"><a class="btn go" href="#install">Install cass${icon("down")}</a><a class="btn" href="#tour">See it work${icon("right")}</a></div>
${cmd(install.brew, "Homebrew")}
</div>${heroDemo()}</div></section>
<div class="wrap"><ul class="stats">${stats
  .map(([n, label, note, to]) => `<li><a href="${to}"><b>${quantity(n)}</b><strong>${escape(label)}</strong><span>${escape(note)}</span></a></li>`)
  .join("")}</ul></div>`;

/** Where the numbered markers sit on the real screenshot, in percent of its width and height. */
const callouts: [x: number, y: number, title: string, text: string][] = [
  [10.5, 5.9, "The query", "Results refresh on every keystroke. The line above names the theme, the search mode (Hybrid) and the ranking (Standard)."],
  [38.8, 8.3, "Filters", "Agent, workspace, time and source, each a function key away (F3 to F11)."],
  [33.6, 17.9, "One pane per agent", "20 hits in 6 panes, each in its agent’s color; “+4” marks four more panes to the right."],
  [85, 56, "The conversation", "The selected hit, with Messages, Snippets, Raw and JSON tabs. Enter opens it full screen."],
  [96.6, 96.4, "The status line", "20 results loaded in 30 ms, beside index health, view density and the active mode and ranking."],
];

/** A real screenshot of the whole TUI (capture/capture.ts), with its parts numbered. */
const tour = () => `
<section class="tour" id="tour" aria-labelledby="tour-title"><div class="wrap"><div class="tour-head reveal"><p class="kick"><span class="dot on" aria-hidden="true"></span>The terminal UI</p><h2 class="d2" id="tour-title">Six agents’ answers, <em class="g">one screen</em>.</h2><p class="lede">A real screenshot of ${escape(captured.version)} searching a sample archive of ${captured.archive.conversations} sessions for <code>lock</code>: 20 hits from six agents in 30 ms. Type <code>cass</code> to open it.</p></div>
<div class="tour-grid"><figure class="tour-shot reveal"><a href="/media/tui-search-1600.webp" data-zoom data-alt="The whole cass screen searching for “lock”." aria-label="Open the screenshot full size"><img src="/media/tui-search-1600.webp" srcset="/media/tui-search-800.webp 800w, /media/tui-search-1600.webp 1600w" sizes="(max-width: 1099px) 100vw, 860px" width="1600" height="940" alt="The cass terminal interface searching for “lock”: a search bar and filter chips at the top, a Claude Code pane and a Cline pane of results with four more panes to the right, the selected conversation in a detail pane on the right, and a status line at the bottom." loading="lazy" decoding="async">${callouts
  .map(([x, y], i) => `<span class="pin" style="left:${x}%;top:${y}%" aria-hidden="true">${i + 1}</span>`)
  .join("")}<span class="zoom" aria-hidden="true">${icon("zoom")}</span></a></figure>
<ol class="tour-key reveal">${callouts.map(([x, y, t, text], i) => `<li style="--x:${x};--y:${y}">${tourCrop(i + 1)}<span class="pin" aria-hidden="true">${i + 1}</span><div><strong>${escape(t)}</strong><p>${escape(text)}</p></div></li>`).join("")}</ol></div></div></section>`;

/**
 * On a phone the whole screenshot is too small to read, so each callout also shows the same image at a
 * readable scale, centered on its marker (home.css). It opens the full screenshot, like the one above;
 * that link is the one assistive technology and the keyboard use, so this copy is hidden from both.
 */
const tourCrop = (n: number) =>
  `<a class="tk-crop" href="/media/tui-search-1600.webp" data-zoom data-alt="The whole cass screen searching for “lock”." tabindex="-1" aria-hidden="true"><img src="/media/tui-search-1600.webp" width="1600" height="940" alt="" loading="lazy" decoding="async"><span class="pin">${n}</span></a>`;

const cards: { to: string; colour: string; label: string; title: string; text: string; tags: string[]; art: string }[] = [
  {
    to: "#archive",
    colour: archive.colour,
    label: "The archive",
    title: `${agents.length} agents, one archive`,
    text: "Connectors read each agent’s sessions in place and map them to one schema of conversations, messages, roles and tool calls.",
    tags: ["cass index", "cass capabilities"],
    art: ilArchive(),
  },
  {
    to: "#agents",
    colour: robots.colour,
    label: "For agents",
    title: "JSON your agents can rely on",
    text: "Every command speaks JSON, with stable exit codes and errors that name the fix. The same index also runs as an MCP server.",
    tags: ["--robot", "cass pack"],
    art: ilRobot(),
  },
  {
    to: "#terminal",
    colour: terminal.colour,
    label: "In your terminal",
    title: "Results on every keystroke",
    text: `One pane per agent, the whole conversation a key away, six rankings and ${spell(themes)} themes.`,
    tags: ["cass", "F12 ranking"],
    art: `<img class="il shot" src="/media/tui-search-crop-640.webp" width="640" height="384" alt="" loading="lazy" decoding="async">`,
  },
  {
    to: "#fleet",
    colour: fleet.colour,
    label: "Every machine",
    title: "Your laptop, desk and servers",
    text: "cass pulls sessions from your other machines over SSH, records where each came from and rewrites paths so links open here.",
    tags: ["cass sources setup"],
    art: ilFleet(),
  },
  {
    to: "#privacy",
    colour: privacy.colour,
    label: "Private by default",
    title: "Secrets never reach the index",
    text: `${spell(secretPatterns, true)} patterns strip keys and tokens before indexing. Nothing leaves the machine unless you send it.`,
    tags: ["redaction", "cass forget"],
    art: ilRedact(),
  },
  {
    to: "#engine",
    colour: engine.colour,
    label: "The engine",
    title: "Indexes that rebuild themselves",
    text: "Conversations live in SQLite. The search index and vectors derive from it, and cass rebuilds them in the background whenever one goes missing or gets damaged.",
    tags: ["cass doctor", "atomic swap"],
    art: ilEngine(),
  },
];

/**
 * "Why not just grep?": what cass does beside the two things people already reach for. Every cell must hold
 * for the tool as it ships; the comment on each row says where cass's claim is documented.
 * A cell is a check, a cross, a short note (partly, or in its own way), or a check with a note.
 */
type Cell = boolean | string | [true, string];
const why: { need: string; grep: Cell; own: Cell; cass: Cell }[] = [
  // README "Supported agents" / src/connectors (agents.ts). grep reads text; Cursor, OpenCode and others keep SQLite.
  { need: "Every agent’s sessions in one search", grep: "text files only", own: "its own only", cass: [true, `${agents.length} formats`] },
  // README "Instant Search (Sub-60ms Latency)": search-as-you-type, BM25 ranking. Resume pickers list sessions by date.
  { need: "Ranked results as you type", grep: false, own: "newest first", cass: [true, "< 60 ms"] },
  // README "Optional Semantic Search (Local by Default)": hybrid is the default intent; MiniLM runs locally.
  { need: "Finds it in other words", grep: false, own: false, cass: [true, "hybrid search"] },
  // README robot mode (--robot JSON on every command) and `cass serve --stdio --mcp`. rg prints matches as JSON.
  { need: "JSON and MCP for your agents", grep: "rg --json", own: false, cass: [true, "--robot · MCP"] },
  // README "Secret Redaction at Index Time": CASS_INDEX_REDACTION=full by default.
  { need: "Pasted keys scrubbed from results", grep: false, own: false, cass: [true, `${secretPatterns} patterns`] },
  // README "Remote Sources": SSH/rsync sync with provenance.
  { need: "Sessions from your other machines", grep: "this machine", own: "this machine", cass: [true, "over SSH"] },
  // README raw mirror: "agent harnesses can prune their own logs"; cass "never retires the only copy of a session
  // whose provider has since deleted it", and "disappearing source files do not erase the preserved canonical history".
  { need: "Keeps sessions the agent deletes", grep: false, own: false, cass: [true, "archived"] },
];

function cell(c: Cell, us = false) {
  const attrs = `role="cell"${us ? ' class="us"' : ""}`;
  if (c === true) return `<td ${attrs}><span class="m yes">${icon("check")}<span class="sr">Yes</span></span></td>`;
  if (c === false) return `<td ${attrs}><span class="m no">${icon("close")}<span class="sr">No</span></span></td>`;
  if (typeof c === "string") return `<td ${attrs}><span class="m note">${escape(c)}</span></td>`;
  return `<td ${attrs}><span class="m yes">${icon("check")}<span class="sr">Yes:</span></span><span class="m-say">${escape(c[1])}</span></td>`;
}

const whyCass = () => `
<div class="why" id="why"><div class="why-head reveal"><p class="kick small"><span class="dot on" aria-hidden="true"></span>Why cass</p><h3 class="d3" id="why-title">Why not just <em class="g">grep</em>?</h3><p class="why-lede">grep reads the files you point it at. Each agent’s history shows only its own sessions. cass keeps every session from every agent and machine in one private index, ranked and searchable by meaning.</p><p class="why-aside">Keep <code>grep</code> for a string in a file you already know. Reach for <code>cass</code> when an agent solved it once and you can’t remember which, or when.</p></div>
<div class="why-table reveal"><table role="table" aria-labelledby="why-title"><thead role="rowgroup"><tr role="row"><th scope="col" role="columnheader"><span class="sr">What you need</span></th><th scope="col" role="columnheader"><code>grep -r</code><small>over the agents’ folders</small></th><th scope="col" role="columnheader">Each agent’s history<small><code>claude --resume</code>, <code>codex resume</code></small></th><th scope="col" role="columnheader" class="us"><span class="why-logo">${icon("search")}cass</span><small>every agent, one index</small></th></tr></thead><tbody role="rowgroup">${why
  .map((r) => `<tr role="row"><th scope="row" role="rowheader">${escape(r.need)}</th>${cell(r.grep)}${cell(r.own)}${cell(r.cass, true)}</tr>`)
  .join("")}</tbody></table></div></div>`;

const overview = () => `
<section class="ov" aria-labelledby="ov-title"><div class="wrap"><div class="ov-head"><div class="ov-intro reveal"><p class="kick"><span class="dot on" aria-hidden="true"></span>What you get</p><h2 class="d2" id="ov-title">Six parts, <em class="g">one archive</em>.</h2><p class="lede">Every agent’s sessions flow into one index on your machine. You read it in the terminal; your agents read it as JSON or over MCP; anyone you send an HTML export can read one conversation.</p></div>
<figure class="ov-map reveal" data-offscreen>${converge()}<figcaption class="cv-cap"><span class="micro">Read it as</span><b>Terminal UI</b><b>Robot JSON</b><b>MCP server</b><b>HTML export</b></figcaption></figure></div><ul class="ov-grid">${cards
  .map(
    (c) =>
      `<li class="reveal" style="--chapter:${c.colour}"><a href="${c.to}"><div class="ov-art">${c.art}</div><div class="ov-text"><p class="micro">${escape(c.label)}</p><h3>${escape(c.title)}</h3><p>${escape(c.text)}</p><ul class="ov-tags">${c.tags.map((t) => `<li><code>${escape(t)}</code></li>`).join("")}</ul></div></a></li>`,
  )
  .join("")}</ul>${whyCass()}</div></section>`;

const tabs: [id: string, label: string, body: string, note: string][] = [
  ["unix", "macOS and Linux", cmd(install.curl), "Installs the latest release to ~/.local/bin and verifies its checksum. Add --version to pin a release."],
  ["brew", "Homebrew", cmd(install.brew), "Apple Silicon Macs and Linux. Upgrade later with brew upgrade cass."],
  ["windows", "Windows", `${cmd(install.scoop, "Scoop")}${cmd(install.powershell, "PowerShell")}`, "64-bit Windows. Scoop keeps cass up to date; the PowerShell script installs the latest release and verifies it."],
];

const steps: [cmd: string, what: string][] = [
  ["cass", "Opens the terminal UI and builds the first index in the background. Search goes live the moment it lands, with no restart."],
  ['cass search "database is locked" --robot --limit 5', "The same index as JSON, for scripts and agents."],
  ["cass sources setup", "Finds your other machines in your SSH config and pulls in their sessions."],
  ["cass models install", "Adds semantic search: a one-time 90 MB MiniLM download, then cass index --semantic builds the vectors."],
];

const close = (ref: Refs) => `
<section class="install" id="install" aria-labelledby="install-title"><div class="wrap"><div class="install-head reveal"><p class="kick"><span class="dot on" aria-hidden="true"></span>Install</p><h2 class="d2" id="install-title">One line, <em class="g">then type</em>.</h2><p class="lede">Prebuilt, checksummed binaries for Linux x86_64 and ARM64, Apple Silicon and Windows. Install, type <code>cass</code>, and the first index builds while you look around.</p></div>
<div class="install-grid"><div class="tabs reveal" data-tabs><div class="tablist" role="tablist" aria-label="Platform">${tabs
  .map(([id, label], i) => `<button type="button" role="tab" id="tab-${id}" aria-controls="panel-${id}" aria-selected="${i === 0}" tabindex="${i === 0 ? 0 : -1}">${escape(label)}</button>`)
  .join("")}</div>${tabs
  .map(([id, , body, note], i) => `<div class="tabpanel" role="tabpanel" id="panel-${id}" aria-labelledby="tab-${id}"${i ? " data-hidden" : ""}>${body}<p class="tabnote">${escape(note)}</p></div>`)
  .join("")}</div>
<div class="first reveal"><p class="micro" id="first-title">The first five minutes</p><ol aria-labelledby="first-title">${steps
  .map(([c, w], i) => `<li><span class="n">${i + 1}</span><div><code>${escape(c)}</code><p>${escape(w)}</p></div></li>`)
  .join("")}</ol></div></div>
<div class="teach reveal"><div><h3 class="d3">Tell your agents it exists.</h3><p>Paste this into <code>AGENTS.md</code> or <code>CLAUDE.md</code>. It tells every agent to check whether an earlier session, from any tool, already solved the problem before it starts from scratch.</p><div class="cta"><a class="btn" href="${ref("agent-quickstart-robot-mode")}">${icon("book")}Robot mode docs</a><a class="btn" href="/docs/">All docs${icon("right")}</a></div></div><div class="teach-code"><div class="ct-blurb-head"><p class="micro">AGENTS.md</p><button type="button" class="copy" data-copy-target="#blurb-2" aria-label="Copy the AGENTS.md snippet">${icon("copy")}<span>Copy</span></button></div><pre id="blurb-2" tabindex="0"><code>${escape(blurb)}</code></pre></div></div>
</div></section>`;

export function home(ref: Refs) {
  return hero() + tour() + overview() + renderArchive(ref) + renderRobots(ref) + renderTerminal(ref) + renderFleet(ref) + renderPrivacy(ref) + renderEngine(ref) + close(ref);
}
