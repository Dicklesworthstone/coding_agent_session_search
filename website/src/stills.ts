/**
 * Draws the link-preview cards in media/share/ with Chrome: 1200 × 630 for
 * Open Graph and 1200 × 600 for X, as <name>.jpg and <name>-wide.jpg, and
 * writes media/share/alt.json, the text that describes each card.
 *
 *   home          the hero's headline beside the hero's search, answered by cass's own engine
 *   docs          the documentation's groups and how many pages each holds
 *   docs/<slug>   one per docs page: its title beside the pages of its group
 *
 * The home card's results are not drawn by hand: this script loads wasm/pkg/engine.wasm, indexes the
 * sample archive (src/demo-corpus.json) and runs the hero's first query, as figures/live-prerender.ts
 * does for the page. Every hit, rank, highlight and the timing on the card is that reply.
 *
 * Run after changing the hero copy, the docs, the engine or the sample archive:
 *   bun run stills
 * Set CHROME to the browser binary if it is not in the usual macOS place.
 */
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { chromium, type Page } from "playwright-core";
import { loadEngineSync, type ConversationIn, type Hit, type SearchReply } from "../wasm/engine";
import { agents, bySlug } from "./agents";
import { colourOf, entries, groups, render, type Entry } from "./docs";
import { version } from "./facts";
import { HERO, fmtMs, marked, place, readoutHtml } from "./figures/live-data";
import { escape, mark } from "./layout";
import { icon } from "./parts";

const root = resolve(import.meta.dir, "..");
const out = join(root, "media/share");
// Inlined: a page made with setContent may not load file:// resources.
const inline = (path: string, type: string) => `data:${type};base64,${readFileSync(path).toString("base64")}`;
const font = (pkg: string, file: string) => inline(join(root, "node_modules/@fontsource-variable", pkg, "files", file), "font/woff2");

const rgba = (hex: string, a: number) => {
  const n = Number.parseInt(hex.slice(1), 16);
  return `rgba(${n >> 16},${(n >> 8) & 255},${n & 255},${a})`;
};
/** The accent along the bottom edge: the agents' own colors, as the TUI draws them. */
const spectrum = ["#cc7722", "#e0af68", "#9ece6a", "#00c896", "#73daca", "#7dcfff", "#4285f4", "#7aa2f7", "#9370db", "#bb9af7", "#f7768e"].join(",");

/* ---------- The hero's search, answered by cass's engine ---------- */

/** The rows the card has room for. The search itself is the hero's, at the hero's limit, and the line under the rows counts all of it. */
const ROWS = 4;

function heroSearch() {
  const engineFile = join(root, "wasm/pkg/engine.wasm");
  const corpusFile = join(root, "src/demo-corpus.json");
  if (!existsSync(engineFile)) throw new Error(`${engineFile} is missing; run \`bun run wasm\``);
  if (!existsSync(corpusFile)) throw new Error(`${corpusFile} is missing; run \`bun run capture\``);
  const engine = loadEngineSync(readFileSync(engineFile));
  const data = JSON.parse(readFileSync(corpusFile, "utf8")) as ConversationIn[] | { conversations: ConversationIn[] };
  const conversations = Array.isArray(data) ? data : data.conversations;
  const report = engine.index(conversations);
  const request = { q: HERO.q, mode: HERO.mode, limit: HERO.limit };
  // The first searches warm the module up; the card shows the median of the next ones, as the engine timed them.
  for (let i = 0; i < 5; i++) engine.search(request);
  const runs: SearchReply[] = [];
  for (let i = 0; i < 21; i++) runs.push(engine.search(request));
  const times = runs.map((r) => r.ms.total ?? 0).sort((a, b) => a - b);
  const reply = runs.at(-1)!;
  const sig = (r: SearchReply) => r.hits.map((h) => `${h.message}:${h.lexical?.rank}:${h.semantic?.rank}`).join();
  if (!runs.every((r) => sig(r) === sig(reply))) throw new Error("The engine answered the same search differently between runs");
  const shown = reply.hits.slice(0, ROWS);
  const found = new Set(shown.map((h) => h.agent));
  if (shown.length < ROWS || found.size < 3)
    throw new Error(`The first ${ROWS} hits for “${HERO.q}” now come from ${found.size} agents (${reply.hits.length} hits in all); the home card needs ${ROWS} rows from at least three`);
  return {
    reply,
    shown,
    ms: times[times.length >> 1]!,
    sessions: report.conversations,
    agents: new Set(conversations.map((c) => c.agent)).size,
  };
}

