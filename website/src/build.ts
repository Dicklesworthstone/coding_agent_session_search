import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { captured } from "./captured";
import { agents } from "./agents";
import { docPage, entries, groups, library, media, ref, render } from "./docs";
import { readme, repo, repoRoot, version } from "./facts";
import { live } from "./figures/live-prerender";
import { home, homeNav } from "./home";
import { defaultDescription, origin, shell, type Shell } from "./layout";
import { icon } from "./parts";

const root = resolve(import.meta.dir, "..");
const out = join(root, "out");
// The terminal output and screenshots are recorded from a cass binary; say so when it is not this version.
if (captured.version !== `cass ${version}`)
  console.warn(`Note: the site's captures are from ${captured.version}, but the repository is at ${version}. Run \`bun run capture\` to refresh them.`);
// Pagefind leaves content-addressed shards from earlier runs in its output directory.
rmSync(out, { recursive: true, force: true });

function emit(path: string, data: string | Uint8Array) {
  const dest = join(out, path);
  mkdirSync(dirname(dest), { recursive: true });
  writeFileSync(dest, data);
}
const hash = (data: string | Uint8Array) => Bun.hash(data).toString(16).padStart(16, "0").slice(0, 10);
const versions = new Map<string, string>();
/**
 * A static file as served (a stylesheet minified), named by a hash of those bytes, so a deploy never mixes two
 * versions and browsers keep it without asking again (_headers): a returning reader's first paint does not wait on a
 * round trip per stylesheet. A changed file, or a change in how it is minified, gets a new name.
 */
function asset(file: string) {
  let url = versions.get(file);
  if (!url) {
    const source = readFileSync(join(root, "static", file));
    const bytes = file.endsWith(".css") ? minifyCss(source.toString("utf8")) : source;
    const [, name, ext] = /^\/(.+)\.(\w+)$/.exec(file)!;
    url = `/${name}-${hash(bytes)}.${ext}`;
    emit(url, bytes);
    versions.set(file, url);
  }
  return url;
}

/**
 * A stylesheet without its comments and indentation: every run of whitespace becomes one space, and none is
 * kept beside `{ } ; ,`, where CSS ignores it. Strings and escapes (with the space that may end one) are copied
 * as written. Nothing else changes, so the browser reads the same rules.
 */
function minifyCss(css: string) {
  let out = "";
  let gap = false;
  const tight = (c: string | undefined) => c === "{" || c === "}" || c === ";" || c === ",";
  for (let i = 0; i < css.length; ) {
    const c = css[i]!;
    if (c === "/" && css[i + 1] === "*") {
      const end = css.indexOf("*/", i + 2);
      i = end < 0 ? css.length : end + 2;
      gap = true;
      continue;
    }
    if (c === " " || c === "\n" || c === "\t" || c === "\r" || c === "\f") {
      gap = true;
      i++;
      continue;
    }
    if (gap && out && !tight(out.at(-1)) && !tight(c)) out += " ";
    gap = false;
    if (c === '"' || c === "'") {
      let j = i + 1;
      while (j < css.length && css[j] !== c) j += css[j] === "\\" ? 2 : 1;
      out += css.slice(i, j + 1);
      i = j + 1;
      continue;
    }
    if (c === "\\") {
      // A hex escape runs up to six digits and may end with one whitespace character, which belongs to it.
      let j = i + 1;
      while (j < css.length && j - i <= 6 && /[0-9a-f]/i.test(css[j]!)) j++;
      j = j === i + 1 ? j + 1 : /[ \n\t\r\f]/.test(css[j] ?? "") ? j + 1 : j;
      out += css.slice(i, j);
      i = j;
      continue;
    }
    out += c;
    i++;
  }
  return out;
}

/* ---------- The live engine ---------- */
// cass's own code compiled to WebAssembly (wasm/, built by `bun run wasm`), at a content-addressed
// address. Client code reads it as CASS_ENGINE_WASM (wasm/engine.ts exports it as `engineUrl`).
const engineFile = join(root, "wasm/pkg/engine.wasm");
if (!existsSync(engineFile)) throw new Error(`${engineFile} is missing; run \`bun run wasm\``);
const engineBytes = readFileSync(engineFile);
const engineUrl = `/assets/engine-${hash(engineBytes)}.wasm`;
emit(engineUrl, engineBytes);
// The sample archive the live demos search, as the worker indexes it (figures/live-prerender.ts).
const corpusUrl = `/assets/corpus-${hash(live.corpus.json)}.json`;
emit(corpusUrl, live.corpus.json);
// The connectors figure's sample sessions, which the page's engine parses (figures/formats.ts).
const formatsUrl = `/assets/formats-${hash(live.formats.json)}.json`;
emit(formatsUrl, live.formats.json);
// The worker that runs the engine, bundled on its own: it shares no code with the page.
const workerBundle = await Bun.build({
  entrypoints: [join(root, "src/client/worker.ts")],
  target: "browser",
  format: "esm",
  minify: true,
  naming: { entry: "[name]-[hash].[ext]" },
});
if (!workerBundle.success) throw new AggregateError(workerBundle.logs, "The engine's worker did not bundle");
const workerFile = workerBundle.outputs.find((f) => f.kind === "entry-point")!;
const workerUrl = `/assets/${workerFile.path.replace(/^\.?\//, "")}`;
emit(workerUrl, new Uint8Array(await workerFile.arrayBuffer()));

