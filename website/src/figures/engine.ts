/**
 * A small lexical search engine for the demos. It follows the query grammar the
 * README documents for cass (NOT binds tightest, then AND, then OR; quoted
 * phrases; prefix, suffix, substring and inner wildcards; an implicit prefix on
 * the last bare word) and ranks with BM25. cass itself runs Quill, a far larger
 * engine; this one exists to show the behavior on a page.
 */
import type { Doc } from "./corpus";

export type MatchType = "exact" | "prefix" | "suffix" | "substring" | "wildcard";
const PRECISION: MatchType[] = ["exact", "prefix", "suffix", "substring", "wildcard"];

export type Node =
  | { k: "term"; v: string; mode: MatchType; implicit?: boolean }
  | { k: "phrase"; v: string[] }
  | { k: "and"; c: Node[] }
  | { k: "or"; c: Node[] }
  | { k: "not"; c: Node };

const WORD = /[\p{L}\p{N}]+/gu;
export const words = (s: string) => (s.toLowerCase().match(WORD) ?? []).filter((w) => w.length <= 64);

/* ---------- Parsing ---------- */

type Lex = { t: "(" | ")" | "or" | "and" | "not" | "neg" } | { t: "word"; v: string } | { t: "phrase"; v: string };

function lex(q: string, notes: string[]): Lex[] {
  const out: Lex[] = [];
  let i = 0;
  while (i < q.length) {
    const ch = q[i]!;
    if (/\s/.test(ch)) {
      i++;
      continue;
    }
    if (ch === '"') {
      const end = q.indexOf('"', i + 1);
      if (end < 0) {
        notes.push("1 unclosed quote closed at the end of the query");
        out.push({ t: "phrase", v: q.slice(i + 1) });
        break;
      }
      out.push({ t: "phrase", v: q.slice(i + 1, end) });
      i = end + 1;
      continue;
    }
    if (ch === "(" || ch === ")") {
      out.push({ t: ch });
      i++;
      continue;
    }
    let j = i;
    while (j < q.length && !/\s/.test(q[j]!) && q[j] !== '"') j++;
    let w = q.slice(i, j);
    i = j;
    // A trailing ")" belongs to the grammar, not the word: "(a OR b)".
    let closes = 0;
    while (w.endsWith(")") && w.length > 1 && !w.includes("(")) {
      w = w.slice(0, -1);
      closes++;
    }
    if (w === "OR" || w === "||") out.push({ t: "or" });
    else if (w === "AND" || w === "&&") out.push({ t: "and" });
    else if (w === "NOT") out.push({ t: "not" });
    else if (w.startsWith("-") && w.length > 1) {
      out.push({ t: "neg" });
      out.push({ t: "word", v: w.slice(1) });
    } else out.push({ t: "word", v: w });
    for (let n = 0; n < closes; n++) out.push({ t: ")" });
  }
  return out;
}

function wordNode(raw: string): Node | null {
  if (raw.includes("*")) {
    const pattern = raw.toLowerCase().replace(/[^\p{L}\p{N}*]/gu, "").replace(/\*+/g, "*");
    const core = pattern.replaceAll("*", "");
    if (!core) return null;
    const lead = pattern.startsWith("*");
    const trail = pattern.endsWith("*");
    const inner = pattern.slice(1, -1).includes("*");
    const mode: MatchType = inner ? "wildcard" : lead && trail ? "substring" : lead ? "suffix" : trail ? "prefix" : "exact";
    return { k: "term", v: pattern, mode };
  }
  const parts = words(raw);
  if (!parts.length) return null;
  if (parts.length === 1) return { k: "term", v: parts[0]!, mode: "exact" };
  // Punctuation separates terms: foo.bar means foo AND bar.
  return { k: "and", c: parts.map((v) => ({ k: "term", v, mode: "exact" }) as Node) };
}

export interface Parsed {
  root: Node | null;
  notes: string[];
}