/**
 * A snippet as one line: when its first match sits past the start of the line, the line starts a few words
 * before it, after an ellipsis. The text and the match ranges are the engine's, only shifted.
 */
function excerpt(h: Hit) {
  const first = Math.min(...h.highlights.map(([s]) => s));
  if (!Number.isFinite(first) || first <= 30) return marked(h.snippet, h.highlights);
  const space = h.snippet.lastIndexOf(" ", first - 16);
  if (space < 0) return marked(h.snippet, h.highlights);
  const from = space + 1;
  return `…${marked(h.snippet.slice(from), h.highlights.map(([s, e]) => [s - from, e - from] as [number, number]))}`;
}

const legs = (h: Hit) =>
  `${h.lexical ? `<i class="lx">lexical #${h.lexical.rank + 1}</i>` : ""}${h.semantic ? `<i class="sm${h.lexical ? "" : " only"}">semantic #${h.semantic.rank + 1}</i>` : ""}`;

function hitRow(h: Hit, i: number) {
  const a = bySlug.get(h.agent) ?? { name: h.agent, color: "#8088ae", glyph: "•" };
  return `<li style="--a:${a.color}"><p class="hm"><span class="hn">${i + 1}</span><span class="ag"><i>${a.glyph}</i>${escape(a.name)}</span><span class="ws">${escape(place(h.workspace))}</span><span class="legs">${legs(h)}</span></p><p class="hs">${excerpt(h)}</p></li>`;
}

/* ---------- The cards ---------- */

