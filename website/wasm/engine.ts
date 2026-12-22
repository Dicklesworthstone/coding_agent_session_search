/**
 * The JavaScript side of website/wasm (pkg/engine.wasm): load the module, then call cass's code with
 * plain objects. Works in the browser (main thread or a worker) and in Bun.
 *
 * The module is a wasm32-wasip1 reactor. Its WASI imports are answered by @bjorn3/browser_wasi_shim:
 * the clock (Quill times its own work), random bytes, and an in-memory filesystem mounted at /scan,
 * where `parse` writes the session files the connectors read. Nothing reaches the network or disk.
 *
 * Every call is JSON in, JSON out through two module-owned buffers (website/wasm/src/lib.rs). A call
 * that fails throws an Error with the module's message.
 */
import { ConsoleStdout, File, OpenFile, PreopenDirectory, WASI } from "@bjorn3/browser_wasi_shim";

/* ---------- what goes in ---------- */

export interface MessageIn {
  role: string;
  text: string;
  /** Unix milliseconds (or seconds). */
  created_at?: number | null;
  idx?: number | null;
}
export interface ConversationIn {
  agent: string;
  workspace?: string | null;
  title?: string | null;
  source_path?: string | null;
  started_at?: number | null;
  messages: MessageIn[];
}
export type Mode = "lexical" | "semantic" | "hybrid";
export interface SearchRequest {
  q: string;
  mode?: Mode;
  limit?: number;
  agent?: string;
  agents?: string[];
  workspaces?: string[];
  /** Hybrid: reciprocal rank fusion's K. cass uses 60, the default. */
  k?: number;
  /** Hybrid: also return the top `legs` hits of each leg's own list (`SearchReply.legs`). */
  legs?: number;
}
export type RankingMode = "recent_heavy" | "balanced" | "relevance_heavy" | "match_quality_heavy" | "date_newest" | "date_oldest";
export type MatchType = "exact" | "prefix" | "suffix" | "substring" | "wildcard" | "implicit_wildcard" | "semantic_title" | "semantic_title_body";
export interface RankRequest {
  mode?: RankingMode;
  /** Unix seconds; the module's clock when absent. */
  now?: number;
  hits: { id?: unknown; score: number; created_at?: number | null; match_type?: MatchType }[];
}

/* ---------- what comes out ---------- */

export interface About {
  target: string;
  cass_sources: string[];
  frankensearch: { version: string; rev: string; cass_pins: string; crates: string[]; cass_schema: string };
  franken_agent_detection: { version: string; rev: string; connectors: string[] };
  embedder: { id: string; dimension: number };
  redaction: { patterns: number; fingerprint: string };
}
export interface IndexReport {
  conversations: number;
  messages: number;
  lexical_docs: number;
  skipped_noise: number;
  passages: number;
  redacted_fields: number;
  embedder: { id: string; dimension: number };
  ms: { redact: number; lexical: number; semantic: number; total: number };
}
export interface Hit {
  message: number;
  conversation: number;
  line_number: number;
  agent: string;
  workspace: string | null;
  title: string | null;
  source_path: string;
  role: string;
  created_at: number | null;
  /** The leg's own score in lexical or semantic mode (BM25 or cosine); the RRF score in hybrid. */
  score: number;
  lexical: { rank: number; score: number } | null;
  semantic: { rank: number; score: number } | null;
  match_type: MatchType;
  snippet: string;
  /** UTF-16 [start, end) ranges of `snippet` to highlight. */
  highlights: [number, number][];
  /** Hybrid: what each leg added to `score`, 1 / (K + rank), as frankensearch's rrf_fuse computed it. */
  rrf: { lexical: number | null; semantic: number | null } | null;
}
export interface SearchReply {
  query: string;
  mode: Mode;
  class: "Empty" | "Identifier" | "ShortKeyword" | "NaturalLanguage";
  budgets: { lexical: number | null; semantic: number | null };
  lexical_total: number | null;
  lexical_count: number | null;
  semantic_count: number | null;
  wildcard_fallback: boolean;
  /** The query the lexical leg answered: the original, or its `*term*` retry. */
  lexical_query: string | null;
  /** Hybrid: the K the fusion used. */
  k: number | null;
  hits: Hit[];
  /** Hybrid with `legs`: each leg's own top hits, in its own order, with its own scores. */
  legs: { lexical: Hit[]; semantic: Hit[] } | null;
  ms: Partial<Record<"parse" | "lexical" | "embed" | "vector" | "fuse" | "snippets" | "total", number>>;
}
export interface RedactReply {
  /** What cass stores (`redact_content`). */
  text: string;
  changed: boolean;
  /** The plain-text patterns alone; `spans[].output` index this. */
  plain_text: string;
  /** True when cass's JSON-aware rules redacted more than the patterns. */
  structured: boolean;
  /** UTF-16 offsets into the input, the matched text, and the patterns that match inside it. */
  spans: { start: number; end: number; text: string; patterns: string[]; output: [number, number] }[];
  fingerprint: string;
  fingerprint_matches: boolean;
  ms: number;
  patterns?: { name: string; source: string }[];
}
export interface RankReply {
  mode: RankingMode;
  now: number;
  half_life_days: number;
  weights: { relevance: number; recency: number } | null;
  /** Input positions in ranked order. */
  order: number[];
  hits: { position: number; id: unknown; score: number; created_at: number | null; match_type: MatchType; quality: number; relevance: number; recency: number; blend: number | null }[];
}
export interface ParsedConversation extends ConversationIn {
  external_id: string | null;
  ended_at: number | null;
  source_path: string;
  messages: (MessageIn & { author: string | null; invocations: string[] })[];
}
export interface ParseReply {
  files: number;
  bytes: number;
  conversations: ParsedConversation[];
  connectors: { slug: string; conversations?: number; messages?: number; error?: string; ms: number }[];
  ms: { write: number; total: number };
}

