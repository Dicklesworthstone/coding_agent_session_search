/**
 * Invented sessions for the in-browser demos. They are written to look like the
 * excerpts cass shows from a real archive: a conversation title (often the
 * first prompt), one message from it, the project, and how long ago it was.
 */
export interface Doc {
  id: number;
  agent: string;
  title: string;
  text: string;
  role: "user" | "assistant" | "tool";
  workspace: string;
  /** Days before "now". */
  age: number;
  line: number;
}

type Row = [agent: string, workspace: string, age: number, role: Doc["role"], title: string, text: string];

const rows: Row[] = [
  ["claude_code", "~/src/billing-api", 3, "assistant", "Users get logged out every hour", "The access token expires after 60 minutes and two tabs call the refresh endpoint at once. The second refresh uses a rotated refresh token and the server revokes the session. I added a single-flight lock around the token refresh so concurrent requests wait for one renewal."],
  ["codex", "~/src/billing-api", 9, "assistant", "Rotate refresh tokens on every use", "Refresh token rotation is now enabled: each refresh returns a new pair and invalidates the old token. Reuse of an old refresh token revokes the whole family, which is what the OAuth security draft recommends."],
  ["cursor", "~/src/dashboard-web", 14, "assistant", "axios interceptor retries 401 forever", "The response interceptor retried every 401, including the 401 from the refresh call itself, so an expired refresh token looped. I skip the retry when the failing request is the token refresh and send the user to login instead."],
  ["gemini", "~/src/mobile-gateway", 22, "assistant", "JWT rejected right after login", "The tokens are rejected because the gateway clock runs 90 seconds behind the identity provider, so iat is in the future. Allowing 120 seconds of clock skew in the JWT verifier fixes the refresh and the first request."],
  ["aider", "~/src/billing-api", 41, "user", "Store the refresh token in a cookie", "Move the refresh token out of localStorage into an httpOnly, SameSite=strict cookie, keep the access token in memory, and make the refresh endpoint read the cookie."],
  ["codex", "~/src/ledger", 2, "assistant", "Flaky settlement test fails on CI", "test_settlement_window is flaky because it reads the wall clock and fails when CI crosses midnight UTC. I froze time with a fixed clock in the fixture, and the test passed 500 times in a row."],
  ["claude_code", "~/src/ledger", 6, "assistant", "Tests pass alone, fail together", "The flaky failures come from a session-scoped pytest fixture that keeps a database transaction open between tests. Changing the fixture scope to function and rolling back after each test made the suite order-independent."],
  ["cline", "~/src/dashboard-web", 11, "assistant", "Playwright test flaky on the export button", "The test clicked Export before the table finished loading. Replacing the fixed sleep with an expect on the row count removed the flake; it ran green 200 times with --repeat-each."],
  ["opencode", "~/src/edge-proxy", 18, "assistant", "Go tests flaky under load", "Running go test -race showed a data race on the shared rate-limit map. Guarding it with a mutex fixed the flaky TestBurstLimiter and the race detector is quiet now."],
  ["claude_code", "~/src/notes-sync", 1, "assistant", "database is locked during sync", "SQLite returns database is locked because the sync worker holds a write transaction while it waits on the network. I moved the HTTP call outside the transaction, enabled WAL mode and set busy_timeout to 5000 ms."],
  ["aider", "~/src/inventory", 27, "assistant", "sqlite3.OperationalError: database is locked", "Django's test runner and the background thread both write to the same SQLite file. Using a separate test database and closing connections in tearDown stops the database is locked error."],
  ["codex", "~/src/notes-sync", 35, "assistant", "Connection pool exhausts under WAL", "Each worker opened its own connection and never returned it to the pool. With a pool of four and WAL mode, readers no longer block the writer and the locked errors are gone."],
  ["pi_agent", "~/src/notes-sync", 58, "assistant", "Batch inserts are slow", "Wrapping the inserts in one transaction per 500 rows cut the import from 41 seconds to 1.9 seconds, and the database stays in WAL mode so readers keep working."],
  ["gemini", "~/infra/ansible", 8, "assistant", "ssh: Permission denied (publickey)", "The key file is readable by group, so ssh ignores it. chmod 600 ~/.ssh/id_ed25519 and chmod 700 ~/.ssh fix the permission denied error; ssh -v shows the key is offered now."],
  ["copilot_cli", "~/src/edge-proxy", 16, "assistant", "Container cannot write to the volume", "The container runs as uid 1000 but the mounted volume belongs to root, which is why the write gets permission denied. Setting user: \"1000:1000\" and chown on the host directory fixes it."],
  ["amp", "~/src/dashboard-web", 30, "assistant", "npm install -g fails with EACCES", "Global installs into /usr/local fail with permission denied. Pointing npm's prefix at ~/.npm-global and adding its bin directory to PATH avoids sudo entirely."],
  ["cursor", "~/src/dashboard-web", 4, "assistant", "Docker build ignores the cache", "COPY . . comes before npm ci, so any source change invalidates the dependency layer. Copying package.json and the lockfile first and running npm ci before the rest restores the docker build cache."],
  ["gemini", "~/src/mobile-gateway", 12, "assistant", "CORS preflight fails in production", "The OPTIONS preflight returns 404 because the router only registers GET and POST. Answering OPTIONS with the Access-Control-Allow-Origin and Allow-Headers values fixes the CORS error in Chrome and Safari."],
  ["codex", "~/src/inventory", 19, "assistant", "Alembic migration fails on prod data", "The migration adds a NOT NULL column without a default, which fails on existing rows. I split it into add nullable, backfill in batches of 10,000, then set NOT NULL."],
  ["claude_code", "~/src/billing-api", 24, "assistant", "Stripe returns 429 during the nightly job", "We hit the rate limit with 40 parallel requests. Retrying on 429 with exponential backoff and jitter, honoring the Retry-After header, and capping concurrency at 8 keeps the job under the limit."],
  ["cursor", "~/src/dashboard-web", 33, "assistant", "Memory grows on the live chart page", "The useEffect subscribes to the websocket but never unsubscribes, so each re-render adds a listener and the memory leak grows. Returning a cleanup function from the effect fixes it."],
  ["cline", "~/src/dashboard-web", 47, "tool", "TypeError: Cannot read properties of undefined (reading 'map')", "TypeError: Cannot read properties of undefined (reading 'map') at OrdersTable (OrdersTable.tsx:42). The orders prop is undefined until the first fetch resolves; default it to an empty array."],
  ["opencode", "~/src/edge-proxy", 52, "assistant", "Borrow checker rejects the cache update", "The cache returns a reference that outlives the mutable borrow. Cloning the key before the lookup and using the entry API removes the lifetime error without unsafe code."],
  ["amp", "~/src/marketing-site", 9, "assistant", "Hydration mismatch on the pricing page", "The server renders prices in UTC and the client in local time, so the hydration text differs. Formatting the date on the server and passing the string down removes the mismatch."],
  ["goose", "~/src/inventory", 21, "assistant", "Postgres deadlock in the reservation job", "Two workers lock the same rows in different orders. Sorting the item ids before SELECT ... FOR UPDATE makes every transaction lock in the same order, and the deadlock detector has not fired since."],
  ["qwen", "~/src/ledger", 13, "assistant", "Rebase conflict in the lockfile again", "For lockfile conflicts during a rebase, take either side and regenerate: git checkout --theirs pnpm-lock.yaml, then pnpm install, then git add. Hand-merging the lockfile produced a broken install last time."],
  ["gemini", "~/infra/k8s", 5, "assistant", "Pod stuck in CrashLoopBackOff", "kubectl logs --previous shows the app exits because DATABASE_URL is empty: the secret key is database-url but the deployment reads DATABASE_URL. Fixing the secretKeyRef ends the CrashLoopBackOff."],
  ["claude_code", "~/src/billing-api", 38, "assistant", "Stripe webhook signature verification fails", "The framework parses the JSON body before we verify it, and the signature is computed over the raw bytes. Reading the raw body for the webhook route makes the signature check pass."],
  ["codex", "~/src/ledger", 62, "assistant", "Daily totals are off by one hour twice a year", "The report groups by local date using a fixed UTC offset, so the DST change moves an hour of transactions into the wrong day. Converting with the IANA timezone database fixes the totals."],
  ["pi_agent", "~/src/notes-sync", 29, "assistant", "Search misses accented names", "Some notes store é as one code point and others as e plus a combining accent. Normalizing to NFC before indexing and before querying makes both spellings match."],
  ["aider", "~/src/inventory", 70, "assistant", "Presigned S3 links expire too early", "The presigned URL is signed with temporary credentials that expire after an hour, so a 7-day expiry is ignored. Signing with the role's long-lived credentials or shortening the link fixes it."],
  ["qwen", "~/src/ledger", 44, "tool", "RuntimeError: Event loop is closed", "RuntimeError: Event loop is closed. The aiohttp session outlived asyncio.run(). Closing the session inside the coroutine before the loop shuts down removes the warning."],
  ["cursor", "~/src/mobile-gateway", 26, "assistant", "GraphQL query makes 300 SQL calls", "Each order resolver loads its customer separately, the classic N+1 problem. A DataLoader that batches customer ids per request brings it down to two queries."],
  ["amp", "~/src/marketing-site", 55, "assistant", "Move the build from webpack to Vite", "The Vite build finishes in 6 seconds against 48 for webpack. Environment variables need the VITE_ prefix now, and the two require() calls in the analytics module had to become imports."],
  ["goose", "~/src/notes-sync", 37, "assistant", "Redis evicts session keys", "maxmemory-policy is allkeys-lru, so under memory pressure Redis evicts session keys along with cache entries. Moving sessions to a separate instance with noeviction keeps users logged in."],
  ["opencode", "~/src/edge-proxy", 3, "tool", "context deadline exceeded calling the auth service", "rpc error: code = DeadlineExceeded desc = context deadline exceeded. The upstream timeout is 2s but the handler passes a context with 500ms left; propagate the request deadline instead of a fixed one."],
  ["copilot_cli", "~/src/ledger", 10, "assistant", "CI cache never hits", "The cache key includes the run number, so every run writes a new cache and never reads one. Keying on the lockfile hash restores cache hits and cuts the install step from 3 minutes to 20 seconds."],
  ["cline", "~/src/marketing-site", 66, "assistant", "Tailwind classes missing in production", "Classes built from string concatenation are invisible to the content scanner. Writing the full class names, or adding them to the safelist, brings the styles back in the production build."],
  ["claude_code", "~/src/notes-sync", 15, "user", "Why did we pick WAL mode?", "Remind me why we turned on WAL for the sync database and whether busy_timeout is still needed now that the worker no longer holds a transaction across the network call."],
  ["codex", "~/src/billing-api", 48, "assistant", "Login fails after password reset", "The password reset revokes all sessions but leaves the refresh token cookie in place, so the next refresh fails and the app shows a blank page. Clearing the cookie on revoke sends the user to login."],
  ["gemini", "~/src/dashboard-web", 31, "assistant", "Retry the export when the token expires", "Long exports outlive the access token. The worker now refreshes the token when it receives a 401 mid-export and resumes from the last completed page instead of restarting."],
  ["cursor", "~/src/billing-api", 57, "assistant", "Rate limit the login endpoint", "Added a sliding-window rate limit of 5 attempts per minute per account and per IP, returning 429 with Retry-After. Successful logins reset the counter."],
  ["claude_code", "~/infra/k8s", 20, "assistant", "Liveness probe kills the pod during migrations", "The migration runs at startup and takes longer than the liveness probe's 30 seconds, so Kubernetes restarts the pod in a loop. A startupProbe with a longer budget lets the migration finish."],
  ["aider", "~/src/ledger", 84, "assistant", "Decimal rounding differs between reports", "One report rounds each line and the other rounds the total. Using Decimal with ROUND_HALF_EVEN on line items everywhere makes the two reports agree to the cent."],
  ["opencode", "~/src/notes-sync", 40, "assistant", "File watcher misses saves from vim", "vim writes a new file and renames it over the old one, so the watcher on the original inode never fires. Watching the directory and filtering by name catches the rename."],
  ["qwen", "~/src/mobile-gateway", 23, "assistant", "gRPC stream drops after 60 seconds", "The load balancer closes idle HTTP/2 connections after 60 seconds. Enabling keepalive pings every 30 seconds keeps the stream open."],
  ["copilot_cli", "~/infra/ansible", 32, "assistant", "Ansible run fails on the new hosts", "The new hosts use a different SSH user, and the inventory still says ubuntu. Setting ansible_user per group and accepting the host keys once fixed the unreachable errors."],
  ["pi_agent", "~/src/edge-proxy", 7, "assistant", "TLS handshake fails with the internal CA", "The container image has no copy of the internal CA, so the TLS handshake fails with unknown authority. Adding the CA bundle to the image and pointing SSL_CERT_FILE at it fixes the calls."],
];

export const corpus: Doc[] = rows.map(([agent, workspace, age, role, title, text], id) => ({
  id,
  agent,
  workspace,
  age,
  role,
  title,
  text,
  line: 40 + ((id * 97) % 900),
}));