const css = (accent: string) => `
@font-face{font-family:Inter;src:url(${font("inter", "inter-latin-opsz-normal.woff2")});font-weight:100 900}
@font-face{font-family:Mono;src:url(${font("jetbrains-mono", "jetbrains-mono-latin-wght-normal.woff2")});font-weight:100 800}
*{box-sizing:border-box;margin:0;padding:0}
html,body{width:1200px;height:100%;overflow:hidden;background:#07080e}
body{position:relative;font-family:Inter,system-ui,sans-serif;color:#eef1fc;-webkit-font-smoothing:antialiased}
.bg{position:absolute;inset:0;background:
  radial-gradient(640px 520px at 76% 52%,${rgba(accent, 0.26)},transparent 70%),
  radial-gradient(520px 380px at 0% 108%,rgba(204,119,34,.16),transparent 70%),
  radial-gradient(560px 360px at -6% -10%,rgba(0,200,150,.10),transparent 70%)}
.aura{position:absolute;left:398px;right:0;top:0;bottom:0}
.grid{position:absolute;inset:0;background-image:linear-gradient(rgba(169,177,214,.06) 1px,transparent 1px),linear-gradient(90deg,rgba(169,177,214,.045) 1px,transparent 1px);background-size:100% 30px,150px 100%;-webkit-mask-image:radial-gradient(ellipse 85% 90% at 50% 50%,#000 30%,transparent 85%)}
.corner{position:absolute;width:26px;height:26px;border-color:rgba(169,177,214,.35);border-style:solid;border-width:0}
.c1{left:22px;top:22px;border-left-width:1.5px;border-top-width:1.5px}.c2{right:22px;top:22px;border-right-width:1.5px;border-top-width:1.5px}
.c3{left:22px;bottom:28px;border-left-width:1.5px;border-bottom-width:1.5px}.c4{right:22px;bottom:28px;border-right-width:1.5px;border-bottom-width:1.5px}
.bar{position:absolute;left:0;right:0;bottom:0;height:7px;background:linear-gradient(90deg,${spectrum})}
.url{position:absolute;right:56px;top:50px;max-width:600px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font:500 17px/1 Mono;color:#d3d9ef;padding:11px 15px;border-radius:11px;border:1px solid rgba(255,255,255,.14);background:rgba(7,8,14,.78)}
.copy{position:absolute;left:64px;top:52px;bottom:50px;display:flex;flex-direction:column}
.brand{display:flex;align-items:center;gap:13px;font-weight:780;font-size:31px;letter-spacing:-.035em;line-height:40px}
.brand .mark{width:40px;height:40px;color:#eef1fc}
.mid{margin:auto 0;padding:20px 0 18px}
.kick{display:flex;align-items:center;gap:12px;font:600 16px/1 Mono;letter-spacing:.15em;text-transform:uppercase;color:${accent}}
.kick i{width:10px;height:10px;border-radius:50%;background:${accent};box-shadow:0 0 0 4px ${rgba(accent, 0.2)},0 0 14px ${accent}}
.kick .v{text-transform:none;letter-spacing:.08em}
h1{margin-top:22px;font-weight:820;font-size:80px;line-height:.97;letter-spacing:-.05em;text-wrap:balance}
h1 em{font-style:normal;background:linear-gradient(96deg,#e0af68 0%,#73daca 48%,#7aa2f7 92%);-webkit-background-clip:text;background-clip:text;color:transparent;padding-bottom:.06em}
h1 em.solo{background:linear-gradient(96deg,${accent},${rgba(accent, 0.6)} 140%);-webkit-background-clip:text;background-clip:text}
.line{margin-top:22px;font-size:23px;line-height:1.4;color:#aeb6d8;text-wrap:pretty}
.line b{color:#eef1fc;font-weight:620}
/* The agents, each in its TUI color. */
.who{margin-top:26px;display:flex;flex-wrap:wrap;gap:12px 20px;font-size:21px;font-weight:600;line-height:1;color:#d3d9ef}
.who span{display:flex;align-items:center;gap:9px;white-space:nowrap}
.who i{width:11px;height:11px;border-radius:50%;background:var(--a);box-shadow:0 0 0 3px ${rgba("#ffffff", 0.06)},0 0 12px var(--a)}
.who .more{color:#8088ae;font-weight:500}
.chips{display:flex;gap:10px;flex-wrap:wrap}
.chips span{font:500 16px/1 Mono;padding:12px 14px;border-radius:12px;border:1px solid ${rgba(accent, 0.3)};background:${rgba(accent, 0.07)};color:#c6cdea;white-space:nowrap}
.chips b{color:#fff;font-weight:700}
/* A window, as the site draws its demos: a bar with three dots, then the content. */
.stage{position:absolute;right:56px;top:108px;bottom:50px;width:546px;display:flex;flex-direction:column;justify-content:center}
.win{display:flex;flex-direction:column;border-radius:20px;overflow:hidden;border:1px solid rgba(255,255,255,.15);background:linear-gradient(180deg,rgba(26,29,46,.97),rgba(11,13,21,.98));box-shadow:0 0 0 1px ${rgba(accent, 0.22)},0 50px 120px -40px #000,0 0 150px -40px ${rgba(accent, 0.75)}}
.wbar{flex:none;display:flex;align-items:center;gap:9px;height:46px;padding:0 18px;border-bottom:1px solid rgba(169,177,214,.12);font:500 15px/1 Mono;color:#8088ae;white-space:nowrap}
.wbar b{color:#eef1fc;font-weight:700}
.wbar .dots{display:flex;gap:7px;margin-right:7px}
.wbar .dots i{width:11px;height:11px;border-radius:50%;background:rgba(247,118,142,.6)}
.wbar .dots i+i{background:rgba(224,175,104,.6)}.wbar .dots i+i+i{background:rgba(158,206,106,.6)}
.wbar .r{margin-left:auto;color:#a0a8cb}
/* The home card's search. */
.q{flex:none;display:flex;gap:10px;padding:13px 14px 12px}
.box{flex:1;display:flex;align-items:center;gap:12px;height:52px;padding:0 16px;border:1px solid rgba(122,162,247,.6);border-radius:13px;background:rgba(0,0,0,.35);box-shadow:0 0 0 3px rgba(122,162,247,.16);font:600 21px/1 Mono;color:#fff;white-space:nowrap}
.box svg{flex:none;width:21px;height:21px;color:#a0a8cb}
.box .caret{width:2px;height:26px;margin-left:-8px;background:#7aa2f7}
.seg{display:flex;padding:4px;border-radius:13px;border:1px solid rgba(255,255,255,.12);background:rgba(0,0,0,.25)}
.seg span{display:flex;align-items:center;padding:0 11px;border-radius:9px;font-size:16px;font-weight:550;color:#8088ae}
.seg span.on{background:rgba(122,162,247,.2);color:#fff;box-shadow:inset 0 0 0 1px rgba(122,162,247,.55)}
.hits{flex:1;display:flex;flex-direction:column;list-style:none;padding:6px 8px;border-top:1px solid rgba(169,177,214,.12)}
.hits li{flex:1;position:relative;display:flex;flex-direction:column;justify-content:center;padding:0 12px 0 22px;border-radius:12px}
.hits li:first-child{background:rgba(255,255,255,.045)}
.hits li::before{content:"";position:absolute;left:7px;top:15px;bottom:15px;width:4px;border-radius:2px;background:var(--a);box-shadow:0 0 12px var(--a)}
.hm{display:flex;align-items:center;gap:10px;height:22px;white-space:nowrap;font:500 14px/1 Mono;color:#8088ae}
.hn{flex:none;color:#8088ae}
.ag{flex:none;display:flex;align-items:center;gap:7px;font:650 19px/1 Inter;letter-spacing:-.01em;color:#eef1fc}
.ag i{font-style:normal;font-size:16px;color:var(--a)}
.ws{min-width:0;overflow:hidden;text-overflow:ellipsis}
.legs{flex:none;display:flex;gap:6px;margin-left:auto}
.legs i{font:600 13px/1 Mono;font-style:normal;padding:4px 7px;border-radius:7px;border:1px solid}
.legs .lx{border-color:rgba(224,175,104,.5);background:rgba(224,175,104,.1);color:#f3d3a4}
.legs .sm{border-color:rgba(187,154,247,.52);background:rgba(187,154,247,.11);color:#dccbfc}
.legs .sm.only{border-color:#bb9af7;background:#bb9af7;color:#12101c}
.hs{margin-top:8px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis;font-size:19px;line-height:26px;color:#c6cdea}
.hs mark{padding:0 3px;border-radius:4px;background:rgba(122,162,247,.34);color:#fff}
.read{flex:none;display:flex;align-items:center;gap:16px;height:46px;padding:0 18px;border-top:1px solid rgba(169,177,214,.12);font:500 15px/1 Mono;color:#8088ae;white-space:nowrap}
.read b{color:#eef1fc;font-weight:700}
/* The page's own read-out (readoutHtml), styled as home.css styles it. */
.read .rd{display:flex;gap:16px;min-width:0;overflow:hidden}
.read .hs-mix i{display:inline-block;width:9px;height:9px;margin-right:7px;border-radius:50%;vertical-align:0}
.read .hs-mix i:not(:first-child){margin-left:12px}
.read .hs-mix i.lx-sm{background:linear-gradient(90deg,#e0af68 50%,#bb9af7 50%)}
.read .hs-mix i.sm{background:#bb9af7}
.read .hs-retry code{font:inherit;color:#e0af68}
.read .ms{margin-left:auto;display:flex;align-items:center;gap:8px;color:#a0a8cb}
.read .ms i{width:8px;height:8px;border-radius:50%;background:#9ece6a;box-shadow:0 0 9px rgba(158,206,106,.9)}
.read .ms b{color:#9ece6a}
/* The docs index card: one row per group. */
.groups{flex:1;display:flex;flex-direction:column;justify-content:space-around;list-style:none;padding:8px 12px}
.groups li{display:grid;grid-template-columns:auto 1fr auto;align-items:center;gap:8px 14px;padding:11px 12px 12px;border-radius:12px}
.groups li+li{border-top:1px solid rgba(169,177,214,.08)}
.groups .dot{width:11px;height:11px;border-radius:50%;background:var(--c);box-shadow:0 0 10px var(--c)}
.groups strong{font-size:21px;font-weight:680;letter-spacing:-.02em}
.groups span{font:600 16px/1 Mono;color:var(--c)}
.groups i{grid-column:2/-1;height:6px;border-radius:3px;background:linear-gradient(90deg,var(--c),rgba(255,255,255,0))}
/* A docs page's card: the pages of its group, this one picked out. */
.pages{list-style:none;padding:10px 12px 12px;display:grid;gap:3px}
.pages li{display:flex;align-items:center;gap:13px;padding:11px 14px;border-radius:12px;font-size:20px;font-weight:560;line-height:1.22;color:#a0a8cb}
.pages li b{flex:none;width:26px;font:600 14px Mono;color:#5f6790}
.pages li.on{background:${rgba(accent, 0.15)};color:#fff;box-shadow:inset 0 0 0 1px ${rgba(accent, 0.5)}}
.pages li.on b{color:${accent}}
.pages .more{padding:8px 14px 2px;font:500 15px Mono;color:#8088ae}
/* X's 1200 × 600: thirty pixels less, taken from the margins and the window's rows. */
@media (max-height:610px){
  .copy{top:46px;bottom:44px}
  .url{top:44px}
  .stage{top:100px;bottom:44px}
  .hits li::before{top:13px;bottom:13px}
  .groups li{padding:9px 12px 10px}
  .pages li{padding:9px 14px}
}
`;

