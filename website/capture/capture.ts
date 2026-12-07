/**
 * Captures everything on the site that shows cass at work, from the real binary:
 * terminal output for the agent replay, the error envelope, auto-corrections,
 * the export receipt and the format figure, TUI screenshots taken by vhs, and the
 * corpus the in-browser engine searches. cass runs against a sample HOME
 * (sample-home.ts) with nothing inherited from the real environment, so no private
 * sessions can appear. The semantic model is installed into that home and the
 * vectors are built, so the captures show hybrid search, as cass runs once you
 * have run `cass models install`.
 *
 *   bun run capture        needs cass, jq, vhs and magick on PATH (CASS_BIN overrides cass)
 *
 * MiniLM comes from CASS_MODEL_DIR (a directory holding its five files), else from
 * a model cass already installed in your own data directory, else cass downloads it
 * (about 90 MB). Only those five public files are copied, and cass checks each one
 * against the checksums pinned in its manifest.
 *
 * Writes src/captured.json, src/demo-corpus.json and media/tui-*.webp. Commit them.
 */
import { copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { PLANTED_SECRETS, redactionSample, SAMPLE_AGENTS, SAMPLE_SESSIONS, sampleFiles, writeSampleHome } from "./sample-home";

const root = resolve(import.meta.dir, "..");
// The sample home lives in the system temp directory, by its real path. The TUI prints some workspaces
// in full (Aider's is the directory of its history file, the sample home itself), so a sample home
// under the real one would put the user's name and folders into a screenshot.
const work = join(realpathSync(tmpdir()), "cass-site-capture");
const HOME = join(work, "home");
/** A home cass has never indexed, for the error a first search gets. */
const FRESH = join(work, "fresh");
/** The same archive without the semantic model, for the figures that show what cass does before it is installed. */
const LEXICAL = join(work, "lexical");
/** Where the model files are staged for `cass models install --from-file`. */
const MODEL = join(work, "model", "all-MiniLM-L6-v2");
if (HOME.startsWith(realpathSync(homedir()) + "/")) throw new Error(`The sample home ${HOME} is inside the real home; screenshots could show its path.`);

const need = (tool: string) => {
  const found = Bun.which(tool);
  if (!found) throw new Error(`${tool} is not on PATH`);
  return found;
};
const CASS = process.env.CASS_BIN ?? need("cass");
const JQ = need("jq");

rmSync(work, { recursive: true, force: true });
mkdirSync(FRESH, { recursive: true });
writeSampleHome(HOME);
writeSampleHome(LEXICAL);
// cass runs inside the sample home. It loads a .env from its working directory or the nearest parent
// that has one, and some connectors (Aider) also look in the working directory; an empty .env here
// keeps any real one higher up from being read.
for (const dir of [HOME, FRESH, LEXICAL]) writeFileSync(join(dir, ".env"), "# Empty: stops cass loading a .env from a parent directory.\n");

/** The sample homes show as ~, as a shell prompt would show a real one. */
const tilde = (s: string) => s.replaceAll(HOME, "~").replaceAll(FRESH, "~").replaceAll(LEXICAL, "~");

interface Run {
  stdout: string;
  stderr: string;
  exit: number;
}
function cass(args: string[], home = HOME): Run {
  const r = Bun.spawnSync([CASS, ...args], {
    cwd: home,
    env: { HOME: home, PATH: "/usr/bin:/bin", TERM: "xterm-256color", CASS_AUTO_REFRESH: "0", CODING_AGENT_SEARCH_NO_UPDATE_PROMPT: "1" },
    stdout: "pipe",
    stderr: "pipe",
  });
  return { stdout: r.stdout.toString(), stderr: r.stderr.toString(), exit: r.exitCode ?? -1 };
}
/** Runs cass and stops the capture if it fails. */
function must(args: string[], home = HOME) {
  const r = cass(args, home);
  if (r.exit !== 0) throw new Error(`cass ${args.join(" ")} exited ${r.exit}: ${(r.stderr || r.stdout).slice(-800)}`);
  return r;
}
function jq(input: string, filter: string) {
  const r = Bun.spawnSync([JQ, filter], { stdin: new TextEncoder().encode(input), stdout: "pipe", stderr: "pipe" });
  if (r.exitCode !== 0) throw new Error(`jq ${filter}: ${r.stderr.toString()}`);
  return r.stdout.toString();
}
/** Quotes an argument the way a person would type it; a leading ~ stays bare so the shell expands it. */
const quote = (a: string) => (/^~?[\w./:=@-]+$/.test(a) ? a : `"${a.replaceAll('"', '\\"')}"`);

/** One command as a reader would type it, with what it printed. */
interface Shot {
  cmd: string;
  out: string;
  exit: number;
}
function shot(args: string[], o: { jq?: string; stderr?: boolean; home?: string; show?: string[] } = {}): Shot {
  const r = cass(args, o.home);
  if (!o.stderr && r.exit !== 0) throw new Error(`cass ${args.join(" ")} exited ${r.exit}: ${r.stderr.slice(0, 400)}`);
  const raw = o.stderr ? r.stderr : r.stdout;
  const out = o.jq ? jq(raw, o.jq) : raw;
  const shown = (o.show ?? args).map((a) => quote(tilde(a))).join(" ");
  const cmd = `cass ${shown}${o.stderr ? " 2>&1" : ""}${o.jq ? ` | jq '${o.jq}'` : ""}`;
  return { cmd, out: tilde(out).trimEnd(), exit: r.exit };
}

/* ---------- Index the sample archive ---------- */
const version = cass(["--version"]).stdout.trim();
interface IndexSummary {
  conversations: number;
  messages: number;
  data_dir: string;
  indexing_stats: { connectors: { name: string; conversations: number }[] };
}
/** Indexes a sample home and checks that cass found exactly the sample sessions, agent by agent. */
function indexArchive(home: string) {
  const summary = JSON.parse(must(["index", "--full", "--json"], home).stdout) as IndexSummary;
  // The indexer reports Claude Code's connector as "claude".
  const found = Object.fromEntries(summary.indexing_stats.connectors.filter((c) => c.conversations > 0).map((c) => [c.name === "claude" ? "claude_code" : c.name, c.conversations]));
  const expected = Object.entries(SAMPLE_AGENTS);
  // Anything beyond the sample sessions came from outside the sample home; stop before it reaches the site.
  if (summary.conversations !== SAMPLE_SESSIONS || Object.keys(found).length !== expected.length || expected.some(([slug, n]) => found[slug] !== n))
    throw new Error(`Expected the ${SAMPLE_SESSIONS} sample sessions (${JSON.stringify(SAMPLE_AGENTS)}), but cass indexed ${summary.conversations}: ${JSON.stringify(found)}.`);
  return summary;
}
const summary = indexArchive(HOME);
indexArchive(LEXICAL);
console.log(`${version}: indexed ${summary.conversations} conversations, ${summary.messages} messages from ${Object.keys(SAMPLE_AGENTS).length} agents`);
// The TUI's analytics dashboard reads rollups, which indexing alone does not build.
must(["analytics", "rebuild", "--json"]);

/* ---------- The semantic model and vectors ---------- */
const MODEL_FILES = ["model.safetensors", "tokenizer.json", "config.json", "special_tokens_map.json", "tokenizer_config.json"];
function modelSource() {
  const given = process.env.CASS_MODEL_DIR;
  if (given) {
    const missing = MODEL_FILES.filter((f) => !existsSync(join(given, f)));
    if (missing.length) throw new Error(`CASS_MODEL_DIR=${given} lacks ${missing.join(", ")}`);
    return given;
  }
  // A model cass already installed in your own data directory (macOS, then Linux).
  const installed = ["Library/Application Support/com.coding-agent-search.coding-agent-search", ".local/share/coding-agent-search"].map((d) => join(homedir(), d, "models/all-MiniLM-L6-v2"));
  return installed.find((d) => MODEL_FILES.every((f) => existsSync(join(d, f))));
}
const modelFrom = modelSource();
if (modelFrom) {
  mkdirSync(MODEL, { recursive: true });
  for (const f of MODEL_FILES) copyFileSync(join(modelFrom, f), join(MODEL, f));
  must(["models", "install", "--from-file", MODEL, "--yes"]);
} else must(["models", "install", "--yes"]);
// Building the vectors is also the index run after `analytics rebuild`, which wrote to the database after
// the lexical index was published; triage reports that index as unverified until the next run.
must(["index", "--semantic", "--json", "--no-progress-events"]);

// Everything the site shows from here on must come from a fully ready archive: healthy, hybrid, no fallback.
const triage = JSON.parse(must(["triage", "--json"]).stdout) as { status: string; readiness: { index: { status: string }; semantic: { status: string } } };
if (triage.status !== "healthy" || triage.readiness.index.status !== "ready" || triage.readiness.semantic.status !== "ready")
  throw new Error(`cass is not fully ready: status ${triage.status}, index ${triage.readiness.index.status}, semantic ${triage.readiness.semantic.status}`);
const meta = (JSON.parse(must(["search", "stale lock", "--robot", "--robot-meta", "--limit", "1"]).stdout) as { _meta: { search_mode: string; fallback_tier: string | null } })._meta;
if (meta.search_mode !== "hybrid" || meta.fallback_tier) throw new Error(`Search ran ${meta.search_mode} (fallback ${meta.fallback_tier}), not hybrid`);
must(["search", "the laptop went to sleep and sync never finished", "--robot", "--mode", "semantic", "--limit", "1"]);
console.log("Semantic model installed; hybrid search is live");

/* ---------- Terminal output ---------- */
const claudeFile = join(HOME, sampleFiles.claude_code!);
const replay = {
  triage: shot(["triage", "--json"], { jq: "{surface, status, recommended: [.recommended_commands[].purpose]}" }),
  // A quick lookup by keyword, lexical as cass's own agent quickstart recommends (hybrid stays the default).
  search: shot(["search", "stale lock", "--mode", "lexical", "--robot", "--fields", "minimal", "--limit", "3"]),
  view: shot(["view", claudeFile, "--message-index", "2", "-C", "1", "--json"], {
    jq: "{content_source, lines: [.lines[] | {message_index, role, content}]}",
  }),
  // A question in plain words: hybrid search finds the sessions that answered it in other words.
  pack: shot(["pack", "sync hangs after the laptop sleeps", "--robot", "--max-tokens", "4000", "--max-evidence", "3"], {
    jq: "{realized: (.realized | {search_mode, candidate_count, selected_evidence_count}), evidence: [.evidence[] | {excerpt, agent: .citation.agent, trust: .trust.trust_tier}], omitted: {count: .omitted.count, listed: [.omitted.items[].reason]}, warnings}",
  }),
  error: shot(["search", "rate limit", "--robot"], { stderr: true, home: FRESH }),
  capabilities: shot(["capabilities", "--json"], { jq: "keys" }),
};
// The fusion and recovery figures show what cass does before the model is installed, from the archive without it.
const fallback = shot(["search", "stale lock", "--robot", "--robot-meta", "--limit", "1"], {
  jq: "._meta | {requested_search_mode, search_mode, fallback_tier, fallback_reason}",
  home: LEXICAL,
});
/** Semantic mode asked for by name, with no model installed: an error, never lexical hits in disguise. */
const semanticError = shot(["search", "stale lock", "--robot", "--mode", "semantic"], { stderr: true, home: LEXICAL });
// The session where the user pasted AWS keys from a CI log: the export redacts them by default.
const exportHtml = shot(["export-html", join(HOME, redactionSample), "--output-dir", join(HOME, "exports"), "--json"]);
if (!(JSON.parse(exportHtml.out) as { privacy: { redaction_applied: boolean } }).privacy.redaction_applied) throw new Error("The HTML export did not redact the planted keys");

/** Typical agent mistakes and the notes cass prints for them. */
const mistakes: [label: string, args: string[]][] = [
  ["Alias and dash", ["find", "auth bug", "-robot", "--limit", "5"]],
  ["snake_case", ["search", "auth", "error", "--max_results", "5", "--json"]],
  ["Typos", ["serach", "token refresh", "--robot", "--limt", "5"]],
  ["Familiar names", ["search", "deadlock", "--provider", "codex", "--last", "7", "--format", "json"]],
  ["Flag first", ["--json", "search", "migration"]],
  ["Bare --json", ["--json"]],
  ["Shorthand", ["current", "--json"]],
];
const corrections = mistakes.map(([label, args]) => {
  const r = cass(args);
  const notes = tilde(r.stderr)
    .split("\n")
    .filter((l) => l.startsWith("note:"));
  if (!notes.length) throw new Error(`cass ${args.join(" ")} printed no correction note`);
  return { label, cmd: `cass ${args.map(quote).join(" ")}`, notes, exit: r.exit };
});

/** For the format figure: each sample file as written, and the messages cass stored from it. */
const formats = Object.fromEntries(
  Object.entries(sampleFiles).map(([slug, rel]) => {
    const file = join(HOME, rel);
    const stored = shot(["view", file, "--message-index", "1", "-C", "9", "--json"], {
      jq: "[.lines[] | {message_index, role, content}]",
    });
    return [slug, { path: `~/${rel}`, raw: readFileSync(file, "utf8").trimEnd(), stored }];
  }),
);

/* ---------- The corpus the browser engine searches ---------- */
// The archive as cass stored it: `cass archive export` streams the canonical database (conversations,
// messages, agents, workspaces) table by table, after cass's normalization and redaction.
const archiveFile = join(work, "archive.jsonl");
must(["archive", "export", "--data-dir", summary.data_dir, "--output", archiveFile, "--archive-id", "cass-site-sample", "--include-private", "--json"]);
const tables: Record<string, { columns: string[]; rows: unknown[][] }> = {};
let table = "";
for (const line of readFileSync(archiveFile, "utf8").split("\n")) {
  if (!line) continue;
  const r = JSON.parse(line) as { type: string; table?: { name: string; columns: string[] }; values?: { value: unknown }[] };
  if (r.type === "table") tables[(table = r.table!.name)] = { columns: r.table!.columns, rows: [] };
  else if (r.type === "row") tables[table]!.rows.push(r.values!.map((v) => v.value));
  else if (r.type !== "header" && r.type !== "completion") throw new Error(`cass archive export wrote a ${r.type} record, which the capture does not read`);
}
const rows = (name: string) => tables[name]!.rows.map((row) => Object.fromEntries(tables[name]!.columns.map((c, i) => [c, row[i]])) as Record<string, unknown>);
const agentSlug = new Map(rows("agents").map((a) => [a.id, a.slug as string]));
const workspacePath = new Map(rows("workspaces").map((w) => [w.id, w.path as string]));
const messagesOf = Map.groupBy(rows("messages"), (m) => m.conversation_id);
/** cass stores assistant turns with the role "agent" and prints them as "assistant"; the corpus uses the printed name. */
const role = (r: string) => (r === "agent" ? "assistant" : r);
const corpus = rows("conversations")
  .sort((a, b) => (a.started_at as number) - (b.started_at as number))
  .map((c) => ({
    agent: agentSlug.get(c.agent_id) === "claude" ? "claude_code" : agentSlug.get(c.agent_id)!,
    workspace: c.workspace_id == null ? null : tilde(workspacePath.get(c.workspace_id)!),
    title: c.title as string,
    source_path: tilde(c.source_path as string),
    started_at: c.started_at as number,
    messages: (messagesOf.get(c.id) ?? [])
      .sort((a, b) => (a.idx as number) - (b.idx as number))
      .map((m) => ({ idx: m.idx as number, role: role(m.role as string), text: m.content as string, created_at: m.created_at as number | null })),
  }));
if (corpus.length !== SAMPLE_SESSIONS || corpus.reduce((n, c) => n + c.messages.length, 0) !== summary.messages)
  throw new Error(`The archive export holds ${corpus.length} conversations, not the ${SAMPLE_SESSIONS} indexed`);
// One conversation per line: small diffs, and close to minified.
const corpusJson = `[\n${corpus.map((c) => JSON.stringify(c)).join(",\n")}\n]\n`;

/* ---------- Nothing private or secret leaves the capture ---------- */
const captured = JSON.stringify(
  {
    version,
    captured: new Date().toISOString().slice(0, 10),
    archive: { conversations: summary.conversations, messages: summary.messages, agents: SAMPLE_AGENTS },
    replay,
    fallback,
    semanticError,
    exportHtml,
    corrections,
    formats,
  },
  null,
  2,
);
for (const [what, text] of [
  ["src/captured.json", captured],
  ["src/demo-corpus.json", corpusJson],
] as const) {
  // The planted credentials must have been redacted at index time; the work directory must not show.
  const leaked = Object.entries(PLANTED_SECRETS).filter(([, secret]) => text.includes(secret) || text.includes(secret.slice(-16)));
  if (leaked.length) throw new Error(`${what} contains planted credentials (${leaked.map(([k]) => k).join(", ")}): cass did not redact them`);
  if (text.includes(work)) throw new Error(`${what} contains the capture's work directory`);
}
const redacted = corpus.filter((c) => c.messages.some((m) => m.text.includes("[REDACTED]"))).length;
if (redacted < 6) throw new Error(`Only ${redacted} conversations show a redaction; the six with planted credentials should`);

writeFileSync(join(root, "src/captured.json"), captured + "\n");
writeFileSync(join(root, "src/demo-corpus.json"), corpusJson);
const kb = (n: number) => `${(n / 1024).toFixed(1)} KB`;
console.log(`Wrote src/captured.json and src/demo-corpus.json (${kb(corpusJson.length)}, ${kb(Bun.gzipSync(corpusJson).length)} gzipped)`);

/* ---------- TUI screenshots ---------- */
const VHS = need("vhs");
const MAGICK = need("magick");
const tape = readFileSync(join(import.meta.dir, "tui.tape"), "utf8").replaceAll("{{HOME}}", HOME).replaceAll("{{CASS}}", CASS);
writeFileSync(join(work, "tui.tape"), tape);
const vhs = Bun.spawnSync([VHS, "tui.tape"], { cwd: work, env: { HOME, PATH: process.env.PATH ?? "/usr/bin:/bin", TERM: "xterm-256color" }, stdout: "pipe", stderr: "pipe" });
if (vhs.exitCode !== 0) throw new Error(`vhs failed: ${vhs.stderr.toString().slice(-800)}`);
const magick = (args: string[], what: string) => {
  const r = Bun.spawnSync([MAGICK, ...args], { stderr: "pipe" });
  if (r.exitCode !== 0) throw new Error(`magick failed on ${what}: ${r.stderr.toString().slice(-400)}`);
};
for (const name of ["tui-search", "tui-detail", "tui-search-2", "tui-help", "tui-analytics"]) {
  const png = join(work, `${name}.png`);
  if (!existsSync(png)) throw new Error(`vhs did not write ${name}.png`);
}
// The Quick Start help is a dialog over the search screen (a new archive already lists its sessions
// behind it). Keep the dialog, with a little margin: find its border, the only bright vertical lines
// taller than 40% of the screen, and crop to them. (The full screenshot stays in the work directory.)
{
  const W = 1600, H = 940;
  const gray = Bun.spawnSync([MAGICK, join(work, "tui-help.png"), "-colorspace", "gray", "-depth", "8", "gray:-"], { stdout: "pipe" }).stdout;
  if (gray.length !== W * H) throw new Error(`The help screenshot is not ${W}x${H}`);
  const runs = Array.from({ length: W }, (_, x) => {
    let best = { len: 0, top: 0 }, len = 0;
    for (let y = 0; y < H; y++) {
      len = gray[y * W + x]! > 200 ? len + 1 : 0;
      if (len > best.len) best = { len, top: y - len + 1 };
    }
    return best;
  });
  const borders = runs.flatMap((run, x) => (run.len > H * 0.4 ? [x] : []));
  if (borders.length < 2) throw new Error("The help screenshot has no dialog border: the Quick Start dialog was not on screen.");
  const left = borders[0]!, right = borders[borders.length - 1]!;
  if (right - left < W * 0.4) throw new Error(`The help dialog's borders are only ${right - left}px apart: not the Quick Start dialog.`);
  // The vertical border stops short of the rounded corners and the title line: take a few pixels more.
  const top = Math.max(0, runs[left]!.top - 14), bottom = Math.min(H, runs[left]!.top + runs[left]!.len + 10);
  magick([join(work, "tui-help.png"), "-crop", `${right - left + 3}x${bottom - top}+${left - 1}+${top}`, "+repage", "-bordercolor", "#0d0e15", "-border", "16", join(work, "tui-help-dialog.png")], "the help crop");
}
// The analytics dashboard fills only the top of the screen on so small an archive: keep that part.
// (The full screenshot stays in the work directory, to check what the crop leaves out.)
magick([join(work, "tui-analytics.png"), "-crop", "1600x520+0+0", "+repage", join(work, "tui-analytics-top.png")], "the analytics crop");
const sizes: Record<string, number[]> = { "tui-help": [1150, 575] };
const source: Record<string, string> = { "tui-analytics": "tui-analytics-top", "tui-help": "tui-help-dialog" };
for (const name of ["tui-search", "tui-detail", "tui-search-2", "tui-help", "tui-analytics"])
  for (const width of sizes[name] ?? [1600, 800])
    magick([join(work, `${source[name] ?? name}.png`), "-resize", `${width}x`, "-quality", "86", join(root, "media", `${name}-${width}.webp`)], name);
// For the hero, the same screenshot cropped to the search bar and the first two panes, legible at small sizes.
for (const width of [1100, 640]) {
  const out = join(root, "media", `tui-search-crop-${width}.webp`);
  const r = Bun.spawnSync([MAGICK, join(work, "tui-search.png"), "-crop", "1100x660+0+0", "+repage", "-resize", `${width}x`, "-quality", "86", out]);
  if (r.exitCode !== 0) throw new Error("magick failed on the hero crop");
}
console.log("Wrote media/tui-*.webp from real TUI screenshots");