export function parse(q: string): Parsed {
  const notes: string[] = [];
  const toks = lex(q, notes);
  let p = 0;
  let open = 0;
  const peek = () => toks[p];

  function or(): Node | null {
    const parts: Node[] = [];
    const first = and();
    if (first) parts.push(first);
    while (peek()?.t === "or") {
      p++;
      const next = and();
      if (next) parts.push(next);
    }
    return parts.length === 0 ? null : parts.length === 1 ? parts[0]! : { k: "or", c: parts };
  }
  function and(): Node | null {
    const parts: Node[] = [];
    for (;;) {
      const t = peek();
      if (!t || t.t === "or") break;
      if (t.t === ")") {
        if (open > 0) break;
        p++;
        notes.push("1 unmatched ')' ignored");
        continue;
      }
      if (t.t === "and") {
        p++;
        continue;
      }
      const u = unary();
      if (u) parts.push(u);
    }
    return parts.length === 0 ? null : parts.length === 1 ? parts[0]! : { k: "and", c: parts };
  }
  function unary(): Node | null {
    const t = peek();
    // A NOT with nothing after it must leave a closing ")" or an OR for the caller.
    if (!t || t.t === ")" || t.t === "or") return null;
    if (t.t === "not" || t.t === "neg") {
      p++;
      const inner = unary();
      if (!inner) return null;
      // NOT NOT x is x.
      return inner.k === "not" ? inner.c : { k: "not", c: inner };
    }
    return atom();
  }
  function atom(): Node | null {
    const t = toks[p++];
    if (!t) return null;
    if (t.t === "(") {
      open++;
      const inner = or();
      open--;
      if (peek()?.t === ")") p++;
      else notes.push("1 unclosed '(' closed at the end of the query");
      return inner;
    }
    if (t.t === "phrase") {
      const v = words(t.v);
      if (!v.length) return null;
      return v.length === 1 ? { k: "term", v: v[0]!, mode: "exact" } : { k: "phrase", v };
    }
    if (t.t === "word") return wordNode(t.v);
    return null;
  }

  const root = or();
  // Search-as-you-type: the final bare word of 2 to 20 characters also matches as a prefix.
  const last = toks.at(-1);
  if (root && last?.t === "word" && !last.v.includes("*")) {
    const lastTerm = findLast(root);
    if (lastTerm && lastTerm.mode === "exact" && [...lastTerm.v].length >= 2 && [...lastTerm.v].length <= 20) lastTerm.implicit = true;
  }
  return { root, notes };
}

function findLast(n: Node): Extract<Node, { k: "term" }> | null {
  if (n.k === "term") return n;
  if (n.k === "and" || n.k === "or") return findLast(n.c.at(-1)!);
  return null;
}

/** How the engine groups the operands, e.g. `a OR b c` reads as `a OR (b AND c)`. */
export function structure(n: Node | null, parent?: Node["k"]): string {
  if (!n) return "";
  switch (n.k) {
    case "term":
      return n.v;
    case "phrase":
      return `"${n.v.join(" ")}"`;
    case "not":
      return `NOT ${structure(n.c, "not")}`;
    case "and": {
      const s = n.c.map((c) => structure(c, "and")).join(" AND ");
      return parent === "not" || parent === "or" ? `(${s})` : s;
    }
    case "or": {
      const s = n.c.map((c) => structure(c, "or")).join(" OR ");
      return parent === "and" || parent === "not" ? `(${s})` : s;
    }
  }
}

/** The least precise pattern in the query, which cass stamps on every hit. */
export function matchType(n: Node | null): MatchType {
  let worst = 0;
  const walk = (m: Node) => {
    if (m.k === "term") worst = Math.max(worst, PRECISION.indexOf(m.mode));
    else if (m.k === "and" || m.k === "or") m.c.forEach(walk);
    else if (m.k === "not") walk(m.c);
  };
  if (n) walk(n);
  return PRECISION[worst]!;
}

export interface Operand {
  text: string;
  kind: MatchType | "phrase";
  negated: boolean;
  implicit: boolean;
}
export function operands(n: Node | null, negated = false, out: Operand[] = []): Operand[] {
  if (!n) return out;
  if (n.k === "term") out.push({ text: n.v, kind: n.mode, negated, implicit: !!n.implicit });
  else if (n.k === "phrase") out.push({ text: `"${n.v.join(" ")}"`, kind: "phrase", negated, implicit: false });
  else if (n.k === "not") operands(n.c, !negated, out);
  else n.c.forEach((c) => operands(c, negated, out));
  return out;
}

