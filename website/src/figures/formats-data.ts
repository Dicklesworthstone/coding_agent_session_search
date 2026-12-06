/**
 * The connectors figure's markup: a session as its agent wrote it to disk, beside the conversation cass's
 * connector made of it. The build draws the first agent with these functions (figures/live-prerender.ts) and
 * the page draws every later one with the same functions (figures/formats.ts).
 *
 * The files are the sample home's (capture/sample-home.ts), the ones the captures read. The conversations
 * come from cass's own code: for most agents franken-agent-detection's connectors compiled into the page's
 * engine (`parse`), for Codex and OpenCode what cass stored when the site was captured (`cass archive export`).
 * Nothing here parses a session.
 */
import type { ConversationIn, ParsedConversation } from "../../wasm/engine";
import { bySlug } from "../agents";
import { escape } from "../parts";

export interface SampleFile {
  /** Under the home directory, as the agent writes it. */
  path: string;
  text: string;
}
export interface FormatSample {
  slug: string;
  files: SampleFile[];
  /** "live": the page's engine parses `files`; "captured": `conversation` is what cass stored. */
  source: "live" | "captured";
  /** The conversation: the build engine's parse of `files` (live), or cass's export (captured). */
  conversation: ParsedConversation | ConversationIn;
  /** The connector that read it, as franken-agent-detection names it (live only). */
  connector?: string;
}
/** The figure's samples, in the order of its tabs. */
export const SAMPLE_ORDER = ["claude_code", "codex", "gemini", "cline", "opencode", "copilot_cli", "amp", "pi_agent", "factory", "aider"];
export const FIRST = "claude_code";

/* ---------- The file on disk ---------- */

const KIND: Record<string, string> = { jsonl: "JSONL", json: "JSON", md: "Markdown" };
const kindOf = (path: string) => (path.endsWith(".jsonl") ? "jsonl" : path.endsWith(".md") ? "md" : "json");
const size = (n: number) => (n < 1024 ? `${n} B` : `${(n / 1024).toFixed(1)} KB`);
const bytes = (s: string) => new TextEncoder().encode(s).length;

/** JSON, coloured: keys, strings, numbers, literals and punctuation. The text is left exactly as written. */
function tintJson(text: string) {
  const re = /("(?:[^"\\\n]|\\.)*")(\s*:)?|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|\b(true|false|null)\b|([{}[\],])/g;
  let out = "";
  let at = 0;
  for (const m of text.matchAll(re)) {
    out += escape(text.slice(at, m.index));
    if (m[1]) out += m[2] ? `<i class="k">${escape(m[1])}</i>${escape(m[2])}` : `<i class="s">${escape(m[1])}</i>`;
    else if (m[3]) out += `<i class="n">${m[3]}</i>`;
    else if (m[4]) out += `<i class="b">${m[4]}</i>`;
    else out += `<i class="p">${escape(m[5]!)}</i>`;
    at = m.index! + m[0].length;
  }
  return out + escape(text.slice(at));
}

/** Aider's Markdown log: `#### ` lines are what the user typed, `> ` lines are commands, `# ` the session header. */
function tintMd(line: string) {
  if (line.startsWith("#### ")) return `<i class="u">${escape(line)}</i>`;
  if (line.startsWith("# ")) return `<i class="h">${escape(line)}</i>`;
  if (line.startsWith("> ")) return `<i class="c">${escape(line)}</i>`;
  return escape(line);
}

/** One file, one numbered line per line of the file (JSONL: one record per line). */
export function fileHtml(f: SampleFile, open = true, sized = false) {
  const kind = kindOf(f.path);
  const lines = f.text.replace(/\n$/, "").split("\n");
  const body = lines.map((l) => `<span class="ln">${(kind === "md" ? tintMd(l) : tintJson(l)) || " "}</span>`).join("");
  const name = f.path.split("/").at(-1)!;
  const dir = f.path.slice(0, -name.length);
  const head = `<span class="fd-path" title="~/${escape(f.path)}"><span class="fd-dir">~/${escape(dir)}</span><span class="fd-name">${escape(name)}</span></span><span class="fd-size">${sized ? `${size(bytes(f.text))} · ` : ""}${lines.length} ${lines.length === 1 ? "line" : "lines"}</span>`;
  return `<details class="fd fd-${kind}"${open ? " open" : ""}><summary>${head}</summary><pre tabindex="0"><code>${body}</code></pre></details>`;
}

/** The left pane: every file the session is made of. OpenCode writes one per message and per message part. */
export function filesHtml(s: FormatSample) {
  // Long lists of small files start folded after the first three.
  const many = s.files.length > 3;
  return s.files.map((f, i) => fileHtml(f, !many || i < 3, s.files.length > 1)).join("");
}

/* ---------- What cass made of it ---------- */