const frame = (accent: string, body: string, url: string) =>
  `<!doctype html><html><head><meta charset="utf-8"><style>${css(accent)}</style></head><body><div class="bg"></div><div class="grid"></div><i class="corner c1"></i><i class="corner c2"></i><i class="corner c3"></i><i class="corner c4"></i>${body}<div class="url">${escape(url)}</div><div class="bar"></div>
<script>
// Shrink the headline until the copy fits its column: at most three lines and never into the chips.
window.fit = async () => {
  const h = document.querySelector("h1"), copy = document.querySelector(".copy");
  await document.fonts.ready;
  let size = parseFloat(getComputedStyle(h).fontSize);
  const lines = () => Math.round(h.offsetHeight / (size * 0.97));
  const tight = () => copy.scrollHeight > copy.clientHeight + 1 || lines() > 3 || h.scrollWidth > h.clientWidth + 1;
  while (size > 40 && tight()) { size -= 2; h.style.fontSize = size + "px"; }
};
</script></body></html>`;

const brand = `<div class="brand">${mark}cass</div>`;
const dots = `<span class="dots"><i></i><i></i><i></i></span>`;

/** The agents the hero names, then how many more. */
const named = ["claude_code", "codex", "cursor", "gemini", "aider"];

function home(s: ReturnType<typeof heroSearch>) {
  const r = s.reply;
  const who = named
    .map((slug) => bySlug.get(slug)!)
    .map((a) => `<span style="--a:${a.color}"><i></i>${escape(a.name)}</span>`)
    .join("");
  // Each hit's agent color, glowing out from the window's edge beside its row.
  const aura = s.shown
    .map((h, i) => `radial-gradient(170px 120px at 200px ${46 + (i * 34) / Math.max(1, s.shown.length - 1)}%,${rgba(bySlug.get(h.agent)?.color ?? "#8088ae", 0.24)},transparent 70%)`)
    .join(",");
  const modes = (["lexical", "semantic", "hybrid"] as const).map((m) => `<span${m === r.mode ? ' class="on"' : ""}>${m[0]!.toUpperCase()}${m.slice(1)}</span>`).join("");
  return frame(
    "#7aa2f7",
    `<div class="copy" style="width:490px">${brand}<div class="mid"><p class="kick"><i></i>Open source · <span class="v">v${escape(version)}</span></p><h1>Every coding agent’s history, <em>in one search.</em></h1><p class="who">${who}<span class="more">+${agents.length - named.length} more</span></p></div><div class="chips"><span><b>${agents.length}</b> agents</span><span><b>3</b> search modes</span><span><b>0</b> servers to run</span></div></div>
<div class="aura" style="background:${aura}"></div><div class="stage"><div class="win" style="flex:1"><p class="wbar">${dots}<b>cass</b>search<span class="r">${s.sessions} sessions · ${s.agents} agents</span></p><div class="q"><p class="box">${icon("search")}${escape(r.query)}<i class="caret"></i></p><p class="seg">${modes}</p></div><ol class="hits">${s.shown.map(hitRow).join("")}</ol><p class="read"><span class="rd">${readoutHtml(r)}</span><span class="ms"><i></i><b>${escape(fmtMs(s.ms))}</b></span></p></div></div>`,
    "cass-tool.com",
  );
}

