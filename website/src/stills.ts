/**
 * Draws the link-preview cards in media/share/ with Chrome: 1200 × 630 for
 * Open Graph and 1200 × 600 for X, as <name>.jpg and <name>-wide.jpg.
 *
 *   home          the headline beside the diagram of agents flowing into one index
 *   docs          the documentation's groups and how many pages each holds
 *   docs/<slug>   one per docs page: its title beside the pages of its group
 *
 * Run after changing the hero copy, the docs or the diagram:
 *   bun run stills
 * Set CHROME to the browser binary if it is not in the usual macOS place.
 */
import { mkdirSync, readFileSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
import { chromium, type Page } from "playwright-core";
import { agents } from "./agents";
import { colourOf, entries, groups, render, type Entry } from "./docs";
import { version } from "./facts";
import { escape, mark } from "./layout";
import { converge } from "./visuals";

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

const css = (accent: string) => `
@font-face{font-family:Inter;src:url(${font("inter", "inter-latin-opsz-normal.woff2")});font-weight:100 900}
@font-face{font-family:Mono;src:url(${font("jetbrains-mono", "jetbrains-mono-latin-wght-normal.woff2")});font-weight:100 800}
*{box-sizing:border-box;margin:0;padding:0}
html,body{width:1200px;height:100%;overflow:hidden;background:#07080e}
body{position:relative;font-family:Inter,system-ui,sans-serif;color:#eef1fc;-webkit-font-smoothing:antialiased}
.bg{position:absolute;inset:0;background:
  radial-gradient(720px 520px at 80% 46%,${rgba(accent, 0.22)},transparent 70%),
  radial-gradient(520px 380px at 0% 108%,rgba(204,119,34,.16),transparent 70%),
  radial-gradient(560px 360px at -6% -10%,rgba(0,200,150,.10),transparent 70%)}
.grid{position:absolute;inset:0;background-image:linear-gradient(rgba(169,177,214,.06) 1px,transparent 1px),linear-gradient(90deg,rgba(169,177,214,.045) 1px,transparent 1px);background-size:100% 30px,150px 100%;-webkit-mask-image:radial-gradient(ellipse 85% 90% at 50% 50%,#000 30%,transparent 85%)}
.corner{position:absolute;width:26px;height:26px;border-color:rgba(169,177,214,.35);border-style:solid;border-width:0}
.c1{left:22px;top:22px;border-left-width:1.5px;border-top-width:1.5px}.c2{right:22px;top:22px;border-right-width:1.5px;border-top-width:1.5px}
.c3{left:22px;bottom:28px;border-left-width:1.5px;border-bottom-width:1.5px}.c4{right:22px;bottom:28px;border-right-width:1.5px;border-bottom-width:1.5px}
.bar{position:absolute;left:0;right:0;bottom:0;height:7px;background:linear-gradient(90deg,${spectrum})}
.copy{position:absolute;left:64px;top:52px;bottom:52px;display:flex;flex-direction:column}
.brand{display:flex;align-items:center;gap:13px;font-weight:780;font-size:30px;letter-spacing:-.035em}
.brand .mark{width:40px;height:40px;color:#eef1fc}
.mid{margin:auto 0;padding:22px 0 18px}
.kick{display:flex;align-items:center;gap:12px;font:600 15px/1 Mono;letter-spacing:.15em;text-transform:uppercase;color:${accent}}
.kick i{width:9px;height:9px;border-radius:50%;background:${accent};box-shadow:0 0 0 4px ${rgba(accent, 0.2)},0 0 14px ${accent}}
.kick .v{text-transform:none;letter-spacing:.08em}
h1{margin-top:20px;font-weight:820;font-size:72px;line-height:.97;letter-spacing:-.05em;text-wrap:balance}
h1 em{font-style:normal;background:linear-gradient(96deg,#e0af68 0%,#73daca 48%,#7aa2f7 92%);-webkit-background-clip:text;background-clip:text;color:transparent;padding-bottom:.06em}
h1 em.solo{background:linear-gradient(96deg,${accent},${rgba(accent, 0.55)} 140%);-webkit-background-clip:text;background-clip:text}
.line{margin-top:20px;font-size:22px;line-height:1.42;color:#aeb6d8;text-wrap:pretty}
.line b{color:#eef1fc;font-weight:620}
.chips{display:flex;gap:9px;flex-wrap:wrap}
.chips span{font:500 15px/1 Mono;padding:10px 14px;border-radius:999px;border:1px solid rgba(255,255,255,.14);background:rgba(7,8,14,.7);color:#d3d9ef}
.chips span::before{content:"";display:inline-block;width:7px;height:7px;border-radius:50%;background:${accent};margin-right:9px;vertical-align:1px;box-shadow:0 0 10px ${accent}}
.url{position:absolute;right:58px;bottom:44px;font:500 15px/1 Mono;color:rgba(211,217,239,.8);padding:9px 12px;border-radius:9px;border:1px solid rgba(255,255,255,.12);background:rgba(7,8,14,.75)}
/* The diagram, as the hero draws it, with each traveling dash frozen part way along its path. */
.map{position:absolute;right:34px;top:50%;width:600px;transform:translateY(-50%)}
.cv{width:100%;height:auto;overflow:visible;font-family:Inter}
.cv-head{fill:#8088ae;font:600 11px Mono;letter-spacing:.16em;text-transform:uppercase}
.cv-rule{stroke:rgba(169,177,214,.2);fill:none}
.cv-line{fill:none;stroke-width:1.5;stroke-opacity:.5}.cv-line.faint{stroke-width:.9;stroke-opacity:.2}.cv-line.outl{stroke:#94b6ff;stroke-opacity:.5;stroke-width:1.7}
.cv-pulse{fill:none;stroke-width:3;stroke-linecap:round;stroke-dasharray:5 100}.cv-pulse.out{stroke:#c0d4ff}
.cv-name{fill:#eef1fc;font:600 15px Inter}.cv-store{fill:#8088ae;font:500 11.5px Mono}
.cv text{paint-order:stroke;stroke:#07080e;stroke-width:4px;stroke-linejoin:round}
.cv-hub{color:#eef1fc}.cv-halo{fill:none;stroke:#7aa2f7;stroke-opacity:.35;stroke-dasharray:3 5}
.cv-core{fill:#11141f;stroke:#7aa2f7;stroke-width:2.2}.cv-hubname{fill:#eef1fc;font:780 22px Inter;letter-spacing:-.03em}
.cv-port{fill:#11141f;stroke:#94b6ff;stroke-width:1.6}
/* A docs card's group, as a sidebar of real page titles. */
.side{position:absolute;right:56px;top:50%;transform:translateY(-50%);width:400px;padding:24px 26px;border-radius:22px;border:1px solid rgba(255,255,255,.13);background:linear-gradient(180deg,rgba(21,24,38,.92),rgba(12,14,22,.94));box-shadow:0 0 0 1px ${rgba(accent, 0.25)},0 40px 100px -30px #000,0 0 120px -40px ${rgba(accent, 0.7)}}
.side p{font:600 13px/1 Mono;letter-spacing:.15em;text-transform:uppercase;color:#8088ae;margin-bottom:14px}
.side ol{list-style:none;display:grid;gap:4px}
.side li{display:flex;align-items:center;gap:12px;padding:9px 12px;border-radius:11px;font-size:18px;font-weight:560;color:#a0a8cb;line-height:1.25}
.side li b{flex:none;width:26px;font:600 13px Mono;color:#5f6790}
.side li.on{background:${rgba(accent, 0.14)};color:#fff;box-shadow:inset 0 0 0 1px ${rgba(accent, 0.45)}}
.side li.on b{color:${accent}}
.side .more{margin-top:12px;font:500 14px Mono;color:#8088ae}
.lib{position:absolute;right:56px;top:50%;transform:translateY(-50%);width:440px;display:grid;gap:10px}
.lib div{display:grid;grid-template-columns:1fr auto;align-items:center;gap:6px 14px;padding:15px 20px;border-radius:16px;border:1px solid rgba(255,255,255,.11);background:rgba(16,18,28,.82)}
.lib strong{font-size:20px;font-weight:680;letter-spacing:-.02em}
.lib span{font:600 15px Mono;color:var(--c)}
.lib i{grid-column:1/-1;height:6px;border-radius:3px;background:linear-gradient(90deg,var(--c),${rgba("#ffffff", 0)})}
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

/** The diagram with every pulse stopped at a different point, so the still still reads as flow. */
const frozen = () => {
  let i = 0;
  return converge().replace(/class="cv-pulse( out)?"([^>]*?)style="--d:[^"]*"/g, (_, o: string | undefined, rest: string) => {
    const at = [-18, -46, -30, -62, -12, -52, -38, -70, -24, -40, -60, -28, -50][i++ % 13];
    return `class="cv-pulse${o ?? ""}"${rest}style="stroke-dashoffset:${at}"`;
  });
};

const home = () =>
  frame(
    "#7aa2f7",
    `<div class="copy" style="width:520px">${brand}<div class="mid"><p class="kick"><i></i>Open source · <span class="v">v${escape(version)}</span></p><h1>Every coding agent’s history, <em>in one search.</em></h1><p class="line"><b>Claude Code, Codex, Cursor, Gemini CLI, Aider</b> and ${agents.length - 5} more, indexed on your machine.</p></div><div class="chips"><span>Terminal UI</span><span>Robot JSON</span><span>MCP</span></div></div><div class="map">${frozen()}</div>`,
    "cass-tool.com",
  );

const docsHome = () => {
  const counts = groups.map((g) => ({ ...g, n: entries.filter((e) => e.group === g.name).length }));
  const max = Math.max(...counts.map((c) => c.n));
  return frame(
    "#7aa2f7",
    `<div class="copy" style="width:560px">${brand}<div class="mid"><p class="kick"><i></i>Documentation · ${entries.length} pages</p><h1>The whole README, <em>one page per topic.</em></h1><p class="line">Install, query syntax, robot mode, the terminal UI, multi-machine sync and internals. Searchable.</p></div><div class="chips"><span>/ to search</span><span>v${escape(version)}</span></div></div><div class="lib">${counts
      .map((c) => `<div style="--c:${colourOf(c.name)}"><strong>${escape(c.name)}</strong><span>${c.n} pages</span><i style="width:${Math.round((c.n / max) * 100)}%"></i></div>`)
      .join("")}</div>`,
    "cass-tool.com/docs",
  );
};

// Rendering a page fills in its table of contents.
for (const e of entries) render(e);

/** A page's card says what the page covers: its own section titles, or else its group's description. */
const lineFor = (e: Entry) => {
  const names = e.sub.map((x) => x.title.replace(/^[^\p{L}\p{N}]+/u, "").replace(/^\d+[.)]\s*/, "").replace(/["“”]/g, "").replace(/\s*\(.*\)$/, "").trim()).filter(Boolean);
  if (names.length < 2) return groups.find((g) => g.name === e.group)?.blurb ?? "Part of the cass documentation.";
  let line = names[0]!;
  for (const n of names.slice(1)) {
    if (`${line} · ${n}`.length > 120) return `${line} · and more`;
    line += ` · ${n}`;
  }
  return line;
};

const docCard = (e: Entry) => {
  const accent = colourOf(e.group);
  const siblings = entries.filter((x) => x.group === e.group);
  const at = siblings.indexOf(e);
  // Up to seven titles, keeping this page in view.
  const start = Math.max(0, Math.min(at - 3, siblings.length - 7));
  const shown = siblings.slice(start, start + 7);
  const words = e.title.split(" ");
  const headline = words.length > 1 ? `${escape(words.slice(0, -1).join(" "))} <em class="solo">${escape(words.at(-1)!)}</em>` : `<em class="solo">${escape(e.title)}</em>`;
  return frame(
    accent,
    `<div class="copy" style="width:610px">${brand}<div class="mid"><p class="kick"><i></i>Docs · ${escape(e.group)}</p><h1>${headline}</h1><p class="line">${escape(lineFor(e))}</p></div><div class="chips">${e.sub.length ? `<span>${e.sub.length} section${e.sub.length === 1 ? "" : "s"}</span>` : ""}<span>cass v${escape(version)}</span></div></div><div class="side"><p>${escape(e.group)}</p><ol>${shown
      .map((x) => `<li${x === e ? ' class="on"' : ""}><b>${String(siblings.indexOf(x) + 1).padStart(2, "0")}</b>${escape(x.title)}</li>`)
      .join("")}</ol>${siblings.length > shown.length ? `<p class="more">+${siblings.length - shown.length} more in this group</p>` : ""}</div>`,
    `cass-tool.com${e.url}`,
  );
};

const jobs: [name: string, html: () => string][] = [
  ["home", home],
  ["docs", docsHome],
  ...entries.map((e) => [`docs/${e.slug}`, () => docCard(e)] as [string, () => string]),
];
const only = new Set(process.argv.slice(2));

const executablePath = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const browser = await chromium.launch({ executablePath });
mkdirSync(join(out, "docs"), { recursive: true });
const shoot = async (page: Page, html: string, height: number, path: string) => {
  await page.setViewportSize({ width: 1200, height });
  await page.setContent(html, { waitUntil: "load" });
  await page.evaluate(() => (window as unknown as { fit: () => Promise<void> }).fit());
  await page.screenshot({ path, type: "jpeg", quality: 90 });
};
try {
  const page = await browser.newPage({ viewport: { width: 1200, height: 630 }, deviceScaleFactor: 1 });
  let n = 0;
  for (const [name, html] of jobs) {
    if (only.size && !only.has(name)) continue;
    const doc = html();
    await shoot(page, doc, 630, join(out, `${name}.jpg`));
    await shoot(page, doc, 600, join(out, `${name}-wide.jpg`));
    n++;
    if (!name.startsWith("docs/")) console.log(`${name.padEnd(6)} ${(statSync(join(out, `${name}.jpg`)).size / 1024).toFixed(0)} KB`);
  }
  console.log(`Drew ${n} cards, each at 1200 × 630 and 1200 × 600, in media/share/`);
} finally {
  await browser.close();
}
