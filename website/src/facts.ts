/**
 * Numbers the site states about cass, read from the repository at build time
 * so that a claim on the page can never drift from the code it describes.
 */
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

export const repoRoot = resolve(import.meta.dir, "../..");
const read = (path: string) => readFileSync(join(repoRoot, path), "utf8");
const git = (...args: string[]) => {
  const run = Bun.spawnSync(["git", ...args], { cwd: repoRoot, stdout: "pipe", stderr: "pipe" });
  if (run.exitCode !== 0) throw new Error(`git ${args.join(" ")} failed: ${run.stderr.toString()}`);
  return run.stdout.toString().trim();
};

function must<T>(value: T | undefined | null, what: string): T {
  if (value === undefined || value === null) throw new Error(`Could not read ${what} from the repository`);
  return value;
}

const cargo = read("Cargo.toml");
/** The crate version, e.g. "0.11.0". */
export const version = must(cargo.match(/^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1], "the crate version");

const changelog = read("CHANGELOG.md");
const released = must(
  changelog.match(new RegExp(`^## \\[v${version.replaceAll(".", "\\.")}\\]\\s*[-–]+\\s*(\\d{4}-\\d{2}-\\d{2})`, "m"))?.[1],
  `the release date of v${version} in CHANGELOG.md`,
);
/** The release date of this version, from CHANGELOG.md. */
export const releasedOn = released;

/** Commits on the checked-out branch, rounded down to the hundred so the page does not imply a live counter. */
const commitCount = Number(git("rev-list", "--count", "HEAD"));
export const commits = Math.floor(commitCount / 100) * 100;
export const firstCommit = git("log", "--reverse", "--format=%ad", "--date=format:%B %Y").split("\n")[0]!;
export const buildCommit = git("rev-parse", "--short=9", "HEAD");

const tracked = (path: string) => git("ls-files", path).split("\n").filter(Boolean);
/** Golden files that pin JSON and docs output. */
export const goldens = tracked("tests/golden").filter((f) => f.endsWith(".golden")).length;
/** Integration test files at the top of tests/. */
export const testFiles = tracked("tests").filter((f) => /^tests\/[^/]+\.rs$/.test(f)).length;
export const fuzzTargets = readdirSync(join(repoRoot, "fuzz/fuzz_targets")).filter((f) => f.endsWith(".rs")).length;
/** Kebab-case error kinds in the pinned taxonomy. */
export const errorKinds = must(
  (JSON.parse(read("tests/golden/robot/error_envelope_kinds.json.golden")) as { _meta?: { total_kinds?: number } })._meta
    ?.total_kinds,
  "the error-kind count",
);

/** Theme presets: the length of `ALL: [Self; N]` in the TUI theme module. */
export const themes = Number(
  must(read("src/ui/components/theme.rs").match(/ALL:\s*\[Self;\s*(\d+)\]/)?.[1], "the theme count"),
);

/** Versioned schema migrations: the length of `MIGRATION_NAMES` in the storage module. */
export const migrations = Number(
  must(read("src/storage/sqlite.rs").match(/const MIGRATION_NAMES:\s*\[\(i64,\s*&str\);\s*(\d+)\]/)?.[1], "the migration count"),
);

/** Secret patterns in the index-time redactor: entries of SECRET_PATTERNS. */
const redactor = read("src/indexer/redact_secrets.rs");
const patternBlock = must(
  redactor.match(/static SECRET_PATTERNS[\s\S]*?vec!\[([\s\S]*?)\n\s*\]\s*\n\s*\}\);/)?.[1],
  "the SECRET_PATTERNS block",
);
export const secretPatterns = (patternBlock.match(/SecretPattern\s*\{/g) ?? []).length;

/** The README, the source of the documentation pages. */
export const readme = read("README.md");
if (!existsSync(join(repoRoot, "docs/assets/screenshots/screenshot_01.webp"))) throw new Error("Screenshots are missing");

export const repo = "https://github.com/Dicklesworthstone/coding_agent_session_search";
export const blob = (path: string) => `${repo}/blob/main/${path}`;
export const install = {
  curl: `curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/coding_agent_session_search/main/install.sh?$(date +%s)" | bash -s -- --easy-mode --verify`,
  brew: "brew install dicklesworthstone/tap/cass",
  scoop: "scoop bucket add dicklesworthstone https://github.com/Dicklesworthstone/scoop-bucket\nscoop install dicklesworthstone/cass",
  powershell: `& ([scriptblock]::Create((irm "https://raw.githubusercontent.com/Dicklesworthstone/coding_agent_session_search/main/install.ps1"))) -EasyMode -Verify`,
};
