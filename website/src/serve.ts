/** A local preview of out/, with the same 404 page the Worker serves. */
import { existsSync, statSync } from "node:fs";
import { join, resolve } from "node:path";

const out = resolve(import.meta.dir, "../out");
const port = Number(process.env.PORT ?? 4173);
Bun.serve({
  port,
  fetch(request) {
    const path = decodeURIComponent(new URL(request.url).pathname);
    let file = join(out, path);
    if (existsSync(file) && statSync(file).isDirectory()) file = join(file, "index.html");
    if (!file.startsWith(out) || !existsSync(file)) return new Response(Bun.file(join(out, "404.html")), { status: 404 });
    return new Response(Bun.file(file), { headers: { "cache-control": "no-store" } });
  },
});
console.log(`Serving out/ at http://localhost:${port}`);
