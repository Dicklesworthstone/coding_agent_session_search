/**
 * The redaction figure's markup, as HTML strings, drawn from one reply of the engine's `redact` (cass's
 * `redact_content` and its sixteen patterns, compiled to WebAssembly). The build draws the first sample with
 * these (figures/redact-prerender.ts) and the page draws every later reply with the same functions
 * (figures/redact.ts), so one reply gives one markup whichever side drew it.
 *
 * Nothing here decides what is a secret: every span, offset and pattern name comes from the engine.
 */
import type { RedactReply } from "../../wasm/engine";
import { escape } from "../parts";
import { signature } from "./engine-view";

export { signature };

/** cass's marker (src/indexer/redact_secrets.rs). */
export const MARKER = "[REDACTED]";

type Span = RedactReply["spans"][number];

/** One redaction as the output shows it: the secret it replaced (seen only while it collapses), the marker, and the patterns that caught it. */
function mark(s: Span) {
  const tag = s.patterns.length ? s.patterns.join(" · ") : "redacted";
  return `<span class="rx-x" data-k="${signature(`${s.text}\u0000${s.patterns.join()}`)}"><mark class="rx-m"><span class="rx-was" aria-hidden="true">${escape(s.text)}</span><span class="rx-r">${MARKER}</span></mark><span class="rx-tag"><span class="sr"> caught by </span>${escape(tag)}</span></span>`;
}

/**
 * A marker in JSON content. cass redacts JSON field by field (a field named like a secret loses its value
 * whatever it holds) and runs the patterns over the other values, then re-serializes the document, so the
 * plain pass's offsets do not locate these.
 */
const fieldMark = `<span class="rx-x rx-field" data-k="field"><mark class="rx-m"><span class="rx-r">${MARKER}</span></mark><span class="rx-tag"><span class="sr"> caught by </span>json-aware pass</span></span>`;

/** What cass stores, with each redaction marked and labeled. */
export function storedHtml(r: RedactReply) {
  if (r.structured) {
    // cass's JSON pass rewrote the document (re-serialized, fields redacted by name), so the plain-pattern
    // offsets no longer index it: mark every marker in the text cass stores.
    return r.text
      .split(MARKER)
      .map((part) => escape(part))
      .join(fieldMark);
  }
  let out = "";
  let at = 0;
  for (const s of r.spans) {
    const [from, to] = s.output;
    out += escape(r.plain_text.slice(at, from)) + mark(s);
    at = to;
  }
  return out + escape(r.plain_text.slice(at));
}

/** The input with each span the engine found marked, for the highlight layer behind the text box. */
export function inputHtml(text: string, spans: { start: number; end: number }[]) {
  let out = "";
  let at = 0;
  for (const s of [...spans].sort((a, b) => a.start - b.start)) {
    if (s.start < at || s.end <= s.start) continue;
    out += `${escape(text.slice(at, s.start))}<mark>${escape(text.slice(s.start, s.end))}</mark>`;
    at = s.end;
  }
  // A trailing newline needs a line after it, as the text box gives it one.
  return `${out}${escape(text.slice(at))}\n`;
}

/** How many spans each pattern caught (a span can be caught by several). */
export function tally(r: RedactReply) {
  const counts = new Map<string, number>();
  for (const s of r.spans) for (const p of s.patterns) counts.set(p, (counts.get(p) ?? 0) + 1);
  return counts;
}

/** Markers in what cass stores: the spans, plus any the JSON pass added. */
export const redactions = (r: RedactReply) => (r.structured ? r.text.split(MARKER).length - 1 : r.spans.length);

/** The line over the output: how many redactions, by how many patterns. */
export function countHtml(r: RedactReply) {
  const n = redactions(r);
  const fired = tally(r).size;
  if (!n) return `<b>0</b> redacted · nothing secret found`;
  return `<b>${n}</b> redacted<span class="rx-by"> · <b>${fired}</b> ${fired === 1 ? "pattern" : "patterns"}${r.structured ? " · JSON by field" : ""}</span>`;
}

/** The sixteen patterns, each with its count: lit when it caught something here. */
export function tallyHtml(names: string[], r: RedactReply) {
  const counts = tally(r);
  return names
    .map((name) => {
      const n = counts.get(name) ?? 0;
      return `<li data-p="${escape(name)}"${n ? " data-on" : ""}><code>${escape(name)}</code><b>${n}</b></li>`;
    })
    .join("");
}
