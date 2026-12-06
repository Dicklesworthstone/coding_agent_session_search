/**
 * cass's engine at build time, for the figures that render an engine answer into the page before any script
 * runs (redaction, ranking). The same engine.wasm the page's worker runs, loaded under Bun, with the sample
 * archive indexed exactly as the worker indexes it: the corpus file the page fetches, default options.
 *
 * Build-only: it reads files. The page's side of these figures is figures/redact.ts and figures/ranking.ts.
 */
import { readFileSync } from "node:fs";
import { loadEngineSync, type ConversationIn } from "../../wasm/engine";
import { captured } from "../captured";
import { escape, icon } from "../parts";
import { engineFile, live } from "./live-prerender";

export const engine = loadEngineSync(readFileSync(engineFile));
export const indexed = engine.index(JSON.parse(live.corpus.json) as ConversationIn[]);
export { live };

/**
 * "Now" for recency, in Unix seconds: midnight UTC on the day the sample archive was captured. The build and
 * every reader pass this same instant to the engine's `rank`, so both draw the same order on any date.
 */
export const archiveNow = Date.parse(`${captured.captured}T00:00:00Z`) / 1000;
if (!Number.isFinite(archiveNow)) throw new Error(`captured.json has no capture date (${captured.captured})`);

const mb = (n: number) => `${(n / 1024 / 1024).toFixed(1)} MB`;

/**
 * The engine badge ("Runs cass's Rust in your browser"), as the hero's (live-prerender.ts `rustBadge`) looks,
 * with what runs behind this figure. Works without scripts (`<details>`).
 */
export function engineBadge(lead: string, rows: [label: string, html: string][]) {
  return `<details class="rust"><summary>${icon("engine")}<span>Runs cass’s Rust in your browser</span><svg class="rust-chev" viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg></summary><div class="rust-pop"><p class="rust-lead">${lead} Compiled to WebAssembly (${mb(live.wasm.compressed)} over the wire), it runs in a worker on this page. Nothing you type leaves the tab.</p><dl>${rows
    .map(([k, v]) => `<div><dt>${escape(k)}</dt><dd>${v}</dd></div>`)
    .join("")}</dl></div></details>`;
}

/** A cass source file as the badge lists it, after checking the module really compiles it in. */
export function source(file: string) {
  if (!live.about.cass_sources.includes(file)) throw new Error(`engine.wasm does not report compiling ${file}; its sources: ${live.about.cass_sources.join(", ")}`);
  return `<code>${escape(file.replace(/^src\//, ""))}</code>`;
}