/* ---------- Scripts ---------- */
const bundle = await Bun.build({
  entrypoints: [join(root, "src/client/home.ts")],
  target: "browser",
  format: "esm",
  splitting: true,
  minify: true,
  naming: { entry: "[name]-[hash].[ext]", chunk: "[name]-[hash].[ext]" },
  define: {
    CASS_ENGINE_WASM: JSON.stringify(engineUrl),
    CASS_ENGINE_WORKER: JSON.stringify(workerUrl),
    CASS_DEMO_CORPUS: JSON.stringify(corpusUrl),
    CASS_FORMAT_SAMPLES: JSON.stringify(formatsUrl),
  },
});
if (!bundle.success) throw new AggregateError(bundle.logs, "The figures did not bundle");
let client = "";
for (const file of bundle.outputs) {
  const path = `/assets/${file.path.replace(/^\.?\//, "")}`;
  if (file.kind === "entry-point") client = path;
  emit(path, new Uint8Array(await file.arrayBuffer()));
}

/* ---------- Pages ---------- */
/** The link-preview card for a page, drawn by stills.ts: home, docs, or docs/<slug> for one docs page. */
const altFile = join(root, "media/share/alt.json");
const cardAlts: Record<string, string> = existsSync(altFile) ? JSON.parse(readFileSync(altFile, "utf8")) : {};
function share(id: string, alt?: string): Shell["share"] {
  const file = (name: string) => {
    const path = `/media/share/${name}.jpg`;
    const disk = join(root, path);
    return existsSync(disk) ? `${path}?v=${hash(readFileSync(disk))}` : undefined;
  };
  const fallback = id.startsWith("docs") ? "docs" : "home";
  // What the card shows, as stills.ts wrote it when it drew the card (media/share/alt.json).
  const shown = file(id) ? id : fallback;
  const text =
    cardAlts[shown] ??
    (shown === id ? alt : undefined) ??
    (fallback === "home"
      ? `cass, which reads the sessions of ${agents.length} coding agents: every coding agent's history, in one search, beside a search of its sample archive answered by cass's own engine.`
      : `The cass documentation: ${entries.length} pages in ${groups.length} groups, from ${groups[0]!.name} to ${groups.at(-1)!.name}.`);
  return {
    src: file(id) ?? file(fallback) ?? "/media/share/home.jpg",
    wide: file(`${id}-wide`) ?? file(`${fallback}-wide`),
    alt: text,
  };
}
const page = (o: Omit<Shell, "version">) => emit(`${o.path}index.html`, shell({ ...o, version: asset }));
// The class is set before first paint, so content waits for its entrance only where scripts run.
const js = `<script>document.documentElement.classList.add("js")</script>`;

// What search engines read about the software itself.
const structured = JSON.stringify({
  "@context": "https://schema.org",
  "@type": "SoftwareApplication",
  name: "cass",
  alternateName: "coding-agent-search",
  description: defaultDescription,
  applicationCategory: "DeveloperApplication",
  operatingSystem: "Linux, macOS, Windows",
  softwareVersion: version,
  url: origin,
  downloadUrl: `${repo}/releases`,
  codeRepository: repo,
  offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
}).replaceAll("<", "\\u003c");

page({
  path: "/",
  share: share("home"),
  title: "cass · Search every coding agent's history",
  body: home(ref),
  nav: homeNav,
  head: `${js}<link rel="stylesheet" href="${asset("/home.css")}"><link rel="modulepreload" href="${client}"><script type="module" src="${client}" onerror="document.documentElement.classList.remove('js')"></script><script type="application/ld+json">${structured}</script>`,
});

