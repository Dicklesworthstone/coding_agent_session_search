/**
 * cass's index-time secret patterns (src/indexer/redact_secrets.rs,
 * SECRET_PATTERNS), translated from Rust regex syntax to JavaScript:
 * `(?-u:\b)` is `\b`, `(?s:.)` is `[\s\S]`, `\z` is the end of input, and
 * inline flags become pattern flags. Overlapping matches merge into one
 * marker, as `apply_match_streams` does.
 */
const Q = (min: number) =>
  `(?:"(?:\\\\[\\s\\S]|[^"\\\\]){${min},}(?:"|(?:\\\\)?$)|'(?:\\\\[\\s\\S]|[^'\\\\]){${min},}(?:'|(?:\\\\)?$)`;

export const PATTERNS: [name: string, source: string, flags: string][] = [
  ["AWS access key", String.raw`\b(?:AKIA|ASIA)[0-9A-Z]{16}\b`, ""],
  ["AWS secret key", String.raw`aws(.{0,20})?(secret|access)?[_-]?key\s*[:=]\s*` + Q(40) + String.raw`|[A-Za-z0-9/+=]{40}['"]?)`, "i"],
  ["AWS session token", String.raw`\baws[_-]?(?:session|security)[_-]?token\s*[:=]\s*` + Q(8) + String.raw`|[^\s,;}\]]{8,})`, "i"],
  ["GitHub token", String.raw`\b(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{20,})\b`, ""],
  ["OpenAI key", String.raw`\b(?:sk-(?:proj-|admin-)[A-Za-z0-9_-]{19,}[A-Za-z0-9_]|sk-[A-Za-z0-9]{20,})\b`, ""],
  ["Anthropic key", String.raw`\bsk-ant-(?:api[0-9]{2}-)?[A-Za-z0-9_-]{19,}[A-Za-z0-9_]\b`, ""],
  ["Bearer token", String.raw`\bBearer[ \t]+[A-Za-z0-9._~+/=-]{8,}`, "i"],
  [
    "Authorization header",
    String.raw`\b(?:http[_-])?(?:proxy[_-])?authorization[ \t]*[:=](?:[ \t]|\r?\n[ \t]+)*(?:(?:basic|negotiate|ntlm|token)(?:[ \t]|\r?\n[ \t]+)+[A-Za-z0-9._~+/-]+=*|bearer[ \t]*\r?\n[ \t]+[A-Za-z0-9._~+/-]+=*|(?:digest|aws|aws4-hmac-sha256|oauth)(?:[ \t]|\r?\n[ \t]+)+[A-Za-z][^\r\n]*(?:\r?\n[ \t]+[^\r\n]+)*)`,
    "i",
  ],
  [
    "Cookie header",
    String.raw`\b(?:http[_-])?(?:set[_-])?cookie[ \t]*[:=](?:[ \t]|\r?\n[ \t]+)*(?:"[ \t]*[!#$%&'*+.^_` +
      "`" +
      String.raw`|~0-9A-Za-z-]+[ \t]*=(?:\\[\s\S]|[^"\\])*(?:"|(?:\\)?$)|'[ \t]*[!#$%&'*+.^_` +
      "`" +
      String.raw`|~0-9A-Za-z-]+[ \t]*=(?:\\[\s\S]|[^'\\])*(?:'|(?:\\)?$)|[!#$%&'*+.^_` +
      "`" +
      String.raw`|~0-9A-Za-z-]+[ \t]*=[^\r\n]*(?:\r?\n[ \t]+[^\r\n]+)*)`,
    "i",
  ],
  ["JWT", String.raw`\beyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\b`, ""],
  [
    "Private key block",
    ["RSA ", "EC ", "DSA ", "OPENSSH ", "", "ENCRYPTED "]
      .map((k) => `-----BEGIN ${k}PRIVATE KEY-----[\\s\\S]*?(?:-----END ${k}PRIVATE KEY-----|$)`)
      .concat([String.raw`-----BEGIN PGP PRIVATE KEY BLOCK-----[\s\S]*?(?:-----END PGP PRIVATE KEY BLOCK-----|$)`])
      .join("|"),
    "",
  ],
  ["Database URL", String.raw`\b(postgres|postgresql|mysql|mongodb(?:\+srv)?|redis|amqp):\/\/[^\s'"]{8,}`, "i"],
  ["Credentials in a URL", String.raw`\b[a-z][a-z0-9+.-]*:\/\/[^\s/?#<>"` + "`" + String.raw`\\]+@`, "i"],
  [
    "Secret assignment",
    String.raw`\b[A-Za-z0-9_-]*(?:api[ _-]?(?:key|secret|token)|auth[ _-]?token|access[ _-]?(?:token|key)|secret[ _-]?key|session[ _-]?token|password|passwd|passphrase|token|secret|authorization)\s*[:=]\s*` +
      Q(4) +
      String.raw`|[^\s,;}\]]{8,})`,
    "i",
  ],
  ["Slack token", String.raw`\bxox[bpsaor]-[A-Za-z0-9\-]{10,}`, ""],
  ["Stripe live key", String.raw`\b[spr]k_live_[A-Za-z0-9]{20,}`, ""],
];

