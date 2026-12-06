/**
 * The README, split at its second-level headings into documentation pages.
 * Links between README sections, links to repository files and images are
 * rewritten so they work on the site.
 */
import MarkdownIt from "markdown-it";
import { blob, readme, repo } from "./facts";
import { escape, icon } from "./parts";

const GROUPS: [name: string, blurb: string, slugs: string[]][] = [
  ["Start here", "Install, first run and what cass can do for you.",["introduction", "quickstart", "why-this-exists", "screenshots", "use-cases-workflows", "system-requirements"]],
  ["Search", "Modes, query syntax, ranking and how sessions become records.", ["key-features", "query-language-reference", "ranking-scoring-explained", "the-normalization-pipeline", "deduplication-strategy"]],
  ["For agents", "Robot mode, answer packs, stable contracts and multi-agent coordination.",["agent-quickstart-robot-mode", "ai-automation-mode", "agent-mail-fallback-when-mcp-tools-are-not-exposed"]],
  ["The terminal UI", "Keys, views, themes and bookmarks.", ["complete-keyboard-reference", "command-palette", "saved-views", "density-modes", "theme-system", "bookmark-system", "toast-notification-system"]],
  ["Running cass", "Commands, configuration, freshness, recovery and safety.", ["cli-reference", "environment", "watch-mode-internals", "index-resilience-recovery", "integrity-safety", "installer-strategy", "automatic-update-checking", "shell-completions", "troubleshooting"]],
  ["Internals", "Architecture, performance engineering and how the project is built.",["architecture-engineering", "deep-dive-internals", "performance-engineering-caching-warming", "the-connector-interface-polymorphism", "dependency-source-contract", "developer-workflow", "about-contributions"]],
];

