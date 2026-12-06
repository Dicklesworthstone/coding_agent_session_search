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
/** A static file's address with its content hash, so a deploy never mixes two versions. */
function asset(file: string) {
  if (!versions.has(file)) versions.set(file, `${file}?v=${hash(readFileSync(join(root, "static", file)))}`);
  return versions.get(file)!;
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
  define: { CASS_ENGINE_WASM: JSON.stringify(engineUrl), CASS_ENGINE_WORKER: JSON.stringify(workerUrl), CASS_DEMO_CORPUS: JSON.stringify(corpusUrl) },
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
function share(id: string, alt?: string): Shell["share"] {
  const file = (name: string) => {
    const path = `/media/share/${name}.jpg`;
    const disk = join(root, path);
    return existsSync(disk) ? `${path}?v=${hash(readFileSync(disk))}` : undefined;
  };
  const fallback = id.startsWith("docs") ? "docs" : "home";
  const text =
    alt ??
    (fallback === "home"
      ? `cass: every coding agent's history, in one search. Beside the headline, a diagram of the sessions of ${agents.length} coding agents flowing into one local index, read as a terminal UI, robot JSON, an MCP server or HTML exports.`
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
emit(
  "_headers",
  "/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n/fonts/*\n  Cache-Control: public, max-age=31536000, immutable\n",
);
console.log(`Built cass ${version}: home, ${entries.length} docs pages, ${media.size} README images.`);
console.log(`Live demos: ${live.corpus.conversations} sessions (${live.corpus.messages} messages) from ${live.corpus.source}, indexed by engine.wasm in ${live.indexed.ms.total.toFixed(0)} ms.`);
