/**
 * How the demo engine read a query: its grouping, the match type cass would
 * stamp on the hits, and any recovery from unbalanced input.
 */
import { escape } from "../parts";
import type { Result } from "./engine";

export function parseInfo(r: Result) {
  const grouping = r.structure ? `<code>${escape(r.structure)}</code>` : `<span class="muted">Type a query</span>`;
  const recovered = r.parsed.notes.length ? `<div><dt>Recovered</dt><dd>${escape(r.parsed.notes.join("; "))}</dd></div>` : "";
  return `<div><dt>Reads as</dt><dd>${grouping}</dd></div><div><dt>match_type</dt><dd><code>${r.matchType}</code></dd></div>${recovered}`;
}