/** GitHub's anchor for a heading: lowercase, punctuation and emoji dropped, spaces to hyphens. */
export function githubSlug(text: string) {
  return text
    .trim()
    .toLowerCase()
    .replace(/<[^>]+>/g, "")
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s/g, "-");
}
/** Our anchor for a heading: the GitHub slug without leading, trailing or doubled hyphens. */
export const cleanSlug = (text: string) => githubSlug(text).replace(/-+/g, "-").replace(/^-|-$/g, "");
/** A heading's words, without the emoji the README opens many of them with. */
export const cleanTitle = (text: string) =>
  text
    .replace(/^[^\p{L}\p{N}`]+/u, "")
    .replace(/\s+/g, " ")
    .trim();

export interface Entry {
  slug: string;
  title: string;
  group: string;
  url: string;
  markdown: string;
  /** Third-level headings, for the page's table of contents. */
  sub: { id: string; title: string }[];
  /** Third- and fourth-level headings, for the search palette's direct jumps. */
  jumps: { id: string; title: string }[];
  summary: string;
}

/* ---------- Split ---------- */

interface Raw {
  title: string;
  body: string;
}
const raws: Raw[] = [];
{
  let fence = false;
  let current: Raw = { title: "Introduction", body: "" };
  for (const line of readme.split("\n")) {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    if (!fence && /^## /.test(line)) {
      raws.push(current);
      current = { title: line.slice(3).trim(), body: "" };
      continue;
    }
    current.body += `${line}\n`;
  }
  raws.push(current);
}

const groupOf = new Map<string, string>();
for (const [name, , slugs] of GROUPS) for (const s of slugs) groupOf.set(s, name);

const unordered = raws.map((r): Entry => {
  const title = cleanTitle(r.title);
  const slug = cleanSlug(title);
  let markdown = r.body;
  if (slug === "introduction") {
    // The README's own title, illustration and badges belong to GitHub; the site has its own.
    markdown = markdown
      .replace(/^# .*\n/m, "")
      .replace(/<div align="center">\s*<img[^>]*>\s*<\/div>/, "")
      .replace(/^!\[[^\]]*\]\(https:\/\/img\.shields\.io[^)]*\)\n/gm, "")
      .replace(/^---\s*$/gm, "");
  }
  return { slug, title, group: groupOf.get(slug) ?? "More", url: `/docs/${slug}/`, markdown, sub: [], jumps: [], summary: "" };
});

const order = GROUPS.flatMap(([, , slugs]) => slugs);
export const entries = [...unordered].sort((a, b) => {
  const ia = order.indexOf(a.slug);
  const ib = order.indexOf(b.slug);
  return (ia < 0 ? 999 : ia) - (ib < 0 ? 999 : ib);
});
/** Each group's color, from the site's palette: it tints the group's pages, its card and its share images. */
export const groupColour: Record<string, string> = {
  "Start here": "#7aa2f7",
  Search: "#73daca",
  "For agents": "#9ece6a",
  "The terminal UI": "#e0af68",
  "Running cass": "#7dcfff",
  Internals: "#bb9af7",
  More: "#f7768e",
};
export const colourOf = (group: string) => groupColour[group] ?? "#7aa2f7";

export const groups = [...GROUPS.map(([name, blurb]) => ({ name, blurb })), { name: "More", blurb: "Other sections of the README." }].filter((g) =>
  entries.some((e) => e.group === g.name),
);

/* ---------- Anchors ---------- */

/** Every README heading by its GitHub anchor and by our slug, mapped to the page and fragment it now lives at. */
const anchors = new Map<string, string>();
const bySlug = new Map<string, string>();
for (const e of entries) {
  anchors.set(githubSlug(e.slug === "introduction" ? "" : rawTitle(e)), e.url);
  bySlug.set(e.slug, e.url);
  const seen = new Map<string, number>();
  let fence = false;
  for (const line of e.markdown.split("\n")) {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    const m = !fence && line.match(/^(#{3,6})\s+(.+)$/);
    if (!m) continue;
    const text = m[2]!.trim();
    const id = unique(cleanSlug(cleanTitle(text)) || "section", seen);
    anchors.set(githubSlug(text), `${e.url}#${id}`);
    if (!bySlug.has(id)) bySlug.set(id, `${e.url}#${id}`);
    const plain = { id, title: cleanTitle(text).replace(/`/g, "") };
    if (m[1] === "###") e.sub.push(plain);
    if (m[1] === "###" || m[1] === "####") e.jumps.push(plain);
  }
}
function rawTitle(e: Entry) {
  return raws.find((r) => cleanSlug(cleanTitle(r.title)) === e.slug)!.title;
}
function unique(id: string, seen: Map<string, number>) {
  const n = seen.get(id) ?? 0;
  seen.set(id, n + 1);
  return n ? `${id}-${n}` : id;
}

/** The address of a README heading, by our slug ("search-modes") or a page slug ("key-features"). */
export const ref = (slug: string) => {
  const [page, frag] = slug.split("#");
  if (frag) {
    const base = bySlug.get(page!);
    if (!base) throw new Error(`No docs page "${page}"`);
    return `${base.split("#")[0]}#${frag}`;
  }
  const url = bySlug.get(slug);
  if (!url) throw new Error(`No README heading with the slug "${slug}"`);
  return url;
};

/* ---------- Render ---------- */

const md = new MarkdownIt({ html: true, linkify: false, typographer: false });

/** Assets the README refers to, copied into the site by the build: repository path to site path. */
export const media = new Map<string, string>();

function rewrite(href: string): string {
  if (/^(https?:|mailto:|\/\/)/.test(href)) return href;
  if (href.startsWith("#")) {
    const to = anchors.get(decodeURIComponent(href.slice(1)));
    if (!to) throw new Error(`README link ${href} names no heading`);
    return to;
  }
  const path = href.replace(/^\.\//, "");
  if (/^docs\/assets\/.+\.(webp|png|jpe?g|gif|svg)$/i.test(path)) {
    const to = `/media/readme/${path.split("/").pop()}`;
    media.set(path, to);
    return to;
  }
  return path.endsWith("/") ? `${repo}/tree/main/${path}` : blob(path);
}

md.core.ruler.push("cass_links", (state) => {
  for (const block of state.tokens) {
    for (const t of block.children ?? []) {
      if (t.type === "link_open") {
        const href = t.attrGet("href");
        if (href) t.attrSet("href", rewrite(String(href)));
        if (href && /^https?:/.test(String(t.attrGet("href")))) t.attrSet("rel", "noopener");
      }
      if (t.type === "image") {
        const src = t.attrGet("src");
        if (src) t.attrSet("src", rewrite(String(src)));
        t.attrSet("loading", "lazy");
      }
    }
  }
});

md.renderer.rules.fence = (tokens, idx) => {
  const t = tokens[idx]!;
  const lang = t.info.trim().split(/\s+/)[0] ?? "";
  const label = lang === "mermaid" ? "Mermaid diagram source" : lang;
  return `<div class="code${lang === "mermaid" ? " mermaid-src" : ""}">${label ? `<span class="lang">${escape(label)}</span>` : ""}<pre tabindex="0"><code${lang ? ` class="language-${escape(lang)}"` : ""}>${escape(t.content)}</code></pre></div>\n`;
};
// Each scrollable table is a named region, numbered so that the names on one page differ.
// A table of two columns (a name and what it does) is marked `t2`: on a phone docs.css stacks each row
// instead of scrolling it sideways, and the explicit roles keep it a table for assistive technology
// once its display changes.
md.renderer.rules.table_open = (tokens, idx, _options, env) => {
  const counter = env as { tables?: number };
  counter.tables = (counter.tables ?? 0) + 1;
  let columns = 0;
  for (let i = idx + 1; i < tokens.length && tokens[i]!.type !== "tr_close"; i++) if (tokens[i]!.type === "th_open") columns++;
  return `<div class="table-wrap${columns === 2 ? " t2" : ""}" tabindex="0" role="region" aria-label="Table ${counter.tables}"><table role="table">\n`;
};
md.renderer.rules.table_close = () => "</table></div>\n";
for (const [rule, role] of [
  ["thead_open", "rowgroup"],
  ["tbody_open", "rowgroup"],
  ["tr_open", "row"],
  ["th_open", "columnheader"],
  ["td_open", "cell"],
] as const) {
  md.renderer.rules[rule] = (tokens, idx, options, _env, self) => {
    tokens[idx]!.attrSet("role", role);
    return self.renderToken(tokens, idx, options);
  };
}

export function render(entry: Entry) {
  const seen = new Map<string, number>();
  const env = {};
  const tokens = md.parse(entry.markdown, env);
  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i]!;
    if (t.type !== "heading_open") continue;
    const text = tokens[i + 1]!.content;
    const id = unique(cleanSlug(cleanTitle(text)) || "section", seen);
    t.attrSet("id", id);
    // The page title is the h1; the README's h3 become h2 and so on, so no level is skipped.
    const level = Number(t.tag.slice(1));
    const tag = `h${Math.max(2, level - 1)}`;
    t.tag = tag;
    tokens[i + 2]!.tag = tag;
    const inline = tokens[i + 1]!;
    // Headings keep their words and drop the emoji the README opens many of them with.
    const first = inline.children?.[0];
    if (first?.type === "text") first.content = first.content.replace(/^[^\p{L}\p{N}`"'(\[]+/u, "");
    inline.children = [
      ...(inline.children ?? []),
      Object.assign(new (t.constructor as any)("html_inline", "", 0), {
        content: `<a class="anchor" href="#${id}" aria-label="Link to this section" data-pagefind-ignore="all">#</a>`,
      }),
    ];
  }
  // Raw HTML blocks in the README can carry repository-relative image paths.
  for (const t of tokens) {
    if (t.type === "html_block" || t.type === "html_inline")
      t.content = t.content.replace(/src="([^"]+)"/g, (_, src: string) => `src="${rewrite(src)}" loading="lazy"`);
    for (const c of t.children ?? [])
      if (c.type === "html_inline") c.content = c.content.replace(/src="([^"]+)"/g, (_, src: string) => `src="${rewrite(src)}" loading="lazy"`);
  }
  const html = md.renderer.render(tokens, md.options, env);
  // A summary for search results and link previews: the first paragraph, as plain text.
  const first = tokens.findIndex((t) => t.type === "paragraph_open");
  const plain =
    first >= 0
      ? tokens[first + 1]!.content
          .replace(/`([^`]+)`/g, "$1")
          .replace(/\*\*?([^*]+)\*\*?/g, "$1")
          .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
          .replace(/<[^>]+>/g, "")
          .replace(/\s+/g, " ")
          .trim()
      : "";
  // Cut at a word boundary, so a description never ends mid-word.
  entry.summary = plain.length <= 220 ? plain : `${plain.slice(0, 220).replace(/\s+\S*$/, "")}…`;
  return html;
}

/* ---------- Pages ---------- */

export function docPage(entry: Entry, html: string) {
  const i = entries.indexOf(entry);
  const prev = entries[i - 1];
  const next = entries[i + 1];
  const toc = entry.sub.length
    ? `<nav class="toc" aria-label="On this page"><p class="micro">On this page</p><ul>${entry.sub.map((s) => `<li><a href="#${s.id}">${escape(s.title)}</a></li>`).join("")}</ul></nav>`
    : "";
  const side = `<nav class="docnav" aria-label="Documentation">${groups
    .map(
      (g) =>
        `<p class="micro" style="--chapter:${colourOf(g.name)}"><span class="dot on" aria-hidden="true"></span>${escape(g.name)}</p><ul>${entries
          .filter((e) => e.group === g.name)
          .map((e) => `<li><a href="${e.url}"${e === entry ? ' aria-current="page"' : ""}>${escape(e.title)}</a></li>`)
          .join("")}</ul>`,
    )
    .join("")}</nav>`;
  const pager = `<nav class="pager" aria-label="Previous and next">${prev ? `<a class="prev" href="${prev.url}"><small>${icon("left")}Previous</small><span>${escape(prev.title)}</span></a>` : "<span></span>"}${next ? `<a class="next" href="${next.url}"><small>Next${icon("right")}</small><span>${escape(next.title)}</span></a>` : ""}</nav>`;
  // What the page holds, at a glance: its sections and a reading time at about 230 words a minute.
  const words = entry.markdown.split(/\s+/).filter(Boolean).length;
  const meta = [
    entry.sub.length ? `${entry.sub.length} section${entry.sub.length === 1 ? "" : "s"}` : "",
    `${Math.max(1, Math.round(words / 230))} min read`,
    `page ${i + 1} of ${entries.length}`,
  ].filter(Boolean);
  return `<div class="docs wrap"><aside class="docs-side" aria-label="All documentation pages">${side}</aside><article class="doc" style="--chapter:${colourOf(entry.group)}" data-pagefind-body><header class="doc-head"><p class="kick small"><a href="/docs/">Docs</a><span aria-hidden="true">/</span>${escape(entry.group)}</p><h1 class="d2">${escape(entry.title)}</h1><p class="doc-meta" data-pagefind-ignore>${meta.map((m) => `<span>${m}</span>`).join("")}</p></header>${
    toc ? `<details class="toc-mobile"><summary>On this page</summary>${toc}</details>` : ""
  }<div class="prose">${html}</div><footer class="doc-foot"><a class="more" href="${blob("README.md")}">Edit on GitHub${icon("out")}</a>${pager}</footer></article><aside class="docs-toc" aria-label="Sections of this page">${toc}</aside></div>`;
}

export function library() {
  return `<section class="libhead"><div class="wrap"><p class="kick"><span class="dot on" aria-hidden="true"></span>Documentation</p><h1 class="d2">The whole README, <em class="g">one page per topic</em>.</h1><p class="lede">The complete cass README, split by topic and searchable. Press <kbd>/</kbd> anywhere to search, or download it as one <a class="txt" href="/readme.md" download>Markdown file</a>.</p></div></section><div class="wrap libgrid">${groups
    .map(
      (g) =>
        `<section class="libgroup" style="--chapter:${colourOf(g.name)}" aria-labelledby="g-${cleanSlug(g.name)}"><p class="micro">${((n) => `${n} page${n === 1 ? "" : "s"}`)(entries.filter((e) => e.group === g.name).length)}</p><h2 id="g-${cleanSlug(g.name)}">${escape(g.name)}</h2><p>${escape(g.blurb)}</p><ul>${entries
          .filter((e) => e.group === g.name)
          .map((e) => `<li><a href="${e.url}"><strong>${escape(e.title)}</strong>${e.sub.length ? `<span>${e.sub.length} ${e.sub.length === 1 ? "part" : "parts"}</span>` : ""}</a></li>`)
          .join("")}</ul></section>`,
    )
    .join("")}</div>`;
}
