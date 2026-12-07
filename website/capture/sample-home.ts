/**
 * A sample HOME with coding-agent sessions written in each agent's real on-disk
 * format. The site's screenshots and terminal output come from the real cass
 * binary indexing this directory, so no one's private history is shown.
 * The conversations are written for the site; the formats are the agents' own.
 *
 * 54 sessions from ten agents, over two months of work on seven invented projects
 * under /Users/me/src: the same problems come up with different agents and in
 * different words, and a few sessions contain credentials that cass must redact.
 */
import { mkdirSync, utimesSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

/* ---------- Invented ids and values ---------- */

/** Deterministic hex from a seed (FNV-1a), so every id is invented and stable from run to run. */
function hex(seed: string, n: number) {
  let out = "";
  for (let k = 0; out.length < n; k++) {
    let h = 0x811c9dc5;
    for (const c of `${seed}#${k}`) h = Math.imul(h ^ c.charCodeAt(0), 0x01000193) >>> 0;
    out += h.toString(16).padStart(8, "0");
  }
  return out.slice(0, n);
}
/** A version 4 UUID made from a seed. */
function uuid(seed: string) {
  const h = hex(seed, 32);
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-4${h.slice(13, 16)}-${"89ab"[parseInt(h[16]!, 16) % 4]}${h.slice(17, 20)}-${h.slice(20, 32)}`;
}
/** A version 7 UUID, whose first 48 bits are the time in ms, as Codex names its rollouts. */
function uuid7(seed: string, at: string) {
  const t = Date.parse(at).toString(16).padStart(12, "0");
  const h = hex(seed, 20);
  return `${t.slice(0, 8)}-${t.slice(8, 12)}-7${h.slice(0, 3)}-${"89ab"[parseInt(h[3]!, 16) % 4]}${h.slice(4, 7)}-${h.slice(7, 19)}`;
}
/** n characters from `set`, chosen by a seed. */
function chars(seed: string, n: number, set: string) {
  const h = hex(seed, n * 2);
  let s = "";
  for (let i = 0; i < n; i++) s += set[parseInt(h.slice(i * 2, i * 2 + 2), 16) % set.length];
  return s;
}
const UPPER = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const ALNUM = UPPER + "abcdefghijklmnopqrstuvwxyz";

/**
 * Invented credentials pasted into a few sessions, in the shapes cass's redaction recognizes (AWS keys, a
 * Stripe key, a GitHub token, a Slack token, a JWT, a database URL with a password). They are put together
 * at run time so no credential-shaped string sits in the repository; none of them works anywhere. cass must
 * redact every one before it reaches the index, and the capture checks that none appears in its output.
 */
export const PLANTED_SECRETS = {
  awsKeyId: ["AK", "IA", chars("aws-key-id", 16, UPPER)].join(""),
  awsSecret: chars("aws-secret", 40, ALNUM + "/+"),
  awsKeyId2: ["AK", "IA", chars("aws-key-id-2", 16, UPPER)].join(""),
  dbPassword: chars("db-password", 18, ALNUM),
  stripeKey: ["sk", "_live_", chars("stripe-key", 24, ALNUM)].join(""),
  stripeWebhook: ["wh", "sec_", chars("stripe-webhook", 32, ALNUM)].join(""),
  githubToken: ["gh", "p_", chars("github-token", 36, ALNUM)].join(""),
  slackToken: ["xo", "xb-", chars("slack-a", 10, "0123456789"), "-", chars("slack-b", 13, "0123456789"), "-", chars("slack-c", 24, ALNUM)].join(""),
  jwt: ["ey", "J", "hbGciOiJSUzI1NiIsImtpZCI6InJ0LTIwMjYtMTEifQ", ".", "ey", "J", "zdWIiOiJ1c3JfOGsyZjQxIiwidHlwIjoicmVmcmVzaCJ9", ".", chars("jwt-sig", 43, ALNUM + "-_")].join(""),
};

/** One turn of a session: a prompt, the reply, and optionally a tool call the reply makes. */
interface Step {
  u: string;
  a: string;
  tool?: { name: string; input: Record<string, unknown>; output?: string; exit?: number };
  /** A thinking summary, for the agents that record one: [subject, description]. */
  think?: [string, string];
}
interface Session {
  /** The project under /Users/me/src. */
  project: string;
  /** When the first prompt was sent (UTC). */
  start: string;
  /** For the agents that store a title; the others take the first prompt. */
  title?: string;
  steps: Step[];
}

/** When each prompt, tool call and reply happened: a reply comes 24 s plus a little per character after its prompt, the next prompt a few minutes later. */
function times(start: string, steps: Step[]) {
  let t = Date.parse(start);
  return steps.map((s, k) => {
    const user = t;
    const reply = user + 24_000 + s.a.length * 40;
    t = reply + (140 + 70 * k + (s.u.length % 5) * 30) * 1000;
    return { user, tool: user + 9_000, reply };
  });
}
const iso = (ms: number) => new Date(ms).toISOString();
/** Invented token counts for one turn. */
const tokens = (s: Step, k: number) => ({ input: 1900 + 1100 * k + s.u.length * 3, output: Math.round(s.a.length / 3.6) + 40, cached: 6000 * k });

/* ---------- Which files the format figure shows ---------- */

const formatSample = {
  amp: { project: "web-dashboard", seed: "web-bundle" },
  copilot: { project: "web-dashboard", seed: "web-playwright" },
  factory: { project: "infra", seed: "infra-cert" },
  cline: { start: "2026-10-24T17:30:12.000Z" },
};

/** Sample files the format figure shows, by connector slug. */
export const sampleFiles: Record<string, string> = {
  claude_code: ".claude/projects/-Users-me-src-notes-sync/3f1c9a2e-7b41-4d2a-9c3e-5a8f0d1e2b47.jsonl",
  codex: ".codex/sessions/2026/11/30/rollout-2026-11-30T10-41-07-0193b6a2.jsonl",
  gemini: ".gemini/tmp/6c2f9e81/chats/session-2026-11-26T11-20.json",
  aider: ".aider.chat.history.md",
  pi_agent: ".pi/agent/sessions/--Users-me-src-notes-sync--/2026-11-18T08-30-00-000Z_c4d5e6f7-1a2b-4c3d-8e9f-0a1b2c3d4e5f.jsonl",
  amp: `.local/share/amp/threads/T-${uuid(`amp:${formatSample.amp.seed}`)}.json`,
  copilot_cli: `.copilot/session-state/${uuid(`copilot:${formatSample.copilot.seed}`)}/events.jsonl`,
  factory: `.factory/sessions/-Users-me-src-${formatSample.factory.project}/${uuid(`factory:${formatSample.factory.seed}`)}.jsonl`,
  cline: `Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/${Date.parse(formatSample.cline.start)}/api_conversation_history.json`,
};

/** A Claude Code session where the user pasted AWS keys from a CI log: the HTML export shows them redacted. */
export const redactionSample = `.claude/projects/-Users-me-src-infra/${uuid("claude:infra-leaked-keys")}.jsonl`;

/** How many sessions writeSampleHome writes, by connector; the capture checks cass indexed exactly these. */
export const SAMPLE_AGENTS: Record<string, number> = {
  claude_code: 11,
  codex: 8,
  gemini: 8,
  cline: 5,
  opencode: 5,
  copilot_cli: 5,
  amp: 4,
  pi_agent: 4,
  factory: 3,
  aider: 1,
};
export const SAMPLE_SESSIONS = Object.values(SAMPLE_AGENTS).reduce((a, b) => a + b, 0);
/** The Codex rollouts among them (the WebAssembly build cannot read Codex's format). */
export const SAMPLE_CODEX_SESSIONS = SAMPLE_AGENTS.codex!;

export function writeSampleHome(home: string) {
  const put = (path: string, data: string) => {
    const p = join(home, path);
    mkdirSync(dirname(p), { recursive: true });
    writeFileSync(p, data);
  };
  const jsonl = (rows: object[]) => rows.map((r) => JSON.stringify(r)).join("\n") + "\n";

  /* ---------- Claude Code ---------- */
  type Turn = { at: string; user?: string; text?: string; tool?: [string, object] };
  const claude = (path: string, session: string, cwd: string, turns: Turn[]) => {
    let parent: string | null = null;
    const rows = turns.map((t, i) => {
      const uuid = `${session.slice(0, 8)}-${String(i).padStart(4, "0")}`;
      const base = { parentUuid: parent, cwd, sessionId: session, version: "2.1.4", gitBranch: "main", uuid, timestamp: t.at };
      parent = uuid;
      if (t.user) return { ...base, type: "user", message: { role: "user", content: t.user } };
      const content: object[] = [{ type: "text", text: t.text }];
      if (t.tool) content.push({ type: "tool_use", id: `toolu_${i}`, name: t.tool[0], input: t.tool[1] });
      // Token usage as Claude Code records it on each assistant message; the counts are invented.
      const usage = { input_tokens: 2400 + 1700 * i, cache_read_input_tokens: 9000 * i, output_tokens: Math.round(t.text!.length / 3) };
      return { ...base, type: "assistant", message: { model: "claude-opus-4-5", role: "assistant", type: "message", content, usage } };
    });
    put(path, jsonl(rows));
  };

  claude(sampleFiles.claude_code!, "3f1c9a2e-7b41-4d2a-9c3e-5a8f0d1e2b47", "/Users/me/src/notes-sync", [
    { at: "2026-12-02T14:02:11.408Z", user: "Sync hangs forever after the laptop wakes from sleep. Can you find out why?" },
    {
      at: "2026-12-02T14:02:19.120Z",
      text: "The sync worker takes sync.lock before it starts and only removes it on a clean exit. When the laptop sleeps mid-sync, the process is killed and the stale lock stays behind, so every later run waits on it.",
      tool: ["Read", { file_path: "src/sync/lock.rs" }],
    },
    { at: "2026-12-02T14:05:40.002Z", user: "Can we detect a stale lock instead of waiting forever?" },
    {
      at: "2026-12-02T14:06:02.731Z",
      text: "Yes. The lock file now records the owner's pid and start time. A new run checks whether that process is still alive; if not, the lock is stale and gets replaced. Live locks still block, with a clear message naming the pid.",
      tool: ["Edit", { file_path: "src/sync/lock.rs" }],
    },
  ]);

  claude(".claude/projects/-Users-me-src-billing-api/8a2d4c61-0f3e-4b5a-a1c2-9e7d6b5a4f30.jsonl", "8a2d4c61-0f3e-4b5a-a1c2-9e7d6b5a4f30", "/Users/me/src/billing-api", [
    { at: "2026-11-28T09:12:30.000Z", user: "Users get logged out every hour, but the access token should refresh silently." },
    {
      at: "2026-11-28T09:13:05.000Z",
      text: "Two tabs call the refresh endpoint at the same moment. The second request presents a refresh token the first one already rotated, so the server revokes the session. I added a single-flight lock around the token refresh so concurrent requests wait for one renewal.",
      tool: ["Read", { file_path: "src/auth/refresh.ts" }],
    },
  ]);

  claude(".claude/projects/-Users-me-src-infra/c7e2b9d4-1f6a-4c3b-8d2e-7a9f0b1c2d3e.jsonl", "c7e2b9d4-1f6a-4c3b-8d2e-7a9f0b1c2d3e", "/Users/me/src/infra", [
    { at: "2026-12-04T16:40:02.000Z", user: "terraform apply fails with: Error acquiring the state lock. Nobody else is running it." },
    {
      at: "2026-12-04T16:40:31.000Z",
      text: "The lock in the DynamoDB table belongs to a CI job that was cancelled mid-apply, so it never released it; its lock ID is in the error. No apply is running in CI now, so I ran terraform force-unlock with that ID and the plan runs again.",
      tool: ["Bash", { command: "terraform force-unlock -force 6f1d2c3b-8e4a-4b7c-9d0e-1f2a3b4c5d6e" }],
    },
    { at: "2026-12-04T16:44:10.000Z", user: "Can CI release the lock itself when a job is cancelled?" },
    {
      at: "2026-12-04T16:45:02.000Z",
      text: "Yes. The apply step now traps SIGTERM and runs force-unlock for its own lock ID before it exits, and it passes -lock-timeout=20m so a second run waits for the lock instead of failing.",
      tool: ["Edit", { file_path: "ci/apply.sh" }],
    },
  ]);

  claude(".claude/projects/-Users-me-src-web-dashboard/2b9f4e70-6c1d-4a8e-b3f5-0d7c9a1e8b24.jsonl", "2b9f4e70-6c1d-4a8e-b3f5-0d7c9a1e8b24", "/Users/me/src/web-dashboard", [
    { at: "2026-12-03T10:15:44.000Z", user: "The revenue chart re-renders on every keystroke in the search box. Make typing smooth again." },
    {
      at: "2026-12-03T10:16:20.000Z",
      text: "The chart reads the whole filter state from one context, so every keystroke re-renders it. I moved the search text into its own context and memoized the chart on the date range and series it uses; typing no longer touches it.",
      tool: ["Read", { file_path: "src/components/RevenueChart.tsx" }],
    },
  ]);

  claude(".claude/projects/-Users-me-src-billing-api/e41c7a93-5d2b-4f6e-8a1c-3b9d0e7f6a52.jsonl", "e41c7a93-5d2b-4f6e-8a1c-3b9d0e7f6a52", "/Users/me/src/billing-api", [
    { at: "2026-11-15T13:30:05.000Z", user: "Two workers sometimes charge the same invoice twice." },
    {
      at: "2026-11-15T13:31:12.000Z",
      text: "Both workers select the same due invoice before either marks it as taken. The query now uses SELECT ... FOR UPDATE SKIP LOCKED, so each worker locks the rows it takes and the other skips them, and a unique key on (invoice_id, attempt) catches anything that slips through.",
      tool: ["Edit", { file_path: "src/jobs/charge_invoices.sql" }],
    },
  ]);

  /* ---------- Codex ---------- */
  const said = (timestamp: string, role: "user" | "assistant", text: string) => ({
    timestamp,
    type: "response_item",
    payload: { type: "message", role, content: [{ type: role === "user" ? "input_text" : "output_text", text }] },
  });
  const codex = (path: string, id: string, cwd: string, rows: { timestamp: string }[]) =>
    put(path, jsonl([{ timestamp: rows[0]!.timestamp, type: "session_meta", payload: { id, cwd, cli_version: "0.64.0", git: { branch: "main" } } }, ...rows]));

  codex(sampleFiles.codex!, "0193b6a2-5c1d-7e8f-9a0b-1c2d3e4f5a6b", "/Users/me/src/notes-sync", [
    said("2026-11-30T10:41:07.551Z", "user", "sqlite says database is locked while sync runs. Fix it without slowing sync down."),
    {
      timestamp: "2026-11-30T10:41:20.000Z",
      type: "event_msg",
      payload: { type: "tool_call", name: "bash", call_id: "call_1", input: { cmd: "rg -n 'BEGIN|busy_timeout' src/", cwd: "/Users/me/src/notes-sync" } },
    } as { timestamp: string },
    said(
      "2026-11-30T10:43:52.877Z",
      "assistant",
      "The worker opens a write transaction and then waits on the network, so every reader hits database is locked. I moved the HTTP call outside the transaction, turned on WAL mode and set busy_timeout to 5000 ms. The lock errors are gone in the stress test.",
    ),
    { timestamp: "2026-11-30T10:43:53.010Z", type: "event_msg", payload: { type: "token_count", input_tokens: 18233, output_tokens: 912 } } as { timestamp: string },
  ]);

  codex(".codex/sessions/2026/11/24/rollout-2026-11-24T16-05-44-0193a1f4.jsonl", "0193a1f4-2b3c-7d4e-8f9a-0b1c2d3e4f50", "/Users/me/src/ledger", [
    said("2026-11-24T16:05:44.100Z", "user", "test_settlement_window is flaky on CI. Make it deterministic."),
    said(
      "2026-11-24T16:09:12.400Z",
      "assistant",
      "The test reads the wall clock and fails whenever CI crosses midnight UTC. I froze time with a fixed clock in the fixture; the flaky test passed 500 runs in a row.",
    ),
  ]);

  codex(".codex/sessions/2026/12/01/rollout-2026-12-01T09-12-30-0193c2d8.jsonl", "0193c2d8-7e1f-7a2b-8c3d-4e5f6a7b8c9d", "/Users/me/src/infra", [
    said("2026-12-01T09:12:30.200Z", "user", "The migration that adds an index to events hangs in production and takes the API down with it."),
    said(
      "2026-12-01T09:16:48.900Z",
      "assistant",
      "CREATE INDEX takes a lock that blocks writes to events, which gets about 3,000 inserts a second, so the migration waits behind them and every new insert queues behind the migration. It now uses CREATE INDEX CONCURRENTLY outside a transaction, with lock_timeout set to 5s so it fails fast instead of stalling the app.",
    ),
  ]);

  codex(".codex/sessions/2026/11/27/rollout-2026-11-27T19-48-02-0193b0e5.jsonl", "0193b0e5-3a4b-7c5d-9e6f-7a8b9c0d1e2f", "/Users/me/src/mobile-app", [
    said("2026-11-27T19:48:02.000Z", "user", "When the app comes back from the background, the token refresh runs in a loop until the user logs in again."),
    said(
      "2026-11-27T19:51:30.000Z",
      "assistant",
      "On resume every pending request sees an expired access token and starts its own token refresh. The first one rotates the refresh token, so the others fail and retry. Requests now wait behind a single refresh promise and replay with the new token.",
    ),
  ]);

  codex(".codex/sessions/2026/11/12/rollout-2026-11-12T08-05-19-01938f2c.jsonl", "01938f2c-9d0e-7f1a-8b2c-3d4e5f6a7b8c", "/Users/me/src/web-dashboard", [
    said("2026-11-12T08:05:19.000Z", "user", "CI fails with: lockfile needs to be updated, but --frozen-lockfile was passed."),
    said(
      "2026-11-12T08:07:41.000Z",
      "assistant",
      "package.json pins react 19.2 but pnpm-lock.yaml still resolves 19.1: the bump was committed without running pnpm install. I regenerated the lockfile with the pnpm version CI uses (9.15) and committed it; the frozen install passes.",
    ),
  ]);

  /* ---------- Gemini CLI ---------- */
  const gemini = (path: string, hash: string, sessionId: string, messages: [type: "user" | "model", at: string, content: string][]) =>
    put(
      path,
      JSON.stringify(
        {
          sessionId,
          projectHash: hash,
          startTime: messages[0]![1],
          lastUpdated: messages.at(-1)![1],
          messages: messages.map(([type, timestamp, content]) => ({ type, content, timestamp })),
        },
        null,
        2,
      ) + "\n",
    );
  gemini(sampleFiles.gemini!, "6c2f9e81", "a81e44d0-3b2c-4d5e-8f60-7a8b9c0d1e2f", [
    ["user", "2026-11-26T11:20:03Z", "The API rejects the JWT right after login, then accepts it a minute later. Why?"],
    [
      "model",
      "2026-11-26T11:20:41Z",
      "The gateway clock runs 90 seconds behind the identity provider, so the token's iat is in the future when it arrives. Allowing 120 seconds of clock skew in the JWT verifier fixes login and the first token refresh.",
    ],
  ]);
  gemini(".gemini/tmp/6c2f9e81/chats/session-2026-11-19T15-02.json", "6c2f9e81", "b7d10e22-9a8b-4c7d-9e6f-5a4b3c2d1e0f", [
    ["user", "2026-11-19T15:02:10Z", "Rebase keeps conflicting on pnpm-lock.yaml. What's the clean way?"],
    ["model", "2026-11-19T15:02:58Z", "Don't hand-merge the lockfile. Take either side with git checkout --theirs pnpm-lock.yaml, run pnpm install to regenerate it, then git add and continue the rebase."],
  ]);
  gemini(".gemini/tmp/9d3b7a10/chats/session-2026-11-22T21-40.json", "9d3b7a10", "c2e8f491-7b6a-4d3c-a2e1-f0d9c8b7a6e5", [
    ["user", "2026-11-22T21:40:12Z", "The nightly invoice cron sometimes runs twice since we scaled to two pods. How do we stop that?"],
    [
      "model",
      "2026-11-22T21:41:05Z",
      "Take a lock in Redis first: SET invoice-cron <random token> NX PX 600000, and run the job only if the SET succeeded. Release it with a script that deletes the key only if it still holds your token. If a pod dies mid-run, the lock expires after ten minutes.",
    ],
  ]);
  gemini(".gemini/tmp/4e8c2d55/chats/session-2026-11-29T09-05.json", "4e8c2d55", "d9a1b2c3-4e5f-4a6b-8c7d-9e0f1a2b3c4d", [
    ["user", "2026-11-29T09:05:31Z", "Our refresh token expires after 24 hours even though the docs say 30 days."],
    [
      "model",
      "2026-11-29T09:06:20Z",
      "The identity provider caps refresh tokens at the client's session lifetime, and the mobile client's is set to 24 hours. Raise the client session maximum to 30 days, or request offline access so token refresh isn't tied to the session.",
    ],
  ]);

  /* ---------- Aider ---------- */
  put(
    sampleFiles.aider!,
    `
# aider chat started at 2026-11-21 16:05:12

#### /add src/auth/session.ts

> Added src/auth/session.ts to the chat

#### store the refresh token in an httpOnly cookie instead of localStorage

I'll move the refresh token into an httpOnly, SameSite=strict cookie, keep the access token in memory only, and make the refresh endpoint read the cookie.

#### also clear that cookie when the password is reset

Done: resetting the password now revokes every session and clears the refresh token cookie, so the next request goes to login instead of failing a refresh.
`,
  );

  /* ---------- Pi-Agent ---------- */
  put(
    sampleFiles.pi_agent!,
    jsonl([
      { type: "session", id: "c4d5e6f7-1a2b-4c3d-8e9f-0a1b2c3d4e5f", timestamp: "2026-11-18T08:30:00.000Z", cwd: "/Users/me/src/notes-sync", provider: "anthropic", modelId: "claude-sonnet-4-5", thinkingLevel: "medium" },
      {
        type: "message",
        timestamp: "2026-11-18T08:30:01.000Z",
        message: { role: "user", content: [{ type: "text", text: "Is a pid file enough to detect a stale lock, or should sync use flock?" }], timestamp: 1794990601000 },
      },
      {
        type: "message",
        timestamp: "2026-11-18T08:30:09.000Z",
        message: {
          role: "assistant",
          content: [
            { type: "thinking", thinking: "pid files can be reused by an unrelated process after a reboot; flock releases on process death." },
            { type: "text", text: "Prefer flock: the kernel releases it when the process dies, so a crash can never leave a stale lock. A pid file can name a pid that a different process reuses after a reboot." },
          ],
          timestamp: 1794990609000,
        },
      },
    ]),
  );
  put(
    ".pi/agent/sessions/--Users-me-src-ledger--/2026-11-10T17-22-00-000Z_e8f9a0b1-2c3d-4e5f-9a6b-7c8d9e0f1a2b.jsonl",
    jsonl([
      { type: "session", id: "e8f9a0b1-2c3d-4e5f-9a6b-7c8d9e0f1a2b", timestamp: "2026-11-10T17:22:00.000Z", cwd: "/Users/me/src/ledger", provider: "anthropic", modelId: "claude-sonnet-4-5", thinkingLevel: "low" },
      {
        type: "message",
        timestamp: "2026-11-10T17:22:01.000Z",
        message: { role: "user", content: [{ type: "text", text: "Should the ledger writer use a mutex or a channel to keep postings in order?" }], timestamp: 1794331321000 },
      },
      {
        type: "message",
        timestamp: "2026-11-10T17:22:14.000Z",
        message: {
          role: "assistant",
          content: [
            {
              type: "text",
              text: "Use one goroutine that owns the ledger and receives postings on a channel. A mutex works too, but every caller would hold the lock across the database write; with the channel, postings are applied one at a time in the order they arrive.",
            },
          ],
          timestamp: 1794331334000,
        },
      },
    ]),
  );

  // Aider dates a chat by its history file's modification time, so give the file the time of its last message.
  const aiderLast = new Date("2026-11-21T16:09:48Z");
  utimesSync(join(home, sampleFiles.aider!), aiderLast, aiderLast);

  writeMoreSessions(put, jsonl, claude, said);
}

type Put = (path: string, data: string) => void;
type Jsonl = (rows: object[]) => string;
type ClaudeWriter = (path: string, session: string, cwd: string, turns: { at: string; user?: string; text?: string; tool?: [string, object] }[]) => void;
type Said = (timestamp: string, role: "user" | "assistant", text: string) => object;

/** The other 37 sessions, each in its agent's own format, written from the steps of a Session. */
function writeMoreSessions(put: Put, jsonl: Jsonl, claude: ClaudeWriter, said: Said) {
  const S = PLANTED_SECRETS;
  const cwdOf = (s: Session) => `/Users/me/src/${s.project}`;
  const pretty = (v: unknown) => JSON.stringify(v, null, 2) + "\n";

  /* ---------- Writers, one per format ---------- */

  const claudeCode = (seed: string, s: Session) => {
    const id = uuid(`claude:${seed}`);
    const at = times(s.start, s.steps);
    claude(
      `.claude/projects/-Users-me-src-${s.project}/${id}.jsonl`,
      id,
      cwdOf(s),
      s.steps.flatMap((step, k) => [
        { at: iso(at[k]!.user), user: step.u },
        { at: iso(at[k]!.reply), text: step.a, ...(step.tool ? { tool: [step.tool.name, step.tool.input] as [string, object] } : {}) },
      ]),
    );
  };

  const codex = (seed: string, s: Session) => {
    const id = uuid7(`codex:${seed}`, s.start);
    const at = times(s.start, s.steps);
    const total = { input_tokens: 0, cached_input_tokens: 0, output_tokens: 0, reasoning_output_tokens: 0, total_tokens: 0 };
    const rows: object[] = [
      { timestamp: s.start, type: "session_meta", payload: { id, timestamp: s.start, cwd: cwdOf(s), originator: "codex_cli_rs", cli_version: "0.64.0", instructions: null, git: { branch: "main" } } },
    ];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      rows.push(said(iso(t.user), "user", step.u));
      if (step.think) rows.push({ timestamp: iso(t.user + 5000), type: "event_msg", payload: { type: "agent_reasoning", text: `**${step.think[0]}**\n\n${step.think[1]}` } });
      if (step.tool) {
        const call_id = `call_${chars(`${seed}:${k}`, 24, ALNUM)}`;
        rows.push({ timestamp: iso(t.tool), type: "response_item", payload: { type: "function_call", name: "shell", arguments: JSON.stringify({ command: ["bash", "-lc", step.tool.input.command], workdir: cwdOf(s) }), call_id } });
        if (step.tool.output)
          rows.push({
            timestamp: iso(t.tool + 2600),
            type: "response_item",
            payload: { type: "function_call_output", call_id, output: `Exit code: ${step.tool.exit ?? 0}\nWall time: 2.6 seconds\nOutput:\n${step.tool.output}` },
          });
      }
      rows.push(said(iso(t.reply), "assistant", step.a));
      const n = tokens(step, k);
      const last = { input_tokens: n.input + n.cached, cached_input_tokens: n.cached, output_tokens: n.output, reasoning_output_tokens: Math.round(n.output / 3), total_tokens: n.input + n.cached + n.output };
      for (const key of Object.keys(total) as (keyof typeof total)[]) total[key] += last[key];
      rows.push({ timestamp: iso(t.reply + 40), type: "event_msg", payload: { type: "token_count", info: { total_token_usage: { ...total }, last_token_usage: last, model_context_window: 272000 } } });
    });
    const [y, m, d] = s.start.slice(0, 10).split("-");
    put(`.codex/sessions/${y}/${m}/${d}/rollout-${s.start.slice(0, 19).replaceAll(":", "-")}-${id}.jsonl`, jsonl(rows));
  };

  const gemini = (hash: string, seed: string, s: Session) => {
    const sessionId = uuid(`gemini:${seed}`);
    const at = times(s.start, s.steps);
    const messages: object[] = [];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      messages.push({ id: uuid(`${seed}:u${k}`), timestamp: iso(t.user), type: "user", content: step.u });
      const n = tokens(step, k);
      const msg: Record<string, unknown> = { id: uuid(`${seed}:g${k}`), timestamp: iso(t.reply), type: "gemini", content: step.a };
      if (step.think) msg.thoughts = [{ subject: step.think[0], description: step.think[1], timestamp: iso(t.user + 4000) }];
      if (step.tool) {
        const id = `run_shell_command-${t.tool}-${hex(`${seed}:${k}`, 13)}`;
        msg.toolCalls = [
          {
            id,
            name: "run_shell_command",
            args: step.tool.input,
            result: [{ functionResponse: { id, name: "run_shell_command", response: { output: step.tool.output ?? "" } } }],
            status: "success",
            timestamp: iso(t.tool),
            displayName: "Shell",
            description: "Runs a shell command in the project directory.",
            resultDisplay: step.tool.output ?? "",
            renderOutputAsMarkdown: false,
          },
        ];
      }
      const thoughts = step.think ? 160 : 0;
      msg.tokens = { input: n.input + n.cached, output: n.output, cached: n.cached, thoughts, tool: 0, total: n.input + n.cached + n.output + thoughts };
      msg.model = "gemini-2.5-pro";
      messages.push(msg);
    });
    const file = `session-${s.start.slice(0, 16).replace(":", "-")}-${sessionId.slice(0, 8)}.json`;
    put(`.gemini/tmp/${hash}/chats/${file}`, pretty({ sessionId, projectHash: hash, startTime: iso(at[0]!.user), lastUpdated: iso(at.at(-1)!.reply), messages }));
  };

  const pi = (seed: string, s: Session) => {
    const id = uuid(`pi:${seed}`);
    const at = times(s.start, s.steps);
    let parent: string | null = null;
    const entry = (key: string, ms: number, message: object) => {
      const e = { type: "message", id: hex(`${seed}:${key}`, 8), parentId: parent, timestamp: iso(ms), message };
      parent = e.id;
      return e;
    };
    const rows: object[] = [{ type: "session", version: 3, id, timestamp: iso(at[0]!.user - 2000), cwd: cwdOf(s), provider: "anthropic", modelId: "claude-sonnet-4-5", thinkingLevel: "medium" }];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      rows.push(entry(`u${k}`, t.user, { role: "user", content: [{ type: "text", text: step.u }], timestamp: t.user }));
      const n = tokens(step, k);
      const callId = `toolu_${chars(`${seed}:${k}`, 24, ALNUM)}`;
      const content: object[] = [];
      if (step.think) content.push({ type: "thinking", thinking: `${step.think[0]}: ${step.think[1]}` });
      content.push({ type: "text", text: step.a });
      if (step.tool) content.push({ type: "toolCall", id: callId, name: step.tool.name, arguments: step.tool.input });
      const cost = { input: n.input * 3e-6, output: n.output * 15e-6, cacheRead: n.cached * 0.3e-6, cacheWrite: 0 };
      rows.push(
        entry(`a${k}`, t.reply, {
          role: "assistant",
          content,
          api: "anthropic-messages",
          provider: "anthropic",
          model: "claude-sonnet-4-5",
          usage: { input: n.input, output: n.output, cacheRead: n.cached, cacheWrite: 0, totalTokens: n.input + n.output + n.cached, cost: { ...cost, total: cost.input + cost.output + cost.cacheRead } },
          stopReason: step.tool ? "toolUse" : "stop",
          timestamp: t.reply,
        }),
      );
      if (step.tool?.output)
        rows.push(
          entry(`t${k}`, t.reply + 2000, { role: "toolResult", toolCallId: callId, toolName: step.tool.name, content: [{ type: "text", text: step.tool.output }], isError: false, timestamp: t.reply + 2000 }),
        );
    });
    const stamp = iso(at[0]!.user - 2000).replaceAll(":", "-").replace(".", "-");
    put(`.pi/agent/sessions/--Users-me-src-${s.project}--/${stamp}_${id}.jsonl`, jsonl(rows));
  };

  /** Cline (VS Code): one directory per task, named for the time the task started. */
  const cline = (s: Session) => {
    const task = String(Date.parse(s.start));
    const at = times(s.start, s.steps);
    const history: object[] = [];
    const files: object[] = [];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      history.push({ role: "user", content: [{ type: "text", text: step.u }], ts: t.user });
      const id = `toolu_${chars(`${task}:${k}`, 24, ALNUM)}`;
      const content: object[] = [{ type: "text", text: step.a }];
      if (step.tool) content.push({ type: "tool_use", id, name: step.tool.name, input: step.tool.input });
      history.push({ role: "assistant", content, ts: t.reply });
      if (step.tool?.output) history.push({ role: "user", content: [{ type: "tool_result", tool_use_id: id, content: step.tool.output }], ts: t.reply + 3000 });
      const path = step.tool?.input.path;
      if (typeof path === "string" && !files.some((f) => (f as { path: string }).path === path))
        files.push({ path, record_state: "active", record_source: step.tool!.name === "read_file" ? "read_tool" : "cline_edited", cline_read_date: t.tool, cline_edit_date: step.tool!.name === "read_file" ? null : t.reply, user_edit_date: null });
    });
    const dir = `Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/${task}`;
    put(`${dir}/api_conversation_history.json`, JSON.stringify(history));
    put(
      `${dir}/task_metadata.json`,
      JSON.stringify({ files_in_context: files, model_usage: [{ ts: at[0]!.reply, model_id: "claude-sonnet-4-5", model_provider_id: "anthropic", mode: "act" }], title: s.title, cwd: cwdOf(s) }),
    );
  };

  const amp = (seed: string, s: Session) => {
    const id = `T-${uuid(`amp:${seed}`)}`;
    const at = times(s.start, s.steps);
    const messages: object[] = [];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      const n = tokens(step, k);
      const toolId = `toolu_${chars(`${seed}:${k}`, 24, ALNUM)}`;
      messages.push({ role: "user", messageId: messages.length, content: [{ type: "text", text: step.u }], meta: { sentAt: t.user } });
      const content: object[] = [{ type: "text", text: step.a }];
      if (step.tool) content.push({ type: "tool_use", id: toolId, name: step.tool.name, input: step.tool.input });
      messages.push({
        role: "assistant",
        messageId: messages.length,
        content,
        state: { type: "complete", stopReason: step.tool ? "tool_use" : "end_turn" },
        usage: { model: "claude-sonnet-4-5-20250929", maxInputTokens: 168000, inputTokens: n.input, outputTokens: n.output, cacheCreationInputTokens: 900, cacheReadInputTokens: n.cached, totalInputTokens: n.input + 900 + n.cached, timestamp: iso(t.reply) },
      });
      if (step.tool?.output)
        messages.push({ role: "user", messageId: messages.length, content: [{ type: "tool_result", toolUseID: toolId, run: { status: "done", result: { output: step.tool.output, exitCode: step.tool.exit ?? 0 } } }], meta: { sentAt: t.reply + 2500 } });
    });
    put(
      `.local/share/amp/threads/${id}.json`,
      pretty({
        v: messages.length * 3,
        id,
        created: at[0]!.user,
        title: s.title,
        env: { initial: { trees: [{ displayName: s.project, uri: `file:///Users/me/src/${s.project}` }], platform: { os: "darwin", cpuArchitecture: "arm64", client: "CLI", clientType: "cli" } } },
        messages,
      }),
    );
  };

  /** OpenCode's file storage: a session file, then one file per message and one per message part. */
  const opencode = (seed: string, s: Session) => {
    const root = ".local/share/opencode/storage";
    const projectID = hex(`opencode:${s.project}`, 40);
    const at = times(s.start, s.steps);
    // OpenCode ids start with the creation time in hex, so they sort in the order things happened.
    const oid = (prefix: string, ms: number, seq: number, key: string) => `${prefix}_${(ms * 16 + seq).toString(16).padStart(12, "0")}${chars(`${seed}:${key}`, 14, ALNUM)}`;
    const sid = oid("ses", at[0]!.user, 0, "session");
    const cwd = cwdOf(s);
    put(`${root}/session/${projectID}/${sid}.json`, pretty({ id: sid, version: "1.0.20", projectID, directory: cwd, title: s.title, time: { created: at[0]!.user, updated: at.at(-1)!.reply } }));
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      const um = oid("msg", t.user, 0, `u${k}`);
      put(`${root}/message/${sid}/${um}.json`, pretty({ id: um, sessionID: sid, role: "user", time: { created: t.user } }));
      const up = oid("prt", t.user, 1, `u${k}p`);
      put(`${root}/part/${um}/${up}.json`, pretty({ id: up, sessionID: sid, messageID: um, type: "text", text: step.u }));
      const am = oid("msg", t.user + 1200, 0, `a${k}`);
      const n = tokens(step, k);
      put(
        `${root}/message/${sid}/${am}.json`,
        pretty({
          id: am,
          sessionID: sid,
          role: "assistant",
          time: { created: t.user + 1200, completed: t.reply },
          modelID: "claude-sonnet-4-5",
          providerID: "anthropic",
          mode: "build",
          path: { cwd, root: cwd },
          cost: Math.round((n.input * 3e-6 + n.output * 15e-6) * 1e5) / 1e5,
          tokens: { input: n.input, output: n.output, reasoning: 0, cache: { read: n.cached, write: 0 } },
          system: [],
        }),
      );
      const ap = oid("prt", t.user + 1200, 1, `a${k}p`);
      put(`${root}/part/${am}/${ap}.json`, pretty({ id: ap, sessionID: sid, messageID: am, type: "text", text: step.a, time: { start: t.user + 1500, end: t.reply } }));
      if (step.tool) {
        const tp = oid("prt", t.user + 1200, 2, `a${k}t`);
        put(
          `${root}/part/${am}/${tp}.json`,
          pretty({
            id: tp,
            sessionID: sid,
            messageID: am,
            type: "tool",
            tool: step.tool.name,
            callID: `toolu_${chars(`${seed}:${k}`, 24, ALNUM)}`,
            state: { status: "completed", input: step.tool.input, output: step.tool.output ?? "", title: String(step.tool.input.command ?? step.tool.input.filePath ?? ""), metadata: { exit: step.tool.exit ?? 0 }, time: { start: t.tool, end: t.tool + 2600 } },
          }),
        );
      }
    });
  };

  /** GitHub Copilot CLI: one event log per session. */
  const copilot = (seed: string, s: Session) => {
    const sessionId = uuid(`copilot:${seed}`);
    const at = times(s.start, s.steps);
    const begin = iso(at[0]!.user - 3000);
    const rows: object[] = [{ type: "session.start", data: { sessionId, version: 1, producer: "copilot-agent", copilotVersion: "0.0.365", startTime: begin, cwd: cwdOf(s) }, timestamp: begin }];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      const callId = `toolu_${chars(`${seed}:${k}`, 24, ALNUM)}`;
      rows.push({ type: "user.message", data: { content: step.u, attachments: [] }, timestamp: iso(t.user) });
      rows.push({
        type: "assistant.message",
        data: { messageId: uuid(`${seed}:a${k}`), content: step.a, toolRequests: step.tool ? [{ toolCallId: callId, name: step.tool.name, arguments: step.tool.input, type: "function" }] : [] },
        timestamp: iso(t.reply),
      });
      if (step.tool?.output)
        rows.push({ type: "tool.execution_complete", data: { toolCallId: callId, success: (step.tool.exit ?? 0) === 0, result: { content: step.tool.output } }, timestamp: iso(t.reply + 2400) });
    });
    put(`.copilot/session-state/${sessionId}/events.jsonl`, jsonl(rows));
  };

  /** Factory's Droid: a session log per project folder, with a settings file beside it. */
  const factory = (seed: string, s: Session) => {
    const id = uuid(`factory:${seed}`);
    const at = times(s.start, s.steps);
    const dir = `.factory/sessions/-Users-me-src-${s.project}`;
    const model = "claude-sonnet-4-5-20250929";
    const rows: object[] = [{ type: "session_start", id, title: s.title, owner: "me", version: 2, cwd: cwdOf(s) }];
    s.steps.forEach((step, k) => {
      const t = at[k]!;
      const toolId = `toolu_${chars(`${seed}:${k}`, 24, ALNUM)}`;
      rows.push({ type: "message", id: uuid(`${seed}:u${k}`), timestamp: iso(t.user), message: { role: "user", content: [{ type: "text", text: step.u }] } });
      const content: object[] = [{ type: "text", text: step.a }];
      if (step.tool) content.push({ type: "tool_use", id: toolId, name: step.tool.name, input: step.tool.input });
      rows.push({ type: "message", id: uuid(`${seed}:a${k}`), timestamp: iso(t.reply), message: { role: "assistant", model, content } });
      if (step.tool?.output)
        rows.push({ type: "message", id: uuid(`${seed}:t${k}`), timestamp: iso(t.reply + 2600), message: { role: "user", content: [{ type: "tool_result", tool_use_id: toolId, content: step.tool.output }] } });
    });
    put(`${dir}/${id}.jsonl`, jsonl(rows));
    put(`${dir}/${id}.settings.json`, pretty({ model, reasoningEffort: "medium", autonomyMode: "auto-low" }));
  };

  /* ---------- infra ---------- */

  claudeCode("infra-leaked-keys", {
    project: "infra",
    start: "2026-10-14T11:05:20.000Z",
    steps: [
      {
        u: `The deploy job printed our AWS credentials in plain text. This is from the log of run 2291:\n\n+ export AWS_ACCESS_KEY_ID=${S.awsKeyId}\n+ export AWS_SECRET_ACCESS_KEY=${S.awsSecret}\n+ aws ecs update-service --cluster prod --service api --force-new-deployment\n\nHow did that get past the secret masking?`,
        a: "The deploy step starts with `set -x`, so bash prints every command after expanding its variables. GitHub masks a secret only when the exact value appears in the log, and this workflow builds both values from two secrets plus a prefix, so the expanded strings never match the registered ones and nothing is masked.",
        tool: { name: "Read", input: { file_path: ".github/workflows/deploy.yml" } },
      },
      {
        u: "Rotate it and make sure this can't happen again.",
        a: "Done. I deactivated the access key in IAM and deleted both repository secrets. The deploy job now gets short-lived credentials from GitHub's OIDC provider with `aws-actions/configure-aws-credentials` and `role-to-assume: arn:aws:iam::418297365021:role/github-deploy`, so there is no long-lived key left to leak. The role trusts only `repo:me/infra:ref:refs/heads/main`, and `set -x` is gone.",
        tool: { name: "Edit", input: { file_path: ".github/workflows/deploy.yml" } },
      },
      {
        u: "Do the logs of the old runs still show the key?",
        a: "They do. I deleted the logs of the 14 runs since `set -x` was added. The key is deactivated either way, and CloudTrail shows no calls with it from anywhere but our runners.",
        tool: { name: "Bash", input: { command: "gh run list --workflow deploy.yml --limit 30 --json databaseId,createdAt", description: "List recent deploy runs" } },
      },
    ],
  });

  gemini("a71d03fe", "infra-rollout", {
    project: "infra",
    start: "2026-10-21T08:55:03.000Z",
    steps: [
      {
        u: 'kubectl rollout status deployment/api is stuck at "1 out of 3 new replicas have been updated" and the events say: Readiness probe failed: HTTP probe failed with statuscode: 503',
        a: "The new pods spend about 90 seconds warming the pricing cache, and /readyz answers 503 until that finishes. The readiness probe stops after failureThreshold 3 × periodSeconds 10, and the deployment's progressDeadlineSeconds is 60, so the rollout times out before any new pod is ready.",
        think: ["Reading the pod logs", "The 503s come from the app itself, so the probe is reaching it; the question is what it is waiting for."],
        tool: {
          name: "run_shell_command",
          input: { command: "kubectl logs deploy/api --since=10m | grep readyz | tail -3", description: "Show recent readiness checks" },
          output: "GET /readyz 503 pricing cache warming (41%)\nGET /readyz 503 pricing cache warming (77%)\nGET /readyz 200 ready",
        },
      },
      {
        u: "Should I just raise the thresholds on the readiness probe?",
        a: "Add a startupProbe instead. With failureThreshold 30 and periodSeconds 5 the pod gets 150 seconds to warm up, and readiness and liveness checks start only after it passes. Keep the readiness probe tight, so a pod that loses its database still leaves the Service quickly, and raise progressDeadlineSeconds to 300.",
      },
      {
        u: "Won't the startupProbe slow down every rollout?",
        a: "No. It passes as soon as the cache is warm, so a pod that is ready after 20 seconds joins the Service after 20 seconds. The rollout with the fix took 2 minutes 40 seconds for all three replicas.",
      },
    ],
  });

  cline({
    project: "infra",
    start: "2026-10-29T22:15:40.000Z",
    title: "Postgres refuses connections after scaling the API",
    steps: [
      {
        u: "Since we scaled the API to 12 pods, Postgres rejects new connections: FATAL: sorry, too many clients already",
        a: "Each pod opens a pool of 20 connections, so 12 pods ask for 240, and the instance allows max_connections = 200, with 10 of those reserved for superusers.",
        tool: { name: "read_file", input: { path: "k8s/api/deployment.yaml" }, output: "        - name: DB_POOL_SIZE\n          value: \"20\"" },
      },
      {
        u: "Can't we just raise max_connections?",
        a: "Every Postgres connection is a backend process with its own memory, so 400 of them would cost about 4 GB at idle and slow everything down. Put PgBouncer in transaction pooling mode in front instead: pods connect to PgBouncer, which shares 40 server connections between them. One catch: session-level advisory locks don't survive transaction pooling, and the migration runner takes pg_advisory_lock, so migrations keep connecting to Postgres directly.",
        tool: { name: "replace_in_file", input: { path: "k8s/pgbouncer/values.yaml" } },
      },
      {
        u: "Why do migrations need that advisory lock at all?",
        a: "Every pod runs pending migrations when it starts. Without the lock, two pods starting together would both apply the same migration; with it, the second waits for the lock, then finds nothing left to apply.",
      },
      {
        u: "What pool size per pod now?",
        a: "10 is plenty behind PgBouncer: at last week's peak no pod had more than 6 connections in use. I set DB_POOL_SIZE to 10 and pointed DATABASE_HOST at the pgbouncer Service.",
      },
    ],
  });

  copilot("infra-oomkilled", {
    project: "infra",
    start: "2026-11-03T18:05:27.000Z",
    steps: [
      {
        u: "Since this morning's deploy the worker pods restart every few minutes. kubectl describe shows Last State: Terminated, Reason: OOMKilled, Exit Code: 137.",
        a: "The container's memory limit is 512Mi, but the new release starts Node with --max-old-space-size=1024, added for the PDF export. V8 doesn't know about the container limit, so the heap grows past 512Mi and the kernel kills the process.",
        tool: { name: "bash", input: { command: "kubectl top pod -l app=worker" }, output: "NAME                      CPU(cores)   MEMORY(bytes)\nworker-6f9c8d7b5-2xkqp    412m         508Mi\nworker-6f9c8d7b5-9rwtd    388m         497Mi" },
      },
      {
        u: "Which one should change, the limit or the flag?",
        a: "Both, in proportion: a 1Gi limit, a 768Mi request, and --max-old-space-size=768, so V8 collects garbage well before the cgroup limit and leaves room for buffers outside the heap. The restarts stopped after the rollout, and memory has held at about 640Mi for an hour.",
      },
      {
        u: "How do we catch this before production next time?",
        a: "The staging deploy now runs the 10-minute load test before promotion, and a pod restarting with OOMKilled during that window fails the pipeline. KubePodCrashLooping also alerts on staging now, not only in production.",
      },
    ],
  });

  codex("infra-slack-alerts", {
    project: "infra",
    start: "2026-11-16T19:55:12.000Z",
    steps: [
      {
        u: `Alertmanager stopped posting to #ops-alerts yesterday. The receiver config:\n\nslack_configs:\n  - channel: '#ops-alerts'\n    api_url: https://slack.com/api/chat.postMessage\n    http_config:\n      authorization:\n        credentials: ${S.slackToken}`,
        a: "Slack answers not_in_channel: the bot is no longer a member of #ops-alerts. The channel was recreated yesterday when it was renamed from #alerts, and integrations don't carry over to a new channel. Invite the bot with /invite @alertmanager and the alerts resume.",
        tool: {
          name: "shell",
          input: { command: "kubectl -n monitoring logs alertmanager-main-0 --since=24h | grep -m1 slack" },
          output: 'level=error component=dispatcher msg="Notify for alerts failed" num_alerts=3 err="ops-alerts/slack[0]: notify retry canceled due to unrecoverable error after 1 attempts: channel \\"#ops-alerts\\": not_in_channel"',
        },
      },
      {
        u: "How do we find out sooner next time it goes quiet?",
        a: "Two changes. The always-firing Watchdog alert now goes to a dead man's switch that pages if it hears nothing for 10 minutes, so a silent Alertmanager can't go unnoticed. And the bot token is out of that file: it's read from a Kubernetes secret through credentials_file. It was committed, so rotate it in the Slack app settings.",
      },
      {
        u: "Rotated. Can you check the new one works?",
        a: "Yes: a test alert reached #ops-alerts within a few seconds, and the Watchdog heartbeat is arriving at the dead man's switch every minute.",
        tool: { name: "shell", input: { command: "amtool alert add TestAlert severity=info --annotation=summary='rotation check' && sleep 30 && kubectl -n monitoring logs alertmanager-main-0 --since=1m | grep -c 'Notify success'" }, output: "1" },
      },
    ],
  });

  factory(formatSample.factory.seed, {
    project: formatSample.factory.project,
    start: "2026-11-17T14:35:50.000Z",
    title: "Expired certificate on staging",
    steps: [
      {
        u: "staging.example.dev serves an expired certificate. cert-manager should have renewed it a month ago.",
        a: "The renewal is stuck on its HTTP-01 challenge, which gets a 401: staging sits behind basic auth at the ingress, and the ACME server's request for /.well-known/acme-challenge/ is rejected like any other.",
        tool: { name: "Execute", input: { command: "kubectl describe certificate staging-tls -n web | tail -4" }, output: "  Type    Reason   Message\n  ----    ------   -------\n  Warning Failed   Order staging-tls-1-2481 failed: challenge for staging.example.dev: 401 Unauthorized" },
      },
      {
        u: "We need the basic auth on staging though.",
        a: "Then validate through DNS instead. I switched the ClusterIssuer to a DNS-01 solver for Route 53 with an IAM role limited to the staging zone, deleted the stuck order, and the new certificate was issued in 70 seconds. There is now an alert when any certificate has less than 14 days left.",
      },
    ],
  });

  opencode("infra-rds-replace", {
    project: "infra",
    start: "2026-11-25T15:05:33.000Z",
    title: "Plan wants to replace the orders database",
    steps: [
      {
        u: "terraform plan says the orders database will be destroyed and recreated. I only changed the backup window!",
        a: "The backup window isn't what forces it. The module upgrade in the same commit changed the default of storage_encrypted to true, and encryption can't be turned on for an existing RDS instance, so Terraform plans a replacement.",
        tool: {
          name: "bash",
          input: { command: "terraform plan -target=module.orders_db.aws_db_instance.this" },
          output: '  # module.orders_db.aws_db_instance.this must be replaced\n-/+ resource "aws_db_instance" "this" {\n      ~ backup_window     = "03:00-04:00" -> "06:00-07:00"\n      ~ storage_encrypted = false -> true # forces replacement',
        },
      },
      {
        u: "We can't lose that database. What do I do?",
        a: "Pin storage_encrypted = false in the module call, so the plan is only the backup window, and add lifecycle { prevent_destroy = true } to the instance so a plan like this fails instead. Encrypting it is its own migration: snapshot, copy the snapshot with encryption, restore from the copy, and cut over in a maintenance window.",
      },
      {
        u: "How long would that migration take?",
        a: "For the 380 GB orders database, the encrypted snapshot copy took about 50 minutes in the test account. With logical replication from the old instance to the restored one, the cutover itself is under a minute of read-only time.",
      },
    ],
  });

  /* ---------- billing-api ---------- */

  opencode("billing-cents", {
    project: "billing-api",
    start: "2026-10-16T10:30:45.000Z",
    title: "Invoice total one cent off",
    steps: [
      {
        u: "Invoice totals are sometimes one cent off from the sum of the line items printed on the PDF.",
        a: "The PDF rounds each line for display, but the total is computed from the unrounded floats. Three lines of 19.995 print as 20.00 each, 60.00 in all, while the stored total is 59.985, which rounds to 59.99.",
        tool: {
          name: "bash",
          input: { command: "rg -n 'toFixed|reduce' src/invoices" },
          output: "src/invoices/total.ts:14:  return lines.reduce((sum, l) => sum + l.qty * l.unitPrice, 0);\nsrc/invoices/pdf.ts:31:      amount.toFixed(2),",
        },
      },
      {
        u: "Should we round each line or round the total?",
        a: "Round each line, then add them up: an invoice has to add up as printed. Amounts are now integer cents from end to end. Each line is rounded once, half to even, and the total and the tax are integer sums of the lines. All 1,204 invoices in the fixtures now match their PDFs exactly.",
      },
      {
        u: "Do the invoices we already sent need fixing?",
        a: "Issued invoices can't change. 212 of them differ from their PDF by one cent; I listed them for finance, who decided to leave them, since every customer paid the amount printed.",
      },
    ],
  });

  codex("billing-idempotency", {
    project: "billing-api",
    start: "2026-10-22T14:12:09.000Z",
    steps: [
      {
        u: "Some customers get billed twice when the mobile app retries a payment after a timeout. How do we make retries safe?",
        a: "The charge endpoint creates a new PaymentIntent on every request, so a retry after a client-side timeout charges again even when the first request went through. Nothing ties the retry to the first attempt.",
        tool: { name: "shell", input: { command: "rg -n 'paymentIntents.create' src/" }, output: "src/payments/charge.ts:42:    const intent = await stripe.paymentIntents.create({ amount, currency, customer });" },
      },
      {
        u: "Add idempotency keys then.",
        a: "The app now sends an Idempotency-Key header, a UUID made once per checkout. The API stores the key with a hash of the request body and the response it sent, under a unique index. A retry with the same key and body gets the stored response; the same key with a different body gets a 422. The key also goes to Stripe as idempotencyKey, so even a crash between Stripe and our database can't create a second charge.",
        tool: { name: "shell", input: { command: "npm test -- payments" }, output: "Test Suites: 6 passed, 6 total\nTests:       48 passed, 48 total" },
      },
      {
        u: "How long do we keep the keys?",
        a: "24 hours, the same window Stripe uses for its own keys. A nightly job deletes older rows.",
      },
    ],
  });

  cline({
    project: "billing-api",
    start: "2026-11-06T11:48:21.000Z",
    title: "Stripe webhook signatures fail in production",
    steps: [
      {
        u: `Stripe webhooks fail in production with "No signatures found matching the expected signature for payload". They work locally with the Stripe CLI. Production env:\n\nSTRIPE_SECRET_KEY=${S.stripeKey}\nSTRIPE_WEBHOOK_SECRET=${S.stripeWebhook}`,
        a: "The webhook route is registered after app.use(express.json()), so by the time stripe.webhooks.constructEvent runs, the body has been parsed and serialized again. The signature covers the raw bytes, so any change in whitespace or key order breaks it. The Stripe CLI happens to send compact JSON that survives the round trip, which is why it works locally.",
        tool: { name: "read_file", input: { path: "src/server.ts" }, output: "app.use(express.json());\napp.post('/webhooks/stripe', stripeWebhook);" },
      },
      {
        u: "So what's the fix?",
        a: "Register the webhook route before the JSON parser, with express.raw({ type: 'application/json' }), and pass the Buffer to constructEvent. Separately: your message above contains the live secret key, so roll it in the Stripe dashboard and update the deployment's secret.",
        tool: { name: "replace_in_file", input: { path: "src/server.ts" } },
      },
      {
        u: "Is the webhook signing secret exposed too?",
        a: "It is in the same message, so roll it as well: create a new signing secret for the endpoint, deploy it, then expire the old one. Stripe accepts both for up to 24 hours, so no events are lost while you switch.",
      },
    ],
  });

  claudeCode("billing-webhook-timeouts", {
    project: "billing-api",
    start: "2026-12-05T09:30:14.000Z",
    steps: [
      {
        u: "Stripe shows our webhook endpoint timing out at peak, and when it retries we process the same event twice: two receipts, two ledger entries.",
        a: "The handler does all the work before it answers: it updates the subscription, posts to the ledger and sends the receipt email, up to 14 seconds at peak. Stripe gives up after 10 seconds and retries, and nothing records which events were already handled, so the retry runs everything again.",
        tool: { name: "Read", input: { file_path: "src/webhooks/stripe.ts" } },
      },
      {
        u: "Fix both problems.",
        a: "The handler now verifies the signature, inserts the event into stripe_events with event.id as the primary key, queues a job and answers 200 in about 40 ms. A repeated delivery hits the primary key and is acknowledged without a second job. The worker handles each event in one transaction and marks it done.",
        tool: { name: "Edit", input: { file_path: "src/webhooks/stripe.ts" } },
      },
      {
        u: "What about the duplicates from this week?",
        a: "37 events were processed twice since Monday. I reversed the duplicate ledger entries with correcting postings and checked the charges: nobody paid twice, they only got two receipts.",
        tool: { name: "Bash", input: { command: "psql billing -c \"select count(*) from ledger_entries group by stripe_event_id having count(*) > 1\"", description: "Count events posted twice" } },
      },
    ],
  });

  /* ---------- ledger ---------- */

  gemini("5b8e2c14", "ledger-reconciliation", {
    project: "ledger",
    start: "2026-10-27T09:40:18.000Z",
    steps: [
      {
        u: "The daily reconciliation against the bank statement is off by a few cents most days, and only on the EUR accounts.",
        a: "We convert each EUR posting to USD and round it to the cent, then add them up. The bank adds up the day in EUR and converts the total once. Rounding forty times instead of once can drift by up to half a cent per posting.",
        think: ["Rounding order", "Only converted accounts drift, so the difference is introduced by conversion, not by the postings themselves."],
      },
      {
        u: "Which one is right?",
        a: "For reconciliation, match the bank: add up in the original currency, convert once at the day's rate, round once. Keep the per-posting USD amounts for reporting, but reconcile on the currency totals, and store the rate used on each posting so any remaining difference can be explained line by line.",
      },
      {
        u: "Can you write the query for the per-currency totals?",
        a: "SELECT account_id, currency, SUM(amount_minor) AS total_minor FROM postings WHERE posted_on = $1 GROUP BY account_id, currency;\n\nThen convert each total once with that day's rate from fx_rates and compare it to the statement line in minor units. Last week's seven days all match to the cent this way.",
      },
    ],
  });

  amp("ledger-flaky-race", {
    project: "ledger",
    start: "2026-11-13T16:40:30.000Z",
    title: "TestPostingOrder flaky under -race",
    steps: [
      {
        u: "TestPostingOrder fails about once in twenty runs, only on CI where we use -race. Can you make it stop flaking?",
        a: "There's no data race. The test builds its expected postings from a map of accounts, and Go randomizes map iteration, so now and then the expected slice comes out in another order. -race changes the scheduling, which only makes the bad order show up more often.",
        tool: { name: "Bash", input: { cmd: "go test -race -count=200 -run TestPostingOrder ./posting/" }, output: "--- FAIL: TestPostingOrder (0.01s)\n    posting_test.go:58: postings[0].Account = acct-7, want acct-2\nFAIL\nFAIL\tledger/posting\t4.812s", exit: 1 },
      },
      {
        u: "Should the test sort, or the code?",
        a: "The code. The ledger promises postings in account order and only got that order by accident from a sorted insert upstream. PostBatch now sorts by account ID, then sequence, before it applies anything, and the test compares against a slice written out in order. 2,000 runs with -race pass.",
        tool: { name: "edit_file", input: { path: "posting/batch.go" } },
      },
      {
        u: "Are other tests relying on map order too?",
        a: "Two more: TestAccountSummary and TestExportCSV both build their expectations from maps. They sort now, and the whole suite passed 50 runs with -shuffle=on.",
        tool: { name: "Bash", input: { cmd: "go test -race -shuffle=on -count=50 ./..." }, output: "ok  \tledger/posting\t38.204s\nok  \tledger/report\t21.977s\nok  \tledger/transfer\t44.512s" },
      },
    ],
  });

  claudeCode("ledger-deadlock", {
    project: "ledger",
    start: "2026-11-26T13:20:41.000Z",
    steps: [
      {
        u: "Two transfers in opposite directions between the same two accounts hang forever. go test -race -run TestTransfers ends with: fatal error: all goroutines are asleep - deadlock!",
        a: "Transfer locks the source account, then the destination. A transfer from A to B holds A and waits for B, while one from B to A holds B and waits for A. Neither can go on: a lock-ordering deadlock.",
        tool: { name: "Bash", input: { command: "go test -race -run TestTransfers ./transfer/", description: "Reproduce the deadlock" } },
      },
      {
        u: "How do we fix it without one global lock?",
        a: "Take the two account locks in a fixed order, lowest account ID first, whichever way the money moves. Both goroutines then wait on the same first lock, so the cycle can't form. The database follows the same rule: SELECT ... FOR UPDATE on both rows with ORDER BY id.",
        tool: { name: "Edit", input: { file_path: "transfer/transfer.go" } },
      },
      {
        u: "Run it a lot to be sure.",
        a: "10,000 iterations with -race pass, with 64 goroutines making random transfers between 8 accounts.",
        tool: { name: "Bash", input: { command: "go test -race -count=10000 -run TestTransfers ./transfer/", description: "Stress the transfer test" } },
      },
    ],
  });

  pi("ledger-serialization", {
    project: "ledger",
    start: "2026-12-03T14:00:52.000Z",
    steps: [
      {
        u: "Posting in parallel fails with: ERROR: could not serialize access due to concurrent update (SQLSTATE 40001)",
        a: "The posting transactions run at SERIALIZABLE, and when two of them touch the same rows at once, Postgres aborts one. That's how the isolation level works: the application is expected to retry.",
        tool: { name: "bash", input: { command: "rg -n 'Isolation' internal/store" }, output: "internal/store/tx.go:23:\topts := &sql.TxOptions{Isolation: sql.LevelSerializable}" },
      },
      {
        u: "Retry how, without hammering the database?",
        a: "Wrap each posting transaction in a retry loop for SQLSTATE 40001 and 40P01: up to 5 attempts with jittered exponential backoff from 10 ms. Each attempt reruns the whole transaction, reads included. In the load test with 32 writers, 3% of transactions retry once and none fail.",
        think: ["Retry scope", "The reads must be inside the retried function too, or a retry would write values computed from a stale read."],
      },
      {
        u: "Wouldn't READ COMMITTED avoid the failures altogether?",
        a: "It would, and it would also let two transfers read the same balance and both pass the overdraft check. Keep SERIALIZABLE for postings: a retry now and then is much cheaper than a lost update in a ledger.",
      },
    ],
  });

  /* ---------- web-dashboard ---------- */

  cline({
    project: "web-dashboard",
    start: formatSample.cline.start,
    title: "Date picker shows the previous day in Sydney",
    steps: [
      {
        u: "Users in Sydney say the report date picker shows the day before the one they picked.",
        a: "The picker turns the chosen Date into a string with date.toISOString().slice(0, 10). For someone in Sydney, local midnight on 24 October is 13:00 UTC on the 23rd, so the stored value is the day before.",
        tool: { name: "read_file", input: { path: "src/components/DateRange.tsx" } },
      },
      {
        u: "How should we store it then?",
        a: "As a calendar date with no time zone. The picker now formats with date-fns format(date, 'yyyy-MM-dd') in local time and parses with parseISO, which reads a date-only string as local midnight. The API already treats report dates as calendar days. I added a test that runs under TZ=Australia/Sydney and TZ=America/Los_Angeles.",
        tool: { name: "execute_command", input: { command: "TZ=Australia/Sydney npm test -- DateRange", requires_approval: false }, output: "PASS src/components/DateRange.test.tsx\n  ✓ keeps the picked day (12 ms)" },
      },
    ],
  });

  claudeCode("web-logout-tabs", {
    project: "web-dashboard",
    start: "2026-10-30T12:20:16.000Z",
    steps: [
      {
        u: "If you log out in one tab, the other open tabs keep working until you reload them.",
        a: "Each tab keeps its access token in memory and only notices a logout when that token expires, up to 15 minutes later. Logging out clears the refresh token cookie, but the access tokens the other tabs hold are still valid.",
        tool: { name: "Read", input: { file_path: "src/auth/session.ts" } },
      },
      {
        u: "Make every tab log out at once.",
        a: "Logout now posts a message on a BroadcastChannel named auth. Every tab listens, drops its access token and goes to /login. For browsers without BroadcastChannel, tabs also watch a logout-at key in localStorage through the storage event. The server revokes the session too, so a tab that misses the message fails its next request instead of carrying on.",
        tool: { name: "Edit", input: { file_path: "src/auth/session.ts" } },
      },
      {
        u: "Does it work in Safari private windows?",
        a: "Yes. BroadcastChannel works in private windows, and so does the localStorage fallback. In Safari 18, Firefox 133 and Chrome 131, every open tab reaches the login page within 200 ms of the logout.",
      },
    ],
  });

  amp(formatSample.amp.seed, {
    project: formatSample.amp.project,
    start: "2026-11-09T13:00:25.000Z",
    title: "Slow first load of the dashboard",
    steps: [
      {
        u: "The dashboard takes about 6 seconds before you can click anything on a fresh load. It used to feel instant.",
        a: "The main bundle is 2.4 MB. Most of that came with last month's export feature: the PDF library (900 KB) and every Moment.js locale (330 KB) are imported at the top of App.tsx, so they download and parse before the first render.",
        tool: { name: "Bash", input: { cmd: "npx vite-bundle-visualizer --template list | head -4" }, output: "dist/assets/index.js   2.41 MB\n  pdf-lib               903 KB\n  moment/locale         331 KB\n  recharts              288 KB" },
      },
      {
        u: "Fix it without dropping the export.",
        a: "The export dialog and the PDF library now load with a dynamic import when someone opens the dialog, and Moment is replaced by date-fns with only the locales we ship. The main bundle is 610 KB, and time to interactive on a mid-range laptop went from 6.1 s to 1.4 s.",
      },
    ],
  });

  opencode("web-hydration", {
    project: "web-dashboard",
    start: "2026-11-23T11:30:58.000Z",
    title: "Hydration error on the usage page",
    steps: [
      {
        u: "Production error on the usage page only: Hydration failed because the initial UI does not match what was rendered on the server.",
        a: "The header formats its timestamp with toLocaleString(). The server renders it in UTC with en-US, the browser renders it again in the user's time zone and locale, the text differs, and React refuses to hydrate.",
        tool: { name: "bash", input: { command: "rg -n 'toLocale|Date.now' app/usage" }, output: "app/usage/Header.tsx:12:      Updated {new Date(updatedAt).toLocaleString()}" },
      },
      {
        u: "Fix it, but users should still see their local time.",
        a: "The server now renders the ISO timestamp in a <time> element, and a small LocalTime component formats it after mount, so the browser's first render matches the server's exactly. The error is gone in a test run with TZ=Asia/Tokyo and the ja-JP locale.",
      },
      {
        u: "Are there other pages that format dates on the server?",
        a: "Three: the invoice list, the audit log and the API keys page. They use the same LocalTime component now. The CSV exports keep formatting in UTC on the server, on purpose, so a file reads the same for everyone.",
      },
    ],
  });

  copilot(formatSample.copilot.seed, {
    project: formatSample.copilot.project,
    start: "2026-11-30T17:10:44.000Z",
    steps: [
      {
        u: "The Playwright test 'exports the report as CSV' fails in CI about once a day: Timeout 30000ms exceeded while waiting for event \"download\".",
        a: "The test clicks Export and only then starts waiting for the download event. When the file is generated quickly, the download begins before anything is listening, the event is missed, and the test waits until it times out.",
        tool: { name: "view", input: { path: "tests/export.spec.ts" } },
      },
      {
        u: "Fix it properly, without retries.",
        a: "Start waiting before the click: const download = page.waitForEvent('download'); then click Export CSV, then await download. I also replaced the fixed waitForTimeout(2000) before it with a check that the table has rows. 300 runs with --repeat-each pass.",
      },
    ],
  });

  cline({
    project: "web-dashboard",
    start: "2026-12-04T18:40:09.000Z",
    title: "Everyone logged out by refresh token reuse detection",
    steps: [
      {
        u: `This morning everyone in the office got logged out at the same moment. The auth server logs "refresh token reuse detected" for every session. Here is one of the rejected tokens from the log, in case it helps:\n\n${S.jwt}`,
        a: "Refresh tokens rotate: every refresh returns a new one and retires the old. With reuse detection on, presenting a retired token revokes the whole session. With several tabs open, all of them refresh at once when the laptop wakes, and every tab after the first presents a token that was just rotated.",
        tool: { name: "read_file", input: { path: "src/auth/refresh.ts" } },
      },
      {
        u: "So only one tab should refresh. How do the tabs agree which one?",
        a: "With a lock. The token refresh now runs inside navigator.locks.request('token-refresh'), so only one tab refreshes at a time; the others wait for the lock and then read the new token instead of refreshing again. Tabs share the result over a BroadcastChannel. With five tabs and a forced expiry, there is one refresh request and nobody is logged out.",
        tool: { name: "replace_in_file", input: { path: "src/auth/refresh.ts" } },
      },
      {
        u: "Do all our browsers have navigator.locks?",
        a: "Every browser we support does; Safari added it in 15.4. For anything older, the refresh falls back to a lock in localStorage that expires after 10 seconds, which is enough here because only the refresh itself needs to be serialized.",
      },
    ],
  });

  gemini("6c2f9e81", "web-release-tag", {
    project: "web-dashboard",
    start: "2026-12-05T15:10:37.000Z",
    steps: [
      {
        u: `The release job can't push the version tag any more: "remote: Permission to me/web-dashboard.git denied to release-bot." The step does:\n\ngit remote set-url origin https://x-access-token:${S.githubToken}@github.com/me/web-dashboard.git`,
        a: "That token is a fine-grained token that expired on 1 December, and over HTTPS git reports an expired token as permission denied. It's also in this chat now, so revoke it under Settings, Developer settings.",
      },
      {
        u: "Do we need a personal token for this at all?",
        a: "No. The workflow's own GITHUB_TOKEN can push tags once the job has permissions: contents: write. actions/checkout sets up the credentials, so the step is just git push origin v$VERSION. Nothing to rotate, and the token expires when the job ends.",
      },
      {
        u: "Will a tag pushed that way still start the deploy workflow?",
        a: "No: events caused by GITHUB_TOKEN don't trigger other workflows, which prevents loops. Have the release job call the deploy workflow directly with workflow_call after it pushes the tag.",
      },
    ],
  });

  /* ---------- mobile-app ---------- */

  copilot("mobile-gradle-lock", {
    project: "mobile-app",
    start: "2026-10-12T15:40:02.000Z",
    steps: [
      {
        u: "The Android release build on CI fails with: Timeout waiting to lock journal cache (/home/runner/.gradle/caches/journal-1). It is currently in use by another Gradle instance.",
        a: "Two Gradle daemons share the cache: the matrix starts assembleRelease and bundleRelease as separate steps in parallel. The cache restored from the previous run also contains stale lock files.",
        tool: { name: "view", input: { path: ".github/workflows/android.yml" } },
      },
      {
        u: "What's the fix?",
        a: "Run both tasks in one invocation, ./gradlew assembleRelease bundleRelease, so one daemon holds the lock, and let gradle/actions/setup-gradle manage the cache, since it removes lock files before saving. The build passed twice in a row, and the release job went from 14 to 9 minutes because the configuration phase now runs once.",
      },
      {
        u: "The Gradle cache is 2.8 GB now. Can it stop growing?",
        a: "setup-gradle can clean it: with cache-cleanup: on-success, files no build used are removed before the cache is saved. The next save was 1.1 GB, and restoring it takes 20 seconds instead of a minute.",
      },
    ],
  });

  factory("mobile-push", {
    project: "mobile-app",
    start: "2026-10-19T13:45:36.000Z",
    title: "Push notifications missing on Android 14",
    steps: [
      {
        u: "Push notifications stopped arriving on Android 14 phones. iOS and older Android versions are fine.",
        a: "Since Android 13, apps need the POST_NOTIFICATIONS runtime permission. The manifest declares it but the app never asks for it, and with targetSdk 34, new installs start with notifications switched off.",
        tool: { name: "Grep", input: { pattern: "POST_NOTIFICATIONS", path: "android/app/src/main" }, output: "android/app/src/main/AndroidManifest.xml:9:    <uses-permission android:name=\"android.permission.POST_NOTIFICATIONS\" />" },
      },
      {
        u: "But we do ask for permission during onboarding.",
        a: "Onboarding asks through requestPermissions(), and on Android that returns granted without calling PermissionsAndroid at all. I added the Android request. When it's granted, the app registers with FCM again and uploads the device token, because tokens issued while notifications were off were never sent to the backend.",
      },
      {
        u: "How many users are affected?",
        a: "61% of the Android 13 and 14 installs since the targetSdk change on 2 October never had notifications enabled. The update asks them once, on the next launch, after a screen that explains what the notifications are for.",
      },
    ],
  });

  pi("mobile-duplicate-posts", {
    project: "mobile-app",
    start: "2026-11-05T20:30:11.000Z",
    steps: [
      {
        u: "Some users end up with the same post published twice. It seems to happen on bad connections.",
        a: "The offline queue retries a post when the request times out, but a timeout doesn't mean the server never got it. On a slow connection the first request lands, the response is lost, and the retry creates a second post.",
        think: ["Timeouts are ambiguous", "A timed-out request may have succeeded; the client can't tell, so the server has to recognize the repeat."],
        tool: { name: "read", input: { path: "src/offline/queue.ts" } },
      },
      {
        u: "How do we dedupe without losing posts?",
        a: "Give each queued post a UUID when it's created on the phone and send it as clientId. The API treats a repeated clientId from the same user as the same post and returns the existing one, backed by a unique index on (user_id, client_id). The queue keeps retrying until it gets an answer, so nothing is lost and nothing is posted twice.",
      },
      {
        u: "What about the duplicates that are already published?",
        a: "A one-off script found 1,318 pairs with the same author and text posted less than a minute apart. It hides the later copy of each pair and moves its likes and comments to the original.",
        tool: { name: "bash", input: { command: "node scripts/find-duplicate-posts.js --window 60s --dry-run" }, output: "found 1318 duplicate pairs (window 60s)\nwould hide 1318 posts, move 2207 likes and 164 comments" },
      },
    ],
  });

  claudeCode("mobile-cold-start", {
    project: "mobile-app",
    start: "2026-11-11T10:10:55.000Z",
    steps: [
      {
        u: "The app takes four seconds to open on older Android phones. People stare at the splash screen.",
        a: "Cold start is 4.1 s on a Pixel 4a, and 2.3 s of that is JavaScript running before the first render: the whole bundle is evaluated up front, and analytics, the crash reporter and the feature-flag client all initialize synchronously in index.js.",
        tool: { name: "Bash", input: { command: "adb shell am start -W -n com.example.notes/.MainActivity | grep TotalTime", description: "Measure cold start time" } },
      },
      {
        u: "What can we cut?",
        a: "Three things: inline requires, so modules are evaluated the first time they're used; analytics and feature flags initialized after the first screen renders; and the crash reporter started from native code. Cold start on the same phone is now 1.6 s.",
        tool: { name: "Edit", input: { file_path: "metro.config.js" } },
      },
      {
        u: "And on iOS?",
        a: "The same changes take an iPhone 12 from 1.9 s to 1.1 s. I added the cold start time to the release checklist, measured on the Pixel 4a, with 2 s as the limit.",
      },
    ],
  });

  /* ---------- data-pipeline ---------- */

  claudeCode("pipeline-etl-oom", {
    project: "data-pipeline",
    start: "2026-10-09T09:14:07.000Z",
    steps: [
      {
        u: "The nightly events ETL got OOM-killed again at 02:14. It ran fine last month. What changed?",
        a: "Nothing in the code. The extract step reads the whole day with pd.read_sql and builds one DataFrame. October has 41M events a day, about three times September, and that frame needs roughly 19 GB on a 16 GB worker.",
        tool: { name: "Read", input: { file_path: "etl/extract_events.py" } },
      },
      {
        u: "Can we stream it instead of loading the whole day?",
        a: "Yes. The extract now reads through a server-side cursor in chunks of 200,000 rows and writes each chunk straight to a Parquet part file, so memory stays near 900 MB however big the day is. The transform runs per chunk, and the one step that needed the whole day, deduplication on event_id, moved into the warehouse load as a MERGE.",
        tool: { name: "Edit", input: { file_path: "etl/extract_events.py" } },
      },
      {
        u: "Run it against yesterday's partition to be sure.",
        a: "38.6M rows in 194 part files, peak memory 870 MB, 11 minutes end to end, and the row count matches the source.",
        tool: { name: "Bash", input: { command: "python -m etl.run --day 2026-10-08 --profile-memory", description: "Run the ETL on one day with memory profiling" } },
      },
    ],
  });

  cline({
    project: "data-pipeline",
    start: "2026-10-15T16:20:28.000Z",
    title: "Move hardcoded credentials out of the DAGs",
    steps: [
      {
        u: `The events_to_warehouse DAG has credentials hardcoded at the top:\n\nS3_KEY_ID = "${S.awsKeyId2}"\nWAREHOUSE_URL = "postgres://etl_loader:${S.dbPassword}@warehouse.internal:5432/events"\n\nMove them somewhere safe before we open-source the repo.`,
        a: "They're used in three DAGs. Each now uses an Airflow connection instead, aws_events and warehouse, read through S3Hook and PostgresHook, so the DAG files hold only connection IDs. In production the connections come from the AWS Secrets Manager backend set in airflow.cfg.",
        tool: { name: "search_files", input: { path: "dags", regex: "S3_KEY_ID|WAREHOUSE_URL" }, output: "dags/events_to_warehouse.py\ndags/sessions_rollup.py\ndags/refunds_export.py" },
      },
      {
        u: "The values are still in the git history, right?",
        a: "Yes, so taking them out of the current files isn't enough. Rotate both first: deactivate the access key and change the loader's database password. Then rewrite the history with git filter-repo --replace-text, using a file that lists the two values, and force-push before the repository goes public.",
      },
      {
        u: "Can CI keep this from happening again?",
        a: "gitleaks now runs as a pre-commit hook and as a required check on pull requests. It recognizes access keys, database URLs with passwords and private keys, and it fails the check instead of only warning.",
        tool: { name: "execute_command", input: { command: "gitleaks detect --source . --no-banner", requires_approval: false }, output: "no leaks found" },
      },
    ],
  });

  amp("pipeline-warehouse-scan", {
    project: "data-pipeline",
    start: "2026-10-26T10:02:50.000Z",
    title: "Retention query reads the whole table",
    steps: [
      {
        u: "The weekly retention query scans 2.1 TB and takes 40 minutes. The events table is partitioned by day, so why isn't it pruning?",
        a: "The filter is WHERE DATE(event_ts AT TIME ZONE 'America/New_York') >= '2026-09-01'. The table is partitioned on event_date, the UTC date, and a function over a different column hides the range from the planner, so it reads every partition.",
        tool: { name: "Read", input: { path: "queries/retention.sql" } },
      },
      {
        u: "The report has to be in Eastern time though.",
        a: "Keep the Eastern-time filter for correctness and add a filter on the partition column that's one day wider, event_date >= '2026-08-31'. The planner prunes on that one, and the exact filter trims the edges. The query now scans 96 GB and finishes in 2 minutes 10 seconds, with the same results.",
      },
      {
        u: "Do other queries have the same problem?",
        a: "Seven more wrap event_ts in a function in their WHERE clause. Five of them read events and now have the same partition filter; the other two query the small sessions table, where pruning makes no difference.",
        tool: { name: "Grep", input: { pattern: "WHERE.*\\(event_ts", path: "queries" } },
      },
    ],
  });

  codex("pipeline-backfill", {
    project: "data-pipeline",
    start: "2026-11-02T07:50:31.000Z",
    steps: [
      {
        u: "I cleared one failed task for 2026-10-28 in the daily_revenue DAG and Airflow started rerunning the entire month.",
        a: "The DAG has depends_on_past=True and catchup on, and the clear included future runs, so every run after the 28th was queued again. Each run also rewrites the month-to-date table, so every rerun recomputes from the 1st.",
        tool: { name: "shell", input: { command: "airflow dags details daily_revenue | grep -E 'catchup|depends_on_past|start_date'" }, output: "catchup               True\ndepends_on_past       True\nstart_date            2026-10-01T00:00:00+00:00" },
      },
      {
        u: "We just want to be able to fix one day.",
        a: "The task now writes a single day's partition with INSERT OVERWRITE ... PARTITION (ds = '{{ ds }}'), so a run only touches its own day, and depends_on_past is off since days no longer depend on each other. To redo one day: airflow tasks clear daily_revenue -s 2026-10-28 -e 2026-10-28 --yes, without the future flag.",
      },
      {
        u: "Go ahead and rerun the 28th.",
        a: "Done. The run for the 28th finished in 4 minutes and the partition now has 18,342 rows, matching the orders table for that day. No other day was touched.",
        tool: { name: "shell", input: { command: "airflow tasks clear daily_revenue -s 2026-10-28 -e 2026-10-28 --yes && airflow dags state daily_revenue 2026-10-28" }, output: "Cleared 3 task instances\nsuccess" },
      },
    ],
  });

  gemini("c0f4a9d2", "pipeline-late-events", {
    project: "data-pipeline",
    start: "2026-11-14T09:25:13.000Z",
    steps: [
      {
        u: "The hourly aggregates are missing some mobile events. The raw table has them; the aggregates don't.",
        a: "The missing events arrive late: phones that were offline upload them hours afterwards. The streaming job uses a 10-minute watermark, so anything later is dropped from its hourly window instead of being added to it.",
        tool: {
          name: "run_shell_command",
          input: { command: "bq query --nouse_legacy_sql < sql/late_arrivals.sql", description: "Measure how late events arrive" },
          output: "lateness      share\n< 10 min      97.2%\n10 min - 6 h   2.5%\n> 6 h          0.3%",
        },
      },
      {
        u: "Can we wait longer without delaying the dashboard?",
        a: "Yes. Keep emitting each hour after 10 minutes, but accept late data for 6 hours and upsert the affected hours in the sink. That covers 99.7% of events. A nightly batch recomputes the previous day from the raw table, so the last 0.3% are in by morning.",
      },
      {
        u: "How will we notice if events start arriving even later?",
        a: "The job now exports a histogram of how late events arrive. An alert fires when more than 1% of a day's events arrive after the 6-hour limit, which would mean the hourly numbers stay wrong until the nightly batch.",
      },
    ],
  });

  copilot("pipeline-airflow-queued", {
    project: "data-pipeline",
    start: "2026-11-19T08:45:22.000Z",
    steps: [
      {
        u: "DAG runs sit in queued for hours. The scheduler is up and the workers are idle.",
        a: "All 128 slots of default_pool are taken by ExternalTaskSensors waiting for the partner export, which is late this week. In poke mode a sensor holds its slot for as long as it waits, so nothing else can start.",
        tool: { name: "bash", input: { command: "airflow pools list" }, output: "pool         | slots | running | queued\n=============+=======+=========+=======\ndefault_pool | 128   | 128     | 311" },
      },
      {
        u: "How do we stop sensors from starving everything else?",
        a: "Set the sensors to mode='reschedule', so they give up their slot between checks, and put them in their own pool of 16 slots. They also time out after 6 hours now, so a missing export fails where people can see it instead of waiting forever. The queued runs started within a minute.",
      },
      {
        u: "Which other DAGs have sensors in poke mode?",
        a: "Eleven sensors in six DAGs. All of them use reschedule mode and the sensors pool now, and a DAG test fails if a new sensor is added in poke mode with a poke interval over a minute.",
        tool: { name: "bash", input: { command: "rg -l 'Sensor\\(' dags | xargs rg -c \"mode='poke'|poke_interval\"" }, output: "dags/partner_export.py:3\ndags/daily_revenue.py:2\ndags/refunds_export.py:2\ndags/sessions_rollup.py:2\ndags/events_to_warehouse.py:1\ndags/ads_spend.py:1" },
      },
    ],
  });

  opencode("pipeline-parquet", {
    project: "data-pipeline",
    start: "2026-11-28T10:45:06.000Z",
    title: "Loader fails on a new Parquet column",
    steps: [
      {
        u: "The loader has failed since last night: Parquet schema mismatch, column 'discount_code' not found in table events.",
        a: "The upstream service added discount_code to the events it writes, and the loader maps Parquet columns to table columns by position, so the new column shifted everything after it.",
        tool: { name: "bash", input: { command: "parquet-tools schema s3://events-raw/2026/11/27/part-0001.parquet | grep -n discount" }, output: "14:  optional binary discount_code (STRING);" },
      },
      {
        u: "How do we handle new columns without breaking every time?",
        a: "Map columns by name and treat the table's schema as the contract: unknown columns are skipped and listed in a daily report of what upstream added, and missing ones load as NULL. Adding discount_code to the table is now a one-line migration we choose to make. I reloaded last night's files: 4.2M rows.",
      },
      {
        u: "Can upstream warn us before they change the schema?",
        a: "They now publish the event schema to the registry, and their CI compares each change with the previous version. Additions pass with a notice to our channel; removals and type changes need a sign-off from us.",
      },
    ],
  });

  factory("pipeline-duplicates", {
    project: "data-pipeline",
    start: "2026-12-01T08:20:47.000Z",
    title: "Duplicate rows after a retried load",
    steps: [
      {
        u: "After yesterday's retry of the load job, the warehouse has duplicate rows for about 40,000 events.",
        a: "The load appends each batch with INSERT. The first attempt committed two of its five batches before it failed, and the retry loaded all five again, so those two batches are in the table twice.",
        tool: { name: "Grep", input: { pattern: "INSERT INTO events", path: "loader" }, output: "loader/load.py:88:        cur.execute(\"INSERT INTO events SELECT * FROM staging_batch\")" },
      },
      {
        u: "Clean it up and make retries safe.",
        a: "The load now fills a staging table and runs MERGE INTO events USING staging ON event_id, inserting only rows that aren't there yet, so rerunning a load changes nothing that already landed. For the existing duplicates I kept the earliest copy of each event_id: 40,112 rows removed, and the daily counts match the source again.",
        tool: { name: "Execute", input: { command: "python -m loader.dedupe --day 2026-11-30 --keep earliest" }, output: "removed 40112 duplicate rows from events (2026-11-30)" },
      },
      {
        u: "Does the MERGE make the load slower?",
        a: "A little at first: a full day went from 6 to 8 minutes, because MERGE has to look up every event_id in the target. Clustering each day's partition on event_id brought it back to 6.",
      },
    ],
  });

  /* ---------- notes-sync ---------- */

  copilot("notes-renames", {
    project: "notes-sync",
    start: "2026-10-18T21:10:39.000Z",
    steps: [
      {
        u: "Renaming a note in Finder doesn't sync. The watcher logs a delete for the old name and nothing for the new one.",
        a: "On macOS, FSEvents reports a rename as two events for the same file, and they can arrive in separate batches. The watcher's 50 ms debounce window handles the first half and drops the second.",
        tool: { name: "view", input: { path: "src/watch/mod.rs" } },
      },
      {
        u: "How do we pair the two halves?",
        a: "The watcher now uses notify-debouncer-full, which tracks file IDs and joins the halves of a rename across batches into one Rename(from, to) event within 500 ms. A rename now updates the note's path in the index instead of deleting the note and losing its history.",
      },
      {
        u: "Is it the same on Linux and Windows?",
        a: "Not quite: inotify reports both halves at once with a shared cookie, and Windows sends the old and new names in one batch. The debouncer handles all three, and the rename test now runs on macOS, Linux and Windows in CI.",
      },
    ],
  });

  opencode("notes-import-memory", {
    project: "notes-sync",
    start: "2026-11-07T15:15:19.000Z",
    title: "Memory grows during a large import",
    steps: [
      {
        u: "Importing a 2 GB Evernote export, memory climbs past 6 GB and the app gets killed near the end.",
        a: "Almost all of it is the thumbnail cache: every imported note with an image adds a rendered thumbnail to a HashMap that never evicts anything, and this export has 31,000 images.",
        tool: { name: "bash", input: { command: "heaptrack --analyze heaptrack.notes-sync.81244.zst | head -3" }, output: "peak heap memory consumption: 6.12G\n  4.81G in notes_sync::render::thumbnail_cache::insert\n  0.62G in notes_sync::import::enex::parse_note" },
      },
      {
        u: "Why keep the thumbnails at all during an import?",
        a: "There's no reason to. The importer now bypasses the cache, since it never shows the thumbnails it renders, and the cache itself is an LRU capped at 256 MB. Peak memory for the same import is 410 MB.",
      },
      {
        u: "Did the import get slower without the cache?",
        a: "Faster, in fact: 3 minutes 50 seconds instead of 5 minutes 20, because it no longer renders 31,000 thumbnails nobody looks at. They are rendered the first time a note is opened.",
      },
    ],
  });

  amp("notes-merge", {
    project: "notes-sync",
    start: "2026-11-21T19:32:57.000Z",
    title: "Merge offline edits instead of conflicted copies",
    steps: [
      {
        u: "If I edit a note on my laptop and on my phone while offline, syncing creates a 'conflicted copy' note. Can sync merge them instead?",
        a: "Sync only compares whole-note timestamps: if both sides changed since the last sync, it keeps one version and saves the other as a conflicted copy. It knows that something changed, not what.",
        tool: { name: "Read", input: { path: "src/sync/merge.rs" } },
      },
      {
        u: "What would a real merge need?",
        a: "A three-way merge against the last synced version, which we already keep for undo: diff each side against that base and apply both when they touch different paragraphs. Only edits to the same paragraph still conflict, and then the conflict is marked inside the note rather than in a separate copy. On 500 recorded offline edit pairs, 94% now merge cleanly.",
      },
      {
        u: "What about the conflicted copies people already have?",
        a: "On first launch after the update, sync offers to merge each conflicted copy back into its original, using the original's history as the base. About 80% of existing copies merge without a conflict; the rest stay as they are.",
      },
    ],
  });
}