const compiled = PATTERNS.map(([name, source, flags]) => ({ name, re: new RegExp(source, `g${flags}`) }));

export interface Span {
  start: number;
  end: number;
  names: string[];
}

/** Every credential span, with overlapping matches merged as cass merges them. */
export function find(input: string): Span[] {
  const found: { start: number; end: number; name: string }[] = [];
  for (const { name, re } of compiled) {
    re.lastIndex = 0;
    for (const m of input.matchAll(re)) if (m[0].length) found.push({ start: m.index!, end: m.index! + m[0].length, name });
  }
  found.sort((a, b) => a.start - b.start || a.end - b.end);
  const spans: Span[] = [];
  for (const f of found) {
    const last = spans.at(-1);
    if (last && f.start < last.end) {
      last.end = Math.max(last.end, f.end);
      if (!last.names.includes(f.name)) last.names.push(f.name);
    } else spans.push({ start: f.start, end: f.end, names: [f.name] });
  }
  return spans;
}

export const REDACTED = "[REDACTED]";
export function redact(input: string) {
  let out = "";
  let at = 0;
  for (const s of find(input)) {
    out += input.slice(at, s.start) + REDACTED;
    at = s.end;
  }
  return out + input.slice(at);
}

/**
 * The figure's sample transcript. Credential-shaped values are assembled from
 * pieces so that no complete fake token sits in the repository for a secret
 * scanner to report; every value is invented.
 */
export function sampleTranscript() {
  const j = (...p: string[]) => p.join("");
  const x = (n: number, s = "EXAMPLE") => s.repeat(Math.ceil(n / s.length)).slice(0, n);
  return [
    "user: deploy fails with 403, here is my .env",
    j("AWS_ACCESS_KEY_ID=", "AKIA", "IOSFODNN7", "EXAMPLE"),
    j("ANTHROPIC_API_KEY=", "sk-", "ant-", "api03-", x(32, "Ex4mpleKey")),
    j("DATABASE_URL=", "postgres", "://deploy:", "hunter2", "@db.internal:5432/app"),
    "",
    "assistant: the request below is missing its token:",
    j("curl -H 'Authorization: ", "Bearer ", "eyJ", "hbGciOiJIUzI1NiJ9", ".", "eyJzdWIiOiJkZW1vIn0", ".", x(22, "c2lnbmF0dXJl"), "' \\"),
    "  https://api.example.com/v1/deploy",
    j("Also rotate the GitHub token in CI (", "gh", "p_", x(36, "AbCd1234"), ")."),
    "The 403 itself came from the expired session, not the key.",
  ].join("\n");
}

/* ---------- View ---------- */
import { escape } from "../parts";

/** The text with each credential span marked, as HTML, plus a legend of pattern counts. */
export function marked(input: string) {
  let out = "";
  let at = 0;
  const spans = find(input);
  for (const s of spans) {
    out += escape(input.slice(at, s.start));
    out += `<mark class="secret" title="${escape(s.names.join(", "))}">[REDACTED]<span class="sr"> (${escape(s.names.join(", "))})</span></mark>`;
    at = s.end;
  }
  out += escape(input.slice(at));
  const counts = new Map<string, number>();
  for (const s of spans) for (const n of s.names) counts.set(n, (counts.get(n) ?? 0) + 1);
  const legend = [...counts].map(([n, c]) => `<li>${escape(n)}<b>${c}</b></li>`).join("");
  return { html: out, legend, total: spans.length };
}
