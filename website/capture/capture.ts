/**
 * Captures everything on the site that shows cass at work, from the real binary:
 * terminal output for the agent replay, the error envelope, auto-corrections,
 * the export receipt and the format figure, plus TUI screenshots taken by vhs.
 * cass runs against a sample HOME (sample-home.ts) with nothing inherited from
 * the real environment, so no private sessions can appear.
 *
 *   bun run capture        needs cass, jq, vhs and magick on PATH (CASS_BIN overrides cass)
 *
 * Writes src/captured.json and media/tui-*.webp. Commit both.
 */
import { existsSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { SAMPLE_SESSIONS, sampleFiles, writeSampleHome } from "./sample-home";

const root = resolve(import.meta.dir, "..");
// The sample home lives in the system temp directory, by its real path. The TUI prints some workspaces
// in full (Aider's is the directory of its history file, the sample home itself), so a sample home
// under the real one would put the user's name and folders into a screenshot.
const work = join(realpathSync(tmpdir()), "cass-site-capture");
const HOME = join(work, "home");
const FRESH = join(work, "fresh");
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
// cass runs inside the sample home. It loads a .env from its working directory or the nearest parent
// that has one, and some connectors (Aider) also look in the working directory; an empty .env here
// keeps any real one higher up from being read.
for (const dir of [HOME, FRESH]) writeFileSync(join(dir, ".env"), "# Empty: stops cass loading a .env from a parent directory.\n");

/** The sample home shows as ~, as a shell prompt would show a real one. */
const tilde = (s: string) => s.replaceAll(HOME, "~").replaceAll(FRESH, "~");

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
const indexed = cass(["index", "--full", "--json"]);
if (indexed.exit !== 0) throw new Error(`cass index failed: ${indexed.stderr.slice(-800)}`);
const summary = JSON.parse(indexed.stdout) as { conversations: number; messages: number; indexing_stats: { connectors: { name: string; conversations: number }[] } };
console.log(`${version}: indexed ${summary.conversations} conversations, ${summary.messages} messages`);
// Anything beyond the sample sessions came from outside the sample home; stop before it reaches the site.
if (summary.conversations !== SAMPLE_SESSIONS)
  throw new Error(`Expected the ${SAMPLE_SESSIONS} sample sessions, but cass indexed ${summary.conversations}. Something outside the sample home was read.`);
// The TUI's analytics dashboard reads rollups, which indexing alone does not build.
const rollups = cass(["analytics", "rebuild", "--json"]);
if (rollups.exit !== 0) throw new Error(`cass analytics rebuild failed: ${rollups.stderr.slice(-800)}`);

/* ---------- Terminal output ---------- */
const claudeFile = join(HOME, sampleFiles.claude_code!);
const replay = {
  triage: shot(["triage", "--json"], { jq: "{surface, status, recommended: [.recommended_commands[].purpose]}" }),
  search: shot(["search", "stale lock", "--robot", "--fields", "minimal", "--limit", "3"]),
  view: shot(["view", claudeFile, "--message-index", "2", "-C", "1", "--json"], {
    jq: "{content_source, lines: [.lines[] | {message_index, role, content}]}",
  }),
  pack: shot(["pack", "stale lock", "--robot", "--max-tokens", "4000", "--max-evidence", "3"], {
    jq: "{realized: (.realized | {search_mode, candidate_count, selected_evidence_count}), evidence: [.evidence[] | {excerpt, agent: .citation.agent, trust: .trust.trust_tier}], omitted: [.omitted.items[].reason], warnings}",
  }),
  error: shot(["search", "rate limit", "--robot"], { stderr: true, home: FRESH }),
  capabilities: shot(["capabilities", "--json"], { jq: "keys" }),
};
const fallback = shot(["search", "stale lock", "--robot", "--robot-meta", "--limit", "1"], {
  jq: "._meta | {requested_search_mode, search_mode, fallback_tier, fallback_reason}",
});
/** Semantic mode asked for by name, with no model installed: an error, never lexical hits in disguise. */
const semanticError = shot(["search", "stale lock", "--robot", "--mode", "semantic"], { stderr: true });
const exportHtml = shot(["export-html", claudeFile, "--output-dir", join(HOME, "exports"), "--json"]);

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

writeFileSync(
  join(root, "src/captured.json"),
  JSON.stringify(
    {
      version,
      captured: new Date().toISOString().slice(0, 10),
      archive: { conversations: summary.conversations, messages: summary.messages },
      replay,
      fallback,
      semanticError,
      exportHtml,
      corrections,
      formats,
    },
    null,
    2,
  ) + "\n",
);
console.log("Wrote src/captured.json");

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
// The Quick Start help is a dialog on an empty screen: keep the dialog, with a little of the screen around it.
magick([join(work, "tui-help.png"), "-fuzz", "6%", "-trim", "+repage", "-bordercolor", "#0d0e15", "-border", "16", join(work, "tui-help.png")], "the help crop");
const helpSize = Bun.spawnSync([MAGICK, "identify", "-format", "%w", join(work, "tui-help.png")], { stdout: "pipe" }).stdout.toString();
if (Number(helpSize) > 1400) throw new Error(`The help screenshot is ${helpSize}px wide after trimming: the Quick Start dialog was not on screen.`);
// The analytics dashboard fills only the top of the screen on so small an archive: keep that part.
magick([join(work, "tui-analytics.png"), "-crop", "1600x520+0+0", "+repage", join(work, "tui-analytics.png")], "the analytics crop");
const sizes: Record<string, number[]> = { "tui-help": [1150, 575] };
for (const name of ["tui-search", "tui-detail", "tui-search-2", "tui-help", "tui-analytics"])
  for (const width of sizes[name] ?? [1600, 800]) magick([join(work, `${name}.png`), "-resize", `${width}x`, "-quality", "86", join(root, "media", `${name}-${width}.webp`)], name);
// For the hero, the same screenshot cropped to the search bar and the first two panes, legible at small sizes.
for (const width of [1100, 640]) {
  const out = join(root, "media", `tui-search-crop-${width}.webp`);
  const r = Bun.spawnSync([MAGICK, join(work, "tui-search.png"), "-crop", "1100x660+0+0", "+repage", "-resize", `${width}x`, "-quality", "86", out]);
  if (r.exitCode !== 0) throw new Error("magick failed on the hero crop");
}
console.log("Wrote media/tui-*.webp from real TUI screenshots");