const pad = (n: number) => String(n).padStart(2, "0");
/** In UTC, so the build and every reader print the same thing. */
function stamp(ms: number | null | undefined, withDay = true) {
  if (!ms) return "";
  const d = new Date(ms < 1e11 ? ms * 1000 : ms);
  const time = `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())}`;
  return withDay ? `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${time}` : time;
}
function span(from: number, to: number) {
  const s = Math.round((to - from) / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${m} min ${s % 60} s` : `${Math.floor(m / 60)} h ${m % 60} min`;
}

type Message = ConversationIn["messages"][number] & { author?: string | null; invocations?: string[] };

function messageHtml(m: Message) {
  const tools = (m.invocations ?? []).map((t) => `<span class="nc-tool">${escape(t)}</span>`).join("");
  const author = m.author && m.author !== m.role ? `<span class="nc-author">${escape(m.author)}</span>` : "";
  return `<li class="nc-msg ${escape(m.role)}"><p class="nc-m"><span class="nc-role">${escape(m.role)}</span>${m.created_at ? `<time>${stamp(m.created_at, false)}</time>` : ""}${author}${tools}</p><p class="nc-text">${escape(m.text)}</p></li>`;
}

/** The right pane: the conversation record cass indexes, field by field, then its messages. */
export function conversationHtml(c: ParsedConversation | ConversationIn) {
  const ended = (c as ParsedConversation).ended_at;
  const a = bySlug.get(c.agent);
  const rows: [string, string][] = [
    ["agent", `<span class="agent" style="--a:${a?.color ?? "#8088ae"}"><span class="glyph" aria-hidden="true">${a?.glyph ?? "•"}</span><code>${escape(c.agent)}</code></span>`],
    ["workspace", c.workspace ? `<code>${escape(c.workspace)}</code>` : `<span class="nc-none">none</span>`],
    ["title", c.title ? escape(c.title) : `<span class="nc-none">none</span>`],
  ];
  if (c.started_at) rows.push(["started_at", `${stamp(c.started_at)} <span class="nc-utc">UTC</span>`]);
  if (c.started_at && ended && ended > c.started_at) rows.push(["ended_at", `${stamp(ended, false)} <span class="nc-utc">· ${span(c.started_at, ended)}</span>`]);
  const msgs = c.messages as Message[];
  const roles = [...msgs.reduce((m, x) => m.set(x.role, (m.get(x.role) ?? 0) + 1), new Map<string, number>())].map(([r, n]) => `${n} ${r}`).join(" · ");
  const tools = msgs.reduce((n, m) => n + (m.invocations?.length ?? 0), 0);
  rows.push(["messages", `<b>${msgs.length}</b> <span class="nc-utc">${escape(roles)}${tools ? ` · ${tools} tool ${tools === 1 ? "call" : "calls"}` : ""}</span>`]);
  return `<dl class="nc-head">${rows.map(([k, v]) => `<div><dt>${k}</dt><dd>${v}</dd></div>`).join("")}</dl><ol class="nc-msgs">${msgs.map(messageHtml).join("")}</ol>`;
}

/** The pair, with the labels that say where each side came from. */
export function sampleHtml(s: FormatSample, version: string) {
  const a = bySlug.get(s.slug)!;
  const main = s.files[0]!;
  const total = s.files.reduce((n, f) => n + bytes(f.text), 0);
  const disk = `${s.files.length} ${s.files.length === 1 ? "file" : "files"} · ${size(total)} · ${KIND[kindOf(main.path)]}`;
  const via =
    s.source === "live"
      ? `<span class="fp-via-k">connector</span><code>${escape(s.connector ?? s.slug)}</code>`
      : `<span class="fp-via-k">cass</span><code>${escape(version.replace(/^cass /, ""))}</code>`;
  const made = s.source === "live" ? "Normalized by cass" : `Stored by ${escape(version)}`;
  return `<div class="fp" style="--a:${a.color}"><section class="fp-disk" aria-label="The session on disk"><header class="fp-h"><p class="micro">On disk</p><p class="fp-sub">${disk}</p>${s.source === "live" ? `<button type="button" class="fp-edit" data-edit aria-pressed="false">Edit the file</button>` : ""}</header><div class="fp-files">${filesHtml(s)}</div></section><div class="fp-via" aria-hidden="true"><span class="fp-arrow"></span>${via}<span class="fp-arrow"></span></div><section class="fp-made" aria-label="${s.source === "live" ? "The conversation cass's connector made of it" : "The conversation cass stored"}"><header class="fp-h"><p class="micro">${made}</p><p class="fp-sub" data-fp-how>${s.source === "live" ? "franken-agent-detection, in this tab" : "<code>cass archive export</code>"}</p></header><div class="nc" tabindex="0">${conversationHtml(s.conversation)}</div></section></div>`;
}

/** Under the figure: how much went in and what came out. */
export const formatsReadout = (s: FormatSample) =>
  `<span><b>${s.files.length}</b> ${s.files.length === 1 ? "file" : "files"} in</span><span><b>1</b> conversation, <b>${s.conversation.messages.length}</b> ${s.conversation.messages.length === 1 ? "message" : "messages"} out</span>`;

/** The tabs: one per agent with a sample. */
export const tabsHtml = (on: string) =>
  SAMPLE_ORDER.map((slug) => {
    const a = bySlug.get(slug)!;
    return `<button type="button" data-agent="${slug}" aria-pressed="${slug === on}" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</button>`;
  }).join("");

export { signature } from "./live-data";