for (const entry of entries) {
  const html = render(entry);
  page({
    path: entry.url,
    share: share(`docs/${entry.slug}`, `${entry.title}, a page of the cass documentation in ${entry.group}, beside the list of pages in that group.`),
    title: entry.title,
    description: entry.summary || undefined,
    body: docPage(entry, html),
    head: `${js}<link rel="stylesheet" href="${asset("/docs.css")}">`,
    solid: true,
  });
}
page({
  path: "/docs/",
  share: share("docs"),
  title: "Documentation",
  description: "Every section of the cass README, one page per topic: install, search, robot mode, the terminal UI, configuration and internals.",
  body: library(),
  head: `${js}<link rel="stylesheet" href="${asset("/docs.css")}">`,
  solid: true,
});
const searchBody = `<section class="searchpage wrap"><p class="kick"><span class="dot on" aria-hidden="true"></span>Search the docs</p><h1 class="d2">Search the documentation</h1><form class="searchbox" action="/search/" role="search" data-searchpage><label class="sr" for="q">Search the documentation</label>${icon("search")}<input id="q" name="q" type="search" placeholder="Try “path mappings” or “exit code 7”" autocomplete="off" spellcheck="false" maxlength="240"></form><div class="results" aria-live="polite" data-results><p class="muted">Results appear as you type. Searching needs JavaScript; without it, <a class="txt" href="/docs/">browse the docs</a>.</p></div></section>`;
page({ path: "/search/", share: share("docs"), title: "Search the docs", body: searchBody, head: `${js}<link rel="stylesheet" href="${asset("/docs.css")}">`, solid: true, noindex: true });
emit(
  "404.html",
  shell({
    path: "/404/",
    share: share("home"),
    title: "Page not found",
    body: `<section class="missing wrap"><p class="kick"><span class="dot on" aria-hidden="true"></span>404</p><h1 class="d2">No session matches that address.</h1><p class="lede">The page may have moved when the docs were split by topic. Search for it, or start from the overview.</p><div class="cta"><a class="btn go" href="/search/" data-palette>${icon("search")}Search the docs</a><a class="btn" href="/">Overview</a><a class="btn" href="/docs/">Docs</a></div></section>`,
    head: js,
    solid: true,
    noindex: true,
    version: asset,
  }),
);

/* ---------- Files ---------- */
emit("readme.md", readme);
// What the search palette can jump to without loading the index.
emit(
  "jump.json",
  JSON.stringify({ sections: entries.flatMap((e) => [[e.group, e.title, e.url], ...e.jumps.map((s) => [e.title, s.title, `${e.url}#${s.id}`])]) }),
);
cpSync(join(root, "static"), out, { recursive: true });
// The stylesheets block the first paint, and a fifth of their bytes are comments and indentation. These copies keep
// the addresses pages linked before asset() (`/site.css?v=…`), for a page a browser restores from an earlier deploy.
for (const sheet of ["site.css", "home.css", "docs.css"]) emit(sheet, minifyCss(readFileSync(join(root, "static", sheet), "utf8")));
cpSync(join(root, "media"), join(out, "media"), { recursive: true });
for (const [from, to] of media) emit(to, readFileSync(join(repoRoot, from)));
for (const [font, pkg, file] of [
  ["inter-latin", "inter", "inter-latin-opsz-normal"],
  ["mono-latin", "jetbrains-mono", "jetbrains-mono-latin-wght-normal"],
] as const) {
  const dir = join(root, "node_modules/@fontsource-variable", pkg);
  emit(`fonts/${font}.woff2`, readFileSync(join(dir, "files", `${file}.woff2`)));
  emit(`fonts/${pkg}-license.txt`, readFileSync(join(dir, "LICENSE")));
}
emit(
  "sitemap.xml",
  `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${["/", "/docs/", ...entries.map((e) => e.url)]
    .map((p) => `<url><loc>${origin}${p}</loc></url>`)
    .join("")}</urlset>`,
);
emit("robots.txt", `User-agent: *\nAllow: /\nSitemap: ${origin}/sitemap.xml\n`);
// asset()'s files are listed by exact name, not a pattern: rules apply to 404s as well, and a browser would keep a
// 404 for a year if it asked for a new name while a deploy was still reaching the server that answered.
emit(
  "_headers",
  ["/assets/*", "/fonts/*", ...versions.values()].map((path) => `${path}\n  Cache-Control: public, max-age=31536000, immutable\n`).join(""),
);
console.log(`Built cass ${version}: home, ${entries.length} docs pages, ${media.size} README images.`);
console.log(`Live demos: ${live.corpus.conversations} sessions (${live.corpus.messages} messages) from ${live.corpus.source}, indexed by engine.wasm in ${live.indexed.ms.total.toFixed(0)} ms.`);
