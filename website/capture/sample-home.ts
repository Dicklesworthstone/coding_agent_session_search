/**
 * A sample HOME with coding-agent sessions written in each agent's real on-disk
 * format. The site's screenshots and terminal output come from the real cass
 * binary indexing this directory, so no one's private history is shown.
 * The conversations are written for the site; the formats are the agents' own.
 */
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

/** Sample files the format figure shows, by connector slug. */
export const sampleFiles: Record<string, string> = {
  claude_code: ".claude/projects/-Users-me-src-notes-sync/3f1c9a2e-7b41-4d2a-9c3e-5a8f0d1e2b47.jsonl",
  codex: ".codex/sessions/2026/11/30/rollout-2026-11-30T10-41-07-0193b6a2.jsonl",
  gemini: ".gemini/tmp/6c2f9e81/chats/session-2026-11-26T11-20.json",
  aider: ".aider.chat.history.md",
  pi_agent: ".pi/agent/sessions/--Users-me-src-notes-sync--/2026-11-18T08-30-00-000Z_c4d5e6f7-1a2b-4c3d-8e9f-0a1b2c3d4e5f.jsonl",
};

/** How many sessions writeSampleHome writes; the capture checks cass indexed exactly these. */
export const SAMPLE_SESSIONS = 17;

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

> /add src/auth/session.ts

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
}