/* ---------- Index ---------- */

interface Posting {
  /** Term positions; title words first, then message words. */
  pos: number[];
}

export class Index {
  readonly docs: Doc[];
  private post = new Map<string, Map<number, Posting>>();
  private len = new Map<number, number>();
  private avg = 1;
  readonly terms: string[];

  constructor(docs: Doc[]) {
    this.docs = docs;
    let total = 0;
    for (const d of docs) {
      // Titles count as message text: each message is matched with its conversation's title.
      const title = words(d.title);
      const text = words(d.text);
      this.len.set(d.id, title.length + text.length);
      total += title.length + text.length;
      const add = (t: string, at: number) => {
        let m = this.post.get(t);
        if (!m) this.post.set(t, (m = new Map()));
        let p = m.get(d.id);
        if (!p) m.set(d.id, (p = { pos: [] }));
        p.pos.push(at);
      };
      title.forEach((t, i) => add(t, i));
      // A gap after the title, so a phrase cannot run from the title into the message.
      text.forEach((t, i) => add(t, title.length + 1 + i));
    }
    this.avg = total / Math.max(1, docs.length);
    this.terms = [...this.post.keys()].sort();
  }

  private idf(term: string) {
    const df = this.post.get(term)?.size ?? 0;
    const n = this.docs.length;
    return Math.log(1 + (n - df + 0.5) / (df + 0.5));
  }
  /** BM25 with k1 = 1.2 and b = 0.75. */
  private score(idf: number, tf: number, doc: number) {
    const k1 = 1.2;
    const b = 0.75;
    const dl = this.len.get(doc) ?? 0;
    return idf * ((tf * (k1 + 1)) / (tf + k1 * (1 - b + (b * dl) / this.avg)));
  }
  private bm25(term: string, doc: number) {
    const tf = this.post.get(term)?.get(doc)?.pos.length ?? 0;
    return tf ? this.score(this.idf(term), tf, doc) : 0;
  }

  /** Dictionary terms a pattern matches. */
  expand(n: Extract<Node, { k: "term" }>): string[] {
    if (n.mode === "exact") {
      const out = this.post.has(n.v) ? [n.v] : [];
      if (n.implicit) for (const t of this.terms) if (t !== n.v && t.startsWith(n.v)) out.push(t);
      return out;
    }
    const core = n.v.replaceAll("*", "");
    if (n.mode === "prefix") return this.terms.filter((t) => t.startsWith(core));
    if (n.mode === "suffix") return this.terms.filter((t) => t.endsWith(core));
    if (n.mode === "substring") return this.terms.filter((t) => t.includes(core));
    const re = new RegExp(`^${n.v.split("*").map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join(".*")}$`, "u");
    return this.terms.filter((t) => re.test(t));
  }