export interface Engine {
  about(): About;
  /** Replaces the archive. Redaction is on unless `redact: false`. */
  index(conversations: ConversationIn[], options?: { redact?: boolean }): IndexReport;
  search(request: SearchRequest): SearchReply;
  redact(text: string, options?: { sources?: boolean }): RedactReply;
  rank(request: RankRequest): RankReply;
  /** `files[].path` is relative to the home directory, as each agent writes it there. */
  parse(files: { path: string; text: string }[], connectors?: string[]): ParseReply;
}

type Exports = Record<string, (n: number) => number> & { memory: WebAssembly.Memory };

/** Replaced by src/build.ts (Bun.build `define`) with the module's fingerprinted address. */
declare const CASS_ENGINE_WASM: string | undefined;
/** Where the site serves engine.wasm (`/assets/engine-<hash>.wasm`); undefined outside the site bundle. */
export const engineUrl: string | undefined = typeof CASS_ENGINE_WASM === "string" ? CASS_ENGINE_WASM : undefined;

async function compile(source: BufferSource | WebAssembly.Module | Response | PromiseLike<Response>) {
  const resolved = await source;
  if (resolved instanceof WebAssembly.Module) return resolved;
  if (!(resolved instanceof Response)) return WebAssembly.compile(resolved);
  if (!resolved.ok) throw new Error(`engine.wasm: HTTP ${resolved.status}`);
  // Streaming compilation needs the application/wasm type; fall back to the bytes without it.
  try {
    return await WebAssembly.compileStreaming(resolved.clone());
  } catch {
    return WebAssembly.compile(await resolved.arrayBuffer());
  }
}

/** The WASI the module sees: stdio and an empty in-memory filesystem at /scan. */
function shim() {
  const stdio = [new OpenFile(new File([])), ConsoleStdout.lineBuffered((l) => console.log(l)), ConsoleStdout.lineBuffered((l) => console.warn(l))];
  // The shim logs every file lookup unless told otherwise.
  return new WASI([], [], [...stdio, new PreopenDirectory("/scan", new Map())], { debug: false });
}

/** Instantiates the module from its bytes, a compiled module, or a fetch of it (e.g. `fetch(engineUrl)`). */
export async function loadEngine(source: BufferSource | WebAssembly.Module | Response | PromiseLike<Response>): Promise<Engine> {
  const module = await compile(source);
  const wasi = shim();
  return bind(await WebAssembly.instantiate(module, { wasi_snapshot_preview1: wasi.wasiImport }), wasi);
}

/** The same, synchronously: for the site's build, which renders the demos' first answers as it writes the page. */
export function loadEngineSync(source: BufferSource | WebAssembly.Module): Engine {
  const module = source instanceof WebAssembly.Module ? source : new WebAssembly.Module(source);
  const wasi = shim();
  return bind(new WebAssembly.Instance(module, { wasi_snapshot_preview1: wasi.wasiImport }), wasi);
}

function bind(instance: WebAssembly.Instance, wasi: WASI): Engine {
  wasi.initialize(instance as unknown as { exports: { memory: WebAssembly.Memory; _initialize?: () => unknown } });
  const exports = instance.exports as Exports;

  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const call = (name: string, input: unknown) => {
    const bytes = encoder.encode(JSON.stringify(input));
    // Size the input first: it may grow memory, which detaches any view taken before.
    const at = exports.cs_input!(bytes.length);
    new Uint8Array(exports.memory.buffer, at, bytes.length).set(bytes);
    const status = exports[name]!(0);
    const reply = JSON.parse(decoder.decode(new Uint8Array(exports.memory.buffer, exports.cs_output_ptr!(0), exports.cs_output_len!(0))));
    if (status !== 0) throw new Error(reply.error ?? `${name} failed`);
    return reply;
  };

  // A cached module can still implement this ABI while indexing multiline credentials.
  // Check a synthetic value and its public sibling before sending any user input.
  const probe: RedactReply = call("cs_redact", { text: "password: &credential |-\n  sample\npublic: visible" });
  if (
    !probe.fingerprint_matches ||
    !/^redact-v[78]:[0-9a-f]{64}$/.test(probe.fingerprint) ||
    probe.text !== "password: &credential |-\n  [REDACTED]\npublic: visible" ||
    !probe.spans[0]?.patterns.includes("yaml_block_scalar")
  ) {
    throw new Error("Outdated cass redaction engine. Refresh the page to load the current module.");
  }

  return {
    about: () => call("cs_about", {}),
    index: (conversations, options) => call("cs_index", { conversations, ...options }),
    search: (request) => call("cs_search", request),
    redact: (text, options) => call("cs_redact", { text, ...options }),
    rank: (request) => call("cs_rank", request),
    parse: (files, connectors) => call("cs_parse", connectors ? { files, connectors } : { files }),
  };
}