const docsHome = () => {
  const counts = groups.map((g) => ({ ...g, n: entries.filter((e) => e.group === g.name).length }));
  const max = Math.max(...counts.map((c) => c.n));
  return frame(
    "#7aa2f7",
    `<div class="copy" style="width:500px">${brand}<div class="mid"><p class="kick"><i></i>Documentation · ${entries.length} pages</p><h1>The whole README, <em>one page per topic.</em></h1><p class="line">Install, query syntax, robot mode, the terminal UI, multi-machine sync and internals.</p></div><div class="chips"><span><b>/</b> to search</span><span>cass v${escape(version)}</span></div></div>
<div class="stage"><div class="win" style="flex:1"><p class="wbar">${dots}<b>cass</b>docs<span class="r">${groups.length} groups</span></p><ol class="groups">${counts
      .map((c) => `<li style="--c:${colourOf(c.name)}"><span class="dot"></span><strong>${escape(c.name)}</strong><span>${c.n} pages</span><i style="width:${Math.round((c.n / max) * 100)}%"></i></li>`)
      .join("")}</ol></div></div>`,
    "cass-tool.com/docs",
  );
};

// Rendering a page fills in its table of contents.
for (const e of entries) render(e);

/** A page's card says what the page covers: its own section titles, or else its group's description. */
const lineFor = (e: Entry) => {
  const names = e.sub.map((x) => x.title.replace(/^[^\p{L}\p{N}]+/u, "").replace(/^\d+[.)]\s*/, "").replace(/["“”]/g, "").replace(/\s*\(.*\)$/, "").trim()).filter(Boolean);
  if (names.length < 2) return groups.find((g) => g.name === e.group)?.blurb ?? "Part of the cass documentation.";
  // The no-break space keeps each dot at the end of a line, never at the start of the next.
  let line = names[0]!;
  for (const n of names.slice(1)) {
    if (`${line} · ${n}`.length > 110) return `${line} · and more`;
    line += ` · ${n}`;
  }
  return line;
};

const SHOWN = 6;
const docCard = (e: Entry) => {
  const accent = colourOf(e.group);
  const siblings = entries.filter((x) => x.group === e.group);
  const at = siblings.indexOf(e);
  // Up to six titles, keeping this page in view.
  const start = Math.max(0, Math.min(at - 2, siblings.length - SHOWN));
  const shown = siblings.slice(start, start + SHOWN);
  const words = e.title.split(" ");
  const headline = words.length > 1 ? `${escape(words.slice(0, -1).join(" "))} <em class="solo">${escape(words.at(-1)!)}</em>` : `<em class="solo">${escape(e.title)}</em>`;
  return frame(
    accent,
    `<div class="copy" style="width:540px">${brand}<div class="mid"><p class="kick"><i></i>Docs · ${escape(e.group)}</p><h1>${headline}</h1><p class="line">${escape(lineFor(e))}</p></div><div class="chips">${e.sub.length ? `<span><b>${e.sub.length}</b> section${e.sub.length === 1 ? "" : "s"}</span>` : ""}<span>cass v${escape(version)}</span></div></div>
<div class="stage" style="width:480px"><div class="win"><p class="wbar">${dots}<b>docs</b>/ ${escape(e.group)}<span class="r">${siblings.length} pages</span></p><ol class="pages">${shown
      .map((x) => `<li${x === e ? ' class="on"' : ""}><b>${String(siblings.indexOf(x) + 1).padStart(2, "0")}</b>${escape(x.title)}</li>`)
      .join("")}${siblings.length > shown.length ? `<li class="more">+${siblings.length - shown.length} more in ${escape(e.group)}</li>` : ""}</ol></div></div>`,
    `cass-tool.com${e.url}`,
  );
};

const names = (slugs: string[]) => {
  const n = slugs.map((s) => bySlug.get(s)?.name ?? s);
  return n.length > 1 ? `${n.slice(0, -1).join(", ")} and ${n.at(-1)}` : (n[0] ?? "");
};
const homeAlt = (s: ReturnType<typeof heroSearch>) => {
  const found = [...new Set(s.reply.hits.map((h) => h.agent))];
  const ranks = s.shown.every((h) => h.lexical && h.semantic) ? "each with its rank in the lexical and semantic results" : "each with its rank in the results that found it";
  const n = s.reply.hits.length;
  const rows = n > s.shown.length ? `; the first ${s.shown.length} are listed, ${ranks}` : `, ${ranks}`;
  return `cass: every coding agent’s history, in one search. Beside the headline, cass’s own engine searches a sample archive of ${s.sessions} sessions for “${s.reply.query}” in ${s.reply.mode} mode: ${n} hits from ${names(found)}${rows}.`;
};

const jobs: [name: string, html: () => string, alt: () => string][] = [];
const only = new Set(process.argv.slice(2));
const wanted = (name: string) => !only.size || only.has(name);
if (wanted("home")) {
  const s = heroSearch();
  jobs.push(["home", () => home(s), () => homeAlt(s)]);
}
jobs.push([
  "docs",
  docsHome,
  () => `The cass documentation: ${entries.length} pages in ${groups.length} groups, from ${groups[0]!.name} to ${groups.at(-1)!.name}, each with its page count.`,
]);
for (const e of entries)
  jobs.push([`docs/${e.slug}`, () => docCard(e), () => `${e.title}, a page of the cass documentation in ${e.group}, beside the list of pages in that group.`]);

/**
 * How strongly the card's top band (the brand and the address, y 20 to 100) shows again lower down, even
 * cut off by the bottom edge: the normalized cross-correlation of luma at the best offset. A doubled render
 * scores about 1; real cards stay under 0.5. Runs in the browser, on the captured JPEG.
 */
const repeatedHeader = async (src: string) => {
  const img = new Image();
  img.src = src;
  await img.decode();
  const canvas = document.createElement("canvas");
  canvas.width = img.naturalWidth;
  canvas.height = img.naturalHeight;
  const g = canvas.getContext("2d")!;
  g.drawImage(img, 0, 0);
  const { data, width, height } = g.getImageData(0, 0, canvas.width, canvas.height);
  const L = new Float32Array(width * height);
  for (let i = 0; i < L.length; i++) L[i] = 0.2126 * data[i * 4]! + 0.7152 * data[i * 4 + 1]! + 0.0722 * data[i * 4 + 2]!;
  let score = -1;
  let at = -1;
  for (let d = 150; d + 30 <= height; d++) {
    const rows = Math.min(80, height - d);
    let n = 0, sa = 0, sb = 0, saa = 0, sbb = 0, sab = 0;
    for (let y = 0; y < rows; y += 2)
      for (let x = 40; x < width - 40; x += 4) {
        const a = L[(20 + y) * width + x]!;
        const b = L[(d + y) * width + x]!;
        n++;
        sa += a;
        sb += b;
        saa += a * a;
        sbb += b * b;
        sab += a * b;
      }
    const va = saa / n - (sa / n) ** 2;
    const vb = sbb / n - (sb / n) ** 2;
    const r = va > 1 && vb > 1 ? (sab / n - (sa / n) * (sb / n)) / Math.sqrt(va * vb) : 0;
    if (r > score) {
      score = r;
      at = d;
    }
  }
  return { width, height, score, at };
};

const executablePath = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const browser = await chromium.launch({ executablePath });
mkdirSync(join(out, "docs"), { recursive: true });
/**
 * Draws one card at one size, and writes it only if it is whole. Each size has its own page, made at that
 * size and never resized: resizing one page between the two shots let Chrome capture some cards with
 * their own top repeated across the bottom 87 px. Any such capture now stops the run.
 */
const shoot = async (page: Page, checker: Page, html: string, height: number, path: string) => {
  await page.setContent(html, { waitUntil: "load" });
  await page.evaluate(() => (window as unknown as { fit: () => Promise<void> }).fit());
  // Two frames, so the fitted headline is laid out and painted before the capture.
  const size = await page.evaluate(
    () =>
      new Promise<number[]>((done) =>
        requestAnimationFrame(() => requestAnimationFrame(() => done([innerWidth, innerHeight, document.documentElement.scrollWidth, document.documentElement.scrollHeight]))),
      ),
  );
  if (size.join() !== [1200, height, 1200, height].join())
    throw new Error(`${path}: the viewport and document measure ${size.join(", ")} (width, height, width, height), not 1200 × ${height}`);
  const jpeg = await page.screenshot({ type: "jpeg", quality: 90 });
  const shot = await checker.evaluate(repeatedHeader, `data:image/jpeg;base64,${jpeg.toString("base64")}`);
  if (shot.width !== 1200 || shot.height !== height) throw new Error(`${path}: Chrome captured ${shot.width} × ${shot.height}, not 1200 × ${height}`);
  if (shot.score > 0.6)
    throw new Error(`${path}: the card's header shows again at y = ${shot.at} (correlation ${shot.score.toFixed(2)}), so Chrome captured a doubled render; this card was not written`);
  writeFileSync(path, jpeg);
};
// What each card shows, for the pages' og:image:alt; cards not drawn this run keep their text.
const altFile = join(out, "alt.json");
const alts: Record<string, string> = existsSync(altFile) ? JSON.parse(readFileSync(altFile, "utf8")) : {};
try {
  const tall = await browser.newPage({ viewport: { width: 1200, height: 630 }, deviceScaleFactor: 1 });
  const wide = await browser.newPage({ viewport: { width: 1200, height: 600 }, deviceScaleFactor: 1 });
  const checker = await browser.newPage();
  let n = 0;
  for (const [name, html, alt] of jobs) {
    if (!wanted(name)) continue;
    const doc = html();
    await shoot(tall, checker, doc, 630, join(out, `${name}.jpg`));
    await shoot(wide, checker, doc, 600, join(out, `${name}-wide.jpg`));
    alts[name] = alt();
    n++;
    if (!name.startsWith("docs/")) console.log(`${name.padEnd(6)} ${(statSync(join(out, `${name}.jpg`)).size / 1024).toFixed(0)} KB`);
  }
  writeFileSync(altFile, `${JSON.stringify(Object.fromEntries(Object.entries(alts).sort(([a], [b]) => a.localeCompare(b))), null, 2)}\n`);
  console.log(`Drew ${n} cards, each at 1200 × 630 and 1200 × 600, in media/share/`);
} finally {
  await browser.close();
}
