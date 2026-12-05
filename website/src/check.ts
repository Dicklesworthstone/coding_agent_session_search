/**
 * Checks the built site: every internal link and asset resolves, every
 * fragment names an element on its page, and the search index exists.
 */
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join, resolve } from "node:path";

const out = resolve(import.meta.dir, "../out");
const pages: string[] = [];
const walk = (dir: string) => {
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) walk(p);
    else if (name.endsWith(".html")) pages.push(p);
  }
};
walk(out);

const ids = new Map<string, Set<string>>();
const idsOf = (file: string) => {
  let s = ids.get(file);
  if (!s) {
    s = new Set([...readFileSync(file, "utf8").matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]!));
    ids.set(file, s);
  }
  return s;
};
const fileFor = (path: string) => {
  const clean = decodeURIComponent(path.split("?")[0]!);
  const direct = join(out, clean);
  if (clean.endsWith("/")) return join(direct, "index.html");
  if (existsSync(direct) && statSync(direct).isFile()) return direct;
  return join(direct, "index.html");
};

const problems: string[] = [];
let links = 0;
for (const page of pages) {
  const html = readFileSync(page, "utf8");
  const rel = page.slice(out.length);
  for (const m of html.matchAll(/\s(?:href|src)="([^"]+)"/g)) {
    const url = m[1]!.replaceAll("&amp;", "&");
    if (/^(https?:|mailto:|data:|#$)/.test(url)) continue;
    links++;
    const [path, frag] = url.split("#");
    const target = path ? fileFor(path) : page;
    if (!existsSync(target)) {
      problems.push(`${rel}: ${url} does not exist`);
      continue;
    }
    if (frag && target.endsWith(".html") && !idsOf(target).has(decodeURIComponent(frag))) problems.push(`${rel}: ${url} names no element`);
  }
  for (const m of html.matchAll(/srcset="([^"]+)"/g))
    for (const part of m[1]!.split(",")) {
      const src = part.trim().split(/\s+/)[0]!;
      if (!existsSync(fileFor(src))) problems.push(`${rel}: srcset ${src} does not exist`);
    }
  if (!/<h1[\s>]/.test(html)) problems.push(`${rel}: no h1`);
  const all = [...html.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]!);
  const dupes = all.filter((id, i) => all.indexOf(id) !== i);
  if (dupes.length) problems.push(`${rel}: duplicate ids ${[...new Set(dupes)].join(", ")}`);
}
if (!existsSync(join(out, "pagefind/pagefind.js"))) problems.push("The Pagefind index is missing; run pagefind --site out");

if (problems.length) {
  console.error(problems.join("\n"));
  console.error(`\n${problems.length} problems in ${pages.length} pages.`);
  process.exit(1);
}
console.log(`Checked ${pages.length} pages and ${links} internal links and assets: all resolve.`);
