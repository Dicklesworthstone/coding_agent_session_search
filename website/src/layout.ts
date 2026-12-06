import { agents } from "./agents";
import { buildCommit, repo, version } from "./facts";
import { escape, icon } from "./parts";
export { escape };

export const origin = "https://cass-tool.com";
/** Where this build is served. Link previews are fetched from here; the canonical address is always `origin`. */
export const host = process.env.SITE_ORIGIN?.replace(/\/$/, "") || origin;

/**
 * The mark: three session lines in the colors the TUI gives Claude Code, Codex
 * and Gemini, read through a lens.
 */
export const mark = `<svg class="mark" viewBox="0 0 32 32" aria-hidden="true"><rect x="3" y="6" width="15" height="3" rx="1.5" fill="#cc7722"/><rect x="3" y="12" width="11" height="3" rx="1.5" fill="#00c896"/><rect x="3" y="18" width="8" height="3" rx="1.5" fill="#4285f4"/><circle class="lens" cx="20" cy="16" r="6.5" fill="none" stroke="currentColor" stroke-width="2.6"/><path d="m24.8 20.8 4.4 4.4" stroke="currentColor" stroke-width="3" stroke-linecap="round"/></svg>`;

export interface Shell {
  title: string;
  path: string;
  body: string;
  description?: string;
  /** The middle of the header: the chapters of the home page, or the site's sections. */
  nav?: string;
  head?: string;
  /** Pages other than home get an opaque header from the start. */
  solid?: boolean;
  /** Keep the page out of search engines, without a canonical address (404, search results). */
  noindex?: boolean;
  share: { src: string; wide?: string; alt: string };
  version: (file: string) => string;
}

const sections: [to: string, label: string][] = [
  ["/", "Overview"],
  ["/docs/", "Docs"],
  ["/#install", "Install"],
];

const site = (path: string) =>
  sections
    .map(
      ([to, label]) =>
        `<a href="${to}"${path === to || (to === "/docs/" && path.startsWith("/docs/")) ? ' aria-current="page"' : ""}><span class="dot" aria-hidden="true"></span>${label}</a>`,
    )
    .join("");

export const defaultDescription = `cass puts the sessions of Claude Code, Codex, Cursor, Gemini CLI, Aider and ${agents.length - 5} other coding agents in one local search: a terminal UI that searches as you type, and JSON and MCP for your agents.`;

/**
 * Inline code keeps each short hyphenated token on one line, so `--db` never splits into `--` and `db`.
 * Code inside <pre> keeps its own whitespace and is left alone; long tokens may still wrap.
 */
export const keepFlags = (html: string) =>
  html.replace(/(?<!<pre[^>]*>)<code>([^<]*)<\/code>/g, (_, inner: string) =>
    `<code>${inner.replace(/[^\s]*-[^\s]*/g, (t) => (t.length <= 24 ? `<no-break>${t}</no-break>` : t))}</code>`,
  );

export function shell(o: Shell) {
  const description = o.description ?? defaultDescription;
  const full = o.path === "/" ? o.title : `${o.title} · cass`;
  const nav = o.nav ?? site(o.path);
  // Both fonts are preloaded: every page sets mono text in its first screen (kickers, the search key, code),
  // and without a preload that font is only requested after the first layout, so it swaps in late.
  return `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover"><meta name="theme-color" content="#0a0b12"><meta name="color-scheme" content="dark"><title>${escape(full)}</title><meta name="description" content="${escape(description)}">${o.noindex ? `<meta name="robots" content="noindex">` : `<link rel="canonical" href="${origin + o.path}">`}<meta property="og:type" content="website"><meta property="og:site_name" content="cass"><meta property="og:title" content="${escape(full)}"><meta property="og:description" content="${escape(description)}"><meta property="og:url" content="${host + o.path}"><meta property="og:image" content="${host + o.share.src}"><meta property="og:image:type" content="image/jpeg"><meta property="og:image:width" content="1200"><meta property="og:image:height" content="630"><meta property="og:image:alt" content="${escape(o.share.alt)}"><meta name="twitter:card" content="summary_large_image"><meta name="twitter:title" content="${escape(full)}"><meta name="twitter:description" content="${escape(description)}"><meta name="twitter:image" content="${host + (o.share.wide ?? o.share.src)}"><meta name="twitter:image:alt" content="${escape(o.share.alt)}"><link rel="icon" href="/icon.svg" type="image/svg+xml"><link rel="preload" href="/fonts/inter-latin.woff2" as="font" type="font/woff2" crossorigin><link rel="preload" href="/fonts/mono-latin.woff2" as="font" type="font/woff2" crossorigin><link rel="stylesheet" href="${o.version("/site.css")}">${o.head ?? ""}<script type="module" src="${o.version("/site.js")}"></script></head>
<body class="${o.solid ? "solid" : ""}"><a class="skip" href="#main">Skip to content</a><header class="top"><div class="bar"><a href="/" class="brand" aria-label="cass home">${mark}<span>cass</span></a><nav class="chapters" aria-label="${o.nav ? "Chapters" : "Site"}">${nav}</nav><div class="tools">${o.nav ? `<a class="toollink" href="/docs/">Docs</a>` : ""}<a class="find" href="/search/" data-palette aria-label="Search docs (press /)">${icon("search")}<span>Search docs</span><kbd aria-hidden="true">/</kbd></a><a class="btn go sm gh" href="${repo}">GitHub${icon("out")}</a><details class="menu"><summary aria-label="Menu">${icon("menu")}</summary><nav aria-label="Menu">${o.nav ? o.nav : ""}${site(o.path)}<a href="/search/">Search docs</a><a class="btn go" href="${repo}">GitHub${icon("out")}</a></nav></details></div></div><span class="progress" aria-hidden="true"><i></i></span></header>
<main id="main">${keepFlags(o.body)}</main><footer class="end"><div class="wrap"><div class="end-brand"><a href="/" class="brand">${mark}<span>cass</span></a><p>Every coding agent’s history, in one search. MIT license with an OpenAI/Anthropic rider.</p></div><nav aria-label="Footer"><a href="/docs/">Docs</a><a href="/search/">Search docs</a><a href="/readme.md" download>README.md</a><a href="${repo}/releases">Releases</a><a href="${repo}/blob/main/CHANGELOG.md">Changelog</a><a href="${repo}">GitHub</a></nav><p class="stamp">v${version} · built from <a href="${repo}/commit/${buildCommit}"><code>${buildCommit}</code></a></p></div></footer></body></html>`;
}