  private eval(n: Node, matched: Set<string>): Map<number, number> {
    switch (n.k) {
      case "term": {
        // A pattern scores as one term, as an edge n-gram prefix does: its
        // frequency is the sum over the words it covers, and its rarity is the
        // number of sessions holding any of them. Scoring each expansion as its
        // own term would rank a rare variant ("refreshes") above the word asked for.
        const tf = new Map<number, number>();
        for (const t of this.expand(n)) {
          matched.add(t);
          for (const [doc, p] of this.post.get(t)!) tf.set(doc, (tf.get(doc) ?? 0) + p.pos.length);
        }
        const out = new Map<number, number>();
        const idf = Math.log(1 + (this.docs.length - tf.size + 0.5) / (tf.size + 0.5));
        for (const [doc, f] of tf) out.set(doc, this.score(idf, f, doc));
        return out;
      }
      case "phrase": {
        const out = new Map<number, number>();
        const [first, ...rest] = n.v;
        const head = this.post.get(first!);
        if (!head) return out;
        for (const [doc, p] of head) {
          const ok = p.pos.some((start) => rest.every((w, i) => this.post.get(w)?.get(doc)?.pos.includes(start + i + 1)));
          if (ok) out.set(doc, n.v.reduce((s, w) => s + this.bm25(w, doc), 0));
        }
        if (out.size) n.v.forEach((w) => matched.add(w));
        return out;
      }
      case "and": {
        const positive = n.c.filter((c) => c.k !== "not");
        const negative = n.c.filter((c): c is Extract<Node, { k: "not" }> => c.k === "not");
        if (!positive.length) return new Map();
        let acc: Map<number, number> | null = null;
        for (const c of positive) {
          const r = this.eval(c, matched);
          if (!acc) acc = r;
          else {
            const next = new Map<number, number>();
            for (const [doc, s] of acc) if (r.has(doc)) next.set(doc, s + r.get(doc)!);
            acc = next;
          }
        }
        for (const c of negative) for (const doc of this.eval(c.c, new Set()).keys()) acc!.delete(doc);
        return acc!;
      }
      case "or": {
        const out = new Map<number, number>();
        for (const c of n.c) for (const [doc, s] of this.eval(c, matched)) out.set(doc, (out.get(doc) ?? 0) + s);
        return out;
      }
      case "not":
        return new Map();
    }
  }

  search(q: string, opts: { agents?: Set<string> } = {}): Result {
    const t0 = typeof performance === "undefined" ? 0 : performance.now();
    const parsed = parse(q);
    const matched = new Set<string>();
    const scores = parsed.root ? this.eval(parsed.root, matched) : new Map<number, number>();
    const hits: Hit[] = [];
    for (const [id, score] of scores) {
      const doc = this.docs[id]!;
      if (opts.agents && opts.agents.size && !opts.agents.has(doc.agent)) continue;
      hits.push({ doc, score });
    }
    hits.sort((a, b) => b.score - a.score || a.doc.age - b.doc.age);
    const root = parsed.root;
    const negOnly = root?.k === "not" || (root?.k === "and" && root.c.every((c) => c.k === "not"));
    return {
      hits,
      matched,
      parsed,
      matchType: matchType(parsed.root),
      structure: structure(parsed.root),
      note: negOnly ? "Add a term to include: exclusions narrow a search, so they need something to narrow." : undefined,
      ms: typeof performance === "undefined" ? 0 : performance.now() - t0,
    };
  }
}

export interface Hit {
  doc: Doc;
  score: number;
}
export interface Result {
  hits: Hit[];
  matched: Set<string>;
  parsed: Parsed;
  matchType: MatchType;
  structure: string;
  note?: string;
  ms: number;
}

/* ---------- Snippets ---------- */

const escape = (s: string) => s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");

/** Wraps every matched word of `text` in a mark element. */
export function mark(text: string, matched: Set<string>) {
  let out = "";
  let last = 0;
  for (const m of text.matchAll(WORD)) {
    if (!matched.has(m[0].toLowerCase())) continue;
    out += escape(text.slice(last, m.index)) + `<mark>${escape(m[0])}</mark>`;
    last = m.index! + m[0].length;
  }
  return out + escape(text.slice(last));
}

/** About `size` words of `text` around its first match, marked. */
export function snippet(text: string, matched: Set<string>, size = 26) {
  const spans = [...text.matchAll(WORD)];
  const first = spans.findIndex((m) => matched.has(m[0].toLowerCase()));
  if (first < 0 || spans.length <= size) return mark(text, matched);
  const from = Math.max(0, Math.min(first - 6, spans.length - size));
  const to = Math.min(spans.length, from + size);
  const start = from === 0 ? 0 : spans[from]!.index!;
  const end = to >= spans.length ? text.length : spans[to - 1]!.index! + spans[to - 1]![0].length;
  return `${from > 0 ? "…" : ""}${mark(text.slice(start, end), matched)}${end < text.length ? "…" : ""}`;
}

export const ago = (days: number) =>
  days === 0 ? "today" : days === 1 ? "yesterday" : days < 14 ? `${days}d ago` : days < 60 ? `${Math.round(days / 7)}w ago` : `${Math.round(days / 30)}mo ago`;
