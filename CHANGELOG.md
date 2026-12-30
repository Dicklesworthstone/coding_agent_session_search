# Changelog

All notable changes to **cass** (coding-agent-session-search) are documented here.

Format: [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) with links to representative commits.
Versioning: [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Repository: <https://github.com/Dicklesworthstone/coding_agent_session_search>

> **Releases vs. tags**: Published GitHub Releases with downloadable binaries
> are tracked on the [Releases
> page](https://github.com/Dicklesworthstone/coding_agent_session_search/releases).
> Not every version below has release artifacts; entries without a GitHub
> Release are source tags only.

---

Scope window: this update covers the changes after the 2026-08-31 v0.7.1
binary release, through the 2026-09-10 v0.8.0, 2026-09-25 v0.9.0,
2026-10-01 v0.10.0, 2026-11-05 v0.11.0 and 2026-12-07 v0.12.0 binary
releases. Earlier version entries retain their existing scope.
Git commits, release metadata, and Beads supply
the evidence; [CHANGELOG_RESEARCH.md](CHANGELOG_RESEARCH.md) records coverage.

## Release Timeline

| Version | Date | Publication state |
|---------|------|-------------------|
| [v0.12.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.12.0) | 2026-12-07 | Linux x86_64/arm64, macOS arm64, Windows x86_64. Unicode lexical search (#586, needs `cass index --full`), OpenCode 2.4 assistant turns (#590), ZCode connector (#573), Hermes profiles (#588), active-session prefix indexing, incremental SSH mirrors (#574), `cass sessions --id` (#579), `--messages-only` export (#550), bounded `cass forget` memory (#565), JSON credential redaction (#551), analytics token-role fix |
| [v0.11.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.11.0) | 2026-11-05 | Linux x86_64/arm64, macOS arm64, Windows x86_64. Search keeps serving while a lexical rebuild runs, `cass timeline` memory fix (#521), credential-redacting exports, `cass index --watch` ingestion repairs (#538), background semantic catch-up (#458), FrankenSQLite 0.4.12 integrity fixes (#516), exclusions and re-inclusion (#537) |
| [v0.10.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.10.0) | 2026-10-01 | Leaked-page doctor repair, robot search/pack interpretation echoes, `CASS_RAW_MIRROR=0`, OpenCode 2.x and mid-turn Claude Code prompts indexed, giant-conversation slicing, WAL-only watch-once and forget-tombstone fixes |
| [v0.9.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.9.0) | 2026-09-25 | Published GitHub Release: Linux x86_64/arm64, macOS arm64, Windows x86_64. Sharded native ANN semantic search, bounded-admission daemon, responsive transcript pages, large-archive index and FTS repair fixes |
| [v0.8.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.8.0) | 2026-09-10 | Published GitHub Release: Linux x86_64/arm64, macOS arm64, Windows x86_64 |
| [v0.7.1](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.7.1) | 2026-08-31 | Published GitHub Release and binary baseline for the changes below |

## [Unreleased]

### Connectors

- **Craft Agents sessions are indexed (#571).** The new `craft_agent` connector
  reads the sessions of every workspace registered in
  `~/.craft-agent/config.json` (or `$CRAFT_CONFIG_DIR/config.json`), also
  workspaces outside that folder, and watch mode follows them. Hidden
  sessions, unsent drafts and sign-in requests are left out, and credentials
  are not read. A prompt typed while the agent works is indexed once Craft
  sends it, after the answer it waited for.
- **DeepSeek Harness sessions are indexed (#569).** The new `dsh` connector
  reads `~/.dsh/sessions` (or `$DSH_HOME/sessions`), plain or compressed, log
  formats 0 to 4. A session in use is read up to its last finished write, and
  one rewritten in a newer format stays one conversation. Context the harness
  injects is not stored as a prompt, and credentials and profiles are not read.
- **MiniMax Code sessions are indexed (#591).** The new `mcode` connector reads
  the v2 session transcripts under `~/.minimax` (or `$MINIMAX_DATA_DIR`, or the
  older `$MAVIS_DATA_DIR`), and watch mode follows them. Sessions that MiniMax
  Code hides are left out; watch mode picks up a session it shows later, even
  when only its catalog changed. Raw model calls, snapshots and spilled tool
  output are not read, and the folder is never offered for remote sync. No
  other reader indexes a transcript inside it, even under a broad source.
- **Bonsai sessions are indexed (#549).** The new `bonsai` connector reads the
  Bonsai desktop app's per-session databases under
  `Bonsai/config/agent/sessions` in the platform configuration folder
  (`~/Library/Application Support` on macOS). They are Pi durable SQLite
  stores, and Pi durable stores at schema versions 2 and 3 are now read too,
  where only version 1 was before. Titles follow renames. A store in a newer
  format is reported as unsupported instead of being counted as empty. The
  databases are never raw-mirrored, and older Bonsai `.jsonl` files that have
  no migrated database are not read.
- **Windsurf Cascade sessions are indexed.** The new `windsurf` connector reads
  the plaintext hook transcripts Cascade saves in `~/.windsurf/transcripts`, one
  conversation per trajectory, with prompts, planner replies, command output,
  file actions and MCP tool calls. A conversation saved with **Download
  Trajectory** is indexed when its `.md` file is named in a local source. A
  remote source copies only the transcript folder, never the rest of
  `~/.windsurf`. Cascade's encrypted trajectory database is not read.
- **A source that names a single file no longer fails indexing through the
  Shelley reader.** Every file a source in `sources.toml` names was offered to
  every connector, and the Shelley reader treats a named file as its database,
  so a file that is not a database (such as a saved Cascade conversation) made
  `cass index` exit with code 9. Shelley is now offered a named file only when
  it begins with the SQLite header, so a named database it cannot read is
  still reported.
- **Alma chats are indexed (#572).** The new `alma` connector reads the Alma
  desktop app's `chat_threads.db` (on macOS in
  `~/Library/Application Support/alma`; elsewhere, add the folder that holds
  it to the `paths` of a local source in `sources.toml`), and watch mode
  follows it. Incognito threads are left out, and so are scheduled threads
  and scheduled deliveries unless `CASS_ALMA_INCLUDE_CRON=1`. Attachments are
  indexed by name. The database
  also holds provider credentials, so it is never raw-mirrored or offered for
  remote sync, under any provider, and no other reader indexes a file in
  Alma's folder.
- **Apache Maka sessions are indexed (#570).** The new `maka` connector reads
  each workspace's `runtime.sqlite` under `Maka/workspaces` in the platform's
  configuration folder, and watch mode follows them, also workspaces added
  later. Prompts, reasoning, replies, tool calls and their results are
  indexed in order, chunked records are checked against their digests, and
  deleted sessions are left out. Two workspaces whose sessions share an id
  stay two conversations. A workspace database also holds capability
  grants, so it is never raw-mirrored or offered for remote sync, under any
  provider, and no other reader indexes a file in Maka's folder.
- **An active Hermes profile no longer rereads its whole history (#618).** A
  Hermes `state.db` that changed since the last run was parsed in full, however
  little had changed. CASS now records a digest for each session in the store
  and parses only the sessions that are new or changed; a store where no
  session changed is just recorded again. A session deleted from Hermes stays
  in the archive. An explicit `cass index --full`, `--force-rebuild`, and a
  store whose schema lacks `transcript_revision` still read everything.
- **Including a purged agent again restores its history (#618).** Purging an
  agent's archived sessions left its sources marked as read, so after the agent
  was included again, sources that had not changed since were skipped.
- **An interrupted first index run can be continued (#620).** When a first
  `cass index --full` was killed or crashed, cass recommended `--full` again,
  which starts over. A plain `cass index` keeps the sessions already stored, but
  on an archive over 1 GiB it put off the missing search index and failed. It now
  rebuilds a missing index at any size, and cass recommends and starts that run.
- **Two readers of one session file no longer block each other.** All readers
  look into a folder from `sources.toml` and into synced remote folders at the
  same time. Each checked for a writer by locking the file, so two of them could
  take each other for one. The run then exited 9, or left the session for the
  next run.
- **Copies of a Pi or OMP session in two project folders both stay searchable
  (#592).** A copy that went its own way was refused on every run, which then
  exited 9. It is now a conversation of its own. A renamed project folder or an
  exact copy still belongs to the original conversation.
- **A Pi or OMP session without a message no longer fails the run (#563).** A
  file that held only a session header, such as one left by a subagent stopped
  before its first message, made `cass index` exit 9 while it was recent or
  still open. It is now passed over until it has a message.

- **Aider prompts are stored as the user and Aider's own output as system
  messages (k05sp).** The reader had Aider's markers reversed: it stored the
  `>` lines Aider writes for its launch banner, file additions, applied edits
  and token counts as user messages, and folded the `####` lines that hold
  your prompts into assistant text, so filtering or searching your own Aider
  prompts found the banner. franken-agent-detection 7a73a3a reads `#### ` as
  the user, `> ` as system, the text after them as the reply, and each
  `# aider chat started at` header as a new run. An Aider history archived by
  an earlier version is re-segmented on its next scan: its messages are
  replaced instead of merged, their usage rollups and token daily stats are
  subtracted exactly, daily stats are rebuilt from the archive before the
  next index run plans its work, and the lexical index is rebuilt from the
  archive so the replaced rows stop matching. A history that only grew since
  its last scan is merged as before: new messages are appended, and a block
  Aider was still writing keeps its archived text. The connector scan
  contract `aider` `chat-markers-v2` rescans idle histories once.

### Scheduled indexing

- **`cass index --watch` makes new messages searchable sooner.** The watcher
  waited at least 30 seconds between scans, even when a scan took a fraction of
  a second, so a message in an active session was often searchable only after
  half a minute. By default it now waits 20 times as long as the last scan
  took, at least 3 and at most 30 seconds. Scans that take 1.5 seconds or more
  run as often as before. `--watch-interval <seconds>` still sets a fixed wait.
  `--watch-interval 0`, which used to mean one second, now selects this default.
  With `--verbose`, the log shows what each scan took and the pause after it.
- **Transcripts are not hashed again and again (#555, #557).** Since v0.12.0,
  `cass index` hashed each unchanged Codex, Claude Code, Pi and OMP transcript
  in full on every run, and read a new or changed one 15 times. A hash now
  stands while the file's size, inode and timestamps do, if the file had been
  still for two seconds when it was made. A run with nothing to index reads no
  such transcript, and a new or changed one is read three or four times. A
  transcript that is being written is still hashed at every step.
- **A first or large index run no longer searches all running programs for
  every session (#600).** Since v0.12.0 `cass index` looked through the open
  files of every running program about four times for each Codex, Claude Code,
  Pi and OMP session it read, to see whether something was still writing to it.
  One look now serves all sessions for five seconds. In a test with 387 running
  programs, six sessions needed 25 looks with v0.12.0 and two now. A first index
  of 2,000 messages in 20 sessions took 10.7 seconds with v0.12.0 and takes 3.4
  now; v0.11.0 took 3.3. The usage totals of OpenCode sessions are also counted
  once for each batch of changes, no longer once for each changed message.
- **A run that finds nothing new no longer reads the whole archive again.**
  Since v0.12.0 every `cass index` read all archived messages at the end, to
  certify the search index, because its own bookkeeping had changed the archive.
  Such a run now leaves the archive untouched and writes its times to a small
  file beside it, `agent_search.db.cass-idle-run.json`. An archive over the
  1 GiB audit limit then also stays certified instead of turning `unverified`.
  A run that adds messages, or sees a session written in the last two minutes,
  still reads the archive.
- **`cass index --reconcile-sources` repairs sources that every run defers
  (#593).** After an upgrade, a transcript whose parsed messages differ from the
  archived ones is deferred with `reconciliation is required`, and each run
  exits 9. With `--full`, or `--watch-once <path>` for selected files, this flag
  replaces the archived messages of such a source with those of the current,
  complete file. `--dry-run` first shows how many archived messages would have
  no match. It also covers Codex rollouts compressed to `.jsonl.zst`, which
  stayed deferred until now. Nothing is replaced without the flag.
- **An omp session stays indexed after omp has removed old text from it
  (#593).** To save context, omp replaces old tool results with a placeholder
  and writes the session file again. Since v0.12.0 every `cass index` then
  refused the session and exited 9, and what was said afterwards was missing
  from the archive. The archived text now stays, and the session goes on. This
  also holds for `--reconcile-sources`, and for the long blocks that omp before
  19.5.0 removed from other messages.
- **Two omp sub-agent transcripts with one session id are both kept (#593).**
  omp can give the sub-agent transcripts of two parent sessions in one project
  folder the same id. cass stored only the one it read first, every run exited
  9, and `--reconcile-sources` dropped what had come from the other. A file in
  the same folder whose messages differ is now a conversation of its own.
- **A resumed Claude Code session is indexed again without a manual repair
  (#616).** Claude Code writes a new header into a session file when it resumes
  the session. Since v0.12.0 every `cass index` then refused the file and exited
  9, and its new messages were missing from search until `cass index --full
  --reconcile-sources` ran. A Codex, Claude Code, Pi or OMP transcript whose
  indexed part was rewritten is now read again, and accepted if every message
  indexed before is still there, unchanged and in the same place. A file in
  which one has changed is still refused, and still needs that command.
- **A stopped index write no longer blocks the runs after it.** When cass was
  killed or crashed at one point of writing the search index, it left a file
  that no later write could get past. For up to five minutes `cass index
  --watch-once` failed, a plain `cass index` failed once, and a running watcher
  found new messages but could not make them searchable. cass now moves that
  file aside when it opens the index for writing.
- **A crash while the search index is written no longer makes it look missing.**
  Each write replaces the index's manifest in two steps, and in between the
  complete index has only its old name. After a crash there, search failed,
  `cass status` said there was no index, and the next run rebuilt all of it. In
  v0.12.0 a plain `cass index` on an archive over 1 GiB exited 9 every time
  instead. The previous index now stays in use until the next run has brought it
  up to date. A `cass search --no-maintenance` next to a running watcher could
  also hit the moment between the two steps and exit 7.
- **The nightly job no longer parses every session again (#472).** Since
  v0.12.0 every `cass index --full` reread every source, including the
  nightly job's source census, so each night parsed the whole history. The
  census again reuses a source whose ingest receipt still matches, and its
  report still gives the archive's totals. An explicit `cass index --full`
  still rereads every source.
- **A background run that only finished the search index no longer counts as
  failed.** After an interrupted run, the next one completes the search index
  and leaves the sessions to the run after it. Automatic refresh took that for a
  crash and waited an hour or more; as the third in a row, it switched refresh
  off until someone ran `cass index`. One such run in a row is now accepted, and
  refresh that was switched off this way starts again by itself. An archive that
  keeps rebuilding without reading a session still stops.
- **A full raw mirror no longer makes every index run parse the refused
  sessions again (#542).** Since v0.12.0 a session whose raw copy the storage budget
  refused is tried again until its copy is stored. Each try read and parsed the
  whole session, even when the mirror was still full, so with thousands of
  refused sessions no incremental run was incremental. cass now remembers how
  much storage each refused copy needed and parses the session again only when
  that much fits, or when the session changes. Status and health still count
  it as refused. After the upgrade each refused session is parsed once more.
  A refused copy also no longer counts against the next session in the same
  run, which could be refused although its copy would have fitted.
- **The check after a small write no longer wakes every core for each session.**
  After an index run has stored something, cass compares the search index with
  the archive if that is under 1 GiB. Since v0.12.0 it handed each session to
  as many threads as the machine has cores to spare. It now uses at most 8: for
  150 sessions on 64 cores, the check took 0.35 s of CPU time instead of 3.1 s,
  and 0.18 s instead of 0.28 s to finish. It now also reads the next sessions
  while it checks the earlier ones, which made it another 20 to 38% faster.

### Raw mirror

- **Sessions that an agent rewrites on every save no longer fill the raw
  mirror.** Gemini CLI, Cline and others keep a session in one `.json` file,
  and Craft Agents changes the first line of its log on every save. The mirror
  stored such a file in full again after every change, below 8 MiB even
  uncompressed, and automatic retirement never removes these copies, so an
  active session could use up the mirror's budget. Captures from 64 KiB on are
  now cut where the content says so, compressed, and share every part that did
  not change. Unchanged files are not captured again, and existing captures
  stay as they are. cass 0.12.0 and older cannot read the new captures
  (`content_chunks_v1`).

### Semantic search

- **A semantic search no longer reads the whole archive.** v0.12.0 looked up the
  messages it had found with joins, and FrankenSQLite answers a join by loading
  all of its tables. Every semantic or hybrid search therefore took time and
  memory for each message in the archive, and more for a longer result list or
  with title search. cass now reads only the rows it needs and returns the same
  hits: with 160,000 messages, 100 results took 0.4 s instead of 11.6 s in a
  debug build. v0.11.0 was not affected.
- **Refreshing a few sessions no longer loads every vector (#525).** `cass index
  --semantic --watch-once <path>` read all vectors of the index into memory to
  write the new one, over 22 GiB for one session among 16.5 million vectors.
  When at most an eighth of the vectors change, cass now copies the index file,
  replaces only what changed, and compacts the copy. The published file is the
  same. While it is written, the disk needs room for two more copies of the
  index instead of one.

### Remote sources (SSH)

- **`cass sources setup` no longer adds a host it cannot sync.** A host whose
  detected agent paths were all outside a session directory (for example only
  `~/.claude`) was added with no paths: it synced nothing, and it kept its name
  from a later usable host that differs only in letter case. Setup now skips
  such a host, and prints every host it skipped with the reason.

### Storage (FrankenSQLite)

- **`cass doctor` no longer replaces a damaged archive with an empty one.**
  When the archive cannot be read, `cass doctor --fix` rebuilds a candidate
  from the raw mirror and `cass doctor repair` puts it in place. In v0.12.0 the
  rebuild stopped at the first Codex, Claude Code, Pi or OMP session, because
  the session's read receipt named a temporary copy instead of its source. The
  empty or incomplete candidate was still marked complete: an unreadable
  archive counts as holding nothing, so nothing seemed to be lost. Sessions
  are now rebuilt with the right receipt. A candidate whose rebuild failed is
  blocked, says why, and is never put in place, including one that v0.12.0 left
  behind; doctor tries again on its next run and keeps at most three failed
  ones. If a repair by v0.12.0 emptied your archive, the files it replaced are
  in the data directory, under `doctor/candidate-promotions/<id>/backup`.
- **A new archive can be created where cass set an old one aside.** The engine
  leaves an identity record beside a moved archive and refuses to create a
  database next to it, so after `cass doctor --fix` moved a corrupt archive, or
  a failed baseline seed was quarantined, every later open failed with "unable
  to open database file". cass now marks the path as deliberately replaced.
- **A missing archive is explained.** If the archive was moved or lost, cass
  still refuses to start an empty one in its place, and now says so, names the
  record it found, and says how to restore a backup or start over on purpose.
- **Repairs after `forget` and analytics rebuilds seek each page.** The engine
  seeks a parameterized rowid range only when nothing else is in the WHERE
  clause, so each 128-row page of these repairs scanned its table from the
  first row. The conversation and cutoff filters are now applied by cass.
  Finding each conversation's token rows, and counting the conversations in
  each matched file, read a whole index every time; both now seek.
- **A new message in a long session no longer costs a query per stored one.**
  Before cass adds to a Claude Code, Codex, Pi or OMP session, it checks that
  the stored messages still match the session file. Since v0.12.0 it looked
  each of them up separately. It now reads them in one pass, one at a time, and
  looks up only those that differ or are new.
- **An edited message no longer costs a new embedding of everything (#622).**
  After a single stored message had been replaced, or a conversation had moved
  to another workspace, `cass models backfill` embedded the whole archive again.
  It now keeps every vector whose message, text, agent, workspace, source and
  time are unchanged and embeds only the others.

### Security and redaction

- **A message with cut-off JSON is no longer blanked (#622).** v0.12.0 stored
  `[REDACTED]` in place of a whole message when it held JSON that does not
  parse, such as the first lines of a JSON file or shortened tool output, even
  if there was no credential in it. cass now hides the values of credential
  fields and recognized tokens in such text and keeps the rest. Where a damaged
  value ends is a guess, so it hides more rather than less. A credential whose
  field name was itself cut away can only be recognized if the cut is marked
  and the rest of the name can end a credential's name. A field that only shares
  such a name stays: an object or flag called `pin`, the `credentials` option of
  `fetch`, and a type such as `token: readonly string[]`.
- **Credentials in JSON that is shown rather than stored are hidden (#622).** In
  a file displayed with line numbers, search output, a diff or a part of a file,
  `"password": "..."` was not recognized as a field, so v0.12.0 stored the
  password readable unless its form gave it away.
- **Stored messages follow a changed redaction policy (#622).** A message
  stored under an older policy is compared with the same message in its session
  file. If everything it still shows is there, in the same order, it is
  replaced in place: hidden text comes back, and a credential the older policy
  missed is hidden. cass does this when it reads a session again, because the
  session changed or with `cass index --full`. Messages whose session file is
  gone stay as they are. Some builds before this release left a stray `]`
  behind a mark, as in `[REDACTED]]`. A session with such a message is no
  longer refused on every run, and neither is one whose message holds a mark in
  escaped quotes, which cass itself writes into JSON-encoded tool output.
- **Words behind a credential in Markdown code stay (#622).** In
  `` `"password": "..."` was not recognized ``, the words after the code were
  hidden along with the value.
- **A Python type annotation is not a credential (#622).** In
  `sender_token : Optional[str]` the name and the type were hidden and a `]`
  stayed behind (`[REDACTED]]`), in docstrings and in signatures. A value that
  is a generic type such as `Optional[...]`, `Dict[...]` or `list[...]` now
  stays. `password: Passw0rd[x]` is still hidden.
- **A credential behind an escaped line break keeps the escape (#622).** In
  JSON-encoded text a credential's name can follow an escape such as `\n`. The
  mark began on the escape's letter and left `\[REDACTED]`, which is no JSON
  escape. It now starts behind the escape when the rest still names a
  credential, and at the backslash when it does not, so the stored text stays
  valid JSON.
- **A document an earlier build stored on one line is replaced in place
  (#622).** A message holding a JSON document inside a JSON string, which an
  earlier build had written back without its line breaks, made cass refuse its
  session after a redaction policy change. Stored and current text are now
  also compared with escaped line breaks and tabs dropped, so an edit that only
  adds or removes those in such a message is not seen as a change.

### Installer

- **`install.sh` works when GitHub refuses API requests.** GitHub allows 60 API
  requests an hour per IP address. Once they were used up, the installer ended
  with exit code 1 and no message. It now reads the latest version from the
  release page, which that limit doesn't cover, and asks the API only if that
  fails. When no lookup works, it says so and names `--version`.

### Command line and robot output

- **An Antigravity session exports its messages (#624).** `cass export`,
  `cass export-html` and the TUI export read an Antigravity transcript as
  records without a role. Markdown, text and HTML then held a title and
  nothing else, and `--messages-only` kept no message. Prompts, replies and,
  with `--include-tools`, tool results are now written, with the session's
  start time. Antigravity's own system notices follow
  `--include-system-reminders`, also for a session exported from the archive,
  which used to show them always. Plain `--format json` still copies the
  source records.

- **`cass index` says when it read no session.** After an interrupted run, the
  next one may only finish the search index of that run and leave new and
  changed sessions to the run after it. It reported plain success, even for
  `--full`. The JSON report now has `"sources_scanned": false` and a `hint` to
  run the command again, the text output says so too, and an idempotency key no
  longer stores such a run.
- **`cass export` reports a bad destination as `file-create` again.** Since
  v0.12.0 every failure to write an export had the error kind `file-write`,
  including a missing or unwritable directory. `file-write` now means that the
  destination was opened and writing to it failed, as documented.
- **A held trace file no longer breaks robot errors.** When another cass
  process held the `--trace-file`, a robot command that failed printed
  `trace-file open error` ahead of its JSON error envelope. Trace failures of
  a robot command are now reported after it succeeds, as auto-correction notes
  already were; a failed command prints only its envelope.
- **A refused Claude Code, Pi or Oh My Pi session names its own tool.** These
  readers share Codex's check that a growing session file only appended to what
  was already indexed, and every refusal from it said "Codex", for example
  `Codex message projection changed before its published boundary`. It now
  names Claude Code, Pi Agent or Oh My Pi when the file is theirs.
- **A failed export prints only its error on stderr.** `cass export` and
  `cass export-html` printed the `note: export privacy: ...` line before
  writing the file, so when the write failed the note came before the JSON
  error envelope that robot callers parse. The note now follows the export.
- **Doctor says how to store a session file that outgrew its raw copy
  (#542).** `cass doctor --fix` keeps the shorter copy it has. Its warning now
  names the command that stores the current file beside it,
  `cass index --full`.
- **cass's own metadata no longer blocks a website export.** `cass pages
  --export-only --json` and config-driven exports refused every indexed archive,
  because their secret scan took cass's own checksums in the conversation
  metadata for credentials. A site no longer contains those notes. They also
  held each session's path, so `--path-mode hash` and `basename` did not hide
  it: all of it with the `personal` share profile, the part below the home
  folder with the others. A value that cass masked itself is no longer a finding
  either. The other rules are the same: long paths and random-looking IDs in the
  sessions can still be findings, to be allowed with `--secrets-allow` after a
  review.
- **Text that was masked at indexing is shown as it is stored.** cass checks
  archived text for credentials again before it shows it. That check masked
  `Authorization: [REDACTED]` a second time, so answer packs, and exports of a
  session whose source file is gone, showed `[REDACTED]]` without the label. A
  search result with such text also lost its title, and the search service
  refused to return the message; neither of those two was in a release.
- **A skipped content audit no longer makes a large archive unhealthy (#603).**
  An ordinary `cass index` does not compare the search index with an archive
  over 1 GiB, so `cass health` exited 1 after every such run although search
  was ready. `cass health`, `cass status` and `cass triage` now report
  `healthy: true` with a warning for as long as nothing else has written to the
  archive and the counts match. The index state stays `unverified`; the new
  field `content_audit_deferred` tells this case from the others.
- **`cass health` no longer exits 1 because a watcher runs.** In v0.12.0 it did
  so from the first change `cass index --watch` stored, and still after the
  watcher had stopped, although the new messages could be searched. A session
  written to in the last two minutes was even reported as pending work. The
  watcher's index is now healthy with the same warning. A failed scan, an
  interrupted publication or a change by another process still gives exit 1.
- **`cass introspect` describes every field these commands emit.** The cursor
  manifest's `freshness`, `partial`, `partial_reason` and `resolved`, and the
  memory block that `cass health` reports, were missing or had no type.

### Dependencies

- serde_json 1.0.157, serde 1.0.230 and pin-project-lite 0.2.19 replace
  versions that were yanked or have advisories. cass does not enable or use the
  affected serde_json features. The fuzz crate now builds against the same
  versions that cass ships.

## [v0.12.0] -- 2026-12-07

Changes on main after the v0.11.0 tag, through bc2ae912f (2026-12-06): 562
non-merge commits. 478 of them touch code, tests or documentation, 74 only
update the Beads ledger, and 10 only touch the new project website under
`website/` (one line under Documentation and website). Four early commits
(f2150c5b1, 40554d600, 68b204f65, 9662bba26) are the main-branch copies of
fixes v0.11.0 already shipped and are not repeated here. Many commits say
that their runtime tests had not run when they landed; Known open at release
gives the test evidence recorded at the release commit.

### Upgrade notes

- **The archive schema moves from 23 to 24** (d10b97b83). The migration adds
  an archive incarnation, a monotonic mutation sequence and per-conversation
  invalidation state, each written in the same transaction as the change it
  records. Semantic coverage certificates depend on them. These notes do not
  establish whether v0.11.0 can still open a migrated archive.
- **Rebuild the lexical index once with `cass index --full` (#586).** Lexical
  indexing now keeps Unicode words, and the new schema fingerprint rejects
  the older ASCII-only postings. The rebuild reads the canonical archive, not
  the original transcripts, and keeps the `v9-quill` directory and document
  identities. Until it runs, watch-once, conversation reconciliation and
  quarantine retry leave the old generation in place and name the rebuild
  command, instead of replacing it with an index of only the selected source
  (51658f061).
- **The first `cass index` re-reads every source once.** The source-ingest
  contract hashes the source tree and the dependency pins, and both changed.
  The OpenCode scan contract also moves to `session-part-v3` and the `omp`
  and `pi_agent` contracts to `nested-subagents-v1`, so those stores are
  revisited even when their files are unchanged (4191e0452, c2cb1a871).
- **Run `cass analytics rebuild` to record API token usage that was never
  counted** for Amp, Gemini, Qwen and other agents (see Analytics).
- **`CASS_SEMANTIC_MAX_BACKFILL_RSS_MB` defaults to 0 (no cap) and is
  enforced when set (#585).** v0.11.0 reported a default of 256 that no code
  read.
- **`--include-skills` no longer brings back injected system reminders or
  hook metadata.** Export takes `--include-system-reminders` for those, and a
  record that holds both needs both flags (25f76b600).

### Search and indexing correctness

- **A damaged index no longer answers "0 hits" for a full archive.** When the
  lexical `MANIFEST` was unreadable, `cass search` used the previous
  generation. After a rebuild from zero that one is empty, so the search
  succeeded and found nothing until the background refresh had repaired it.
  Search now applies the check `cass health` already had, and rebuilds first.
- **`CASS_PARALLEL_SEARCH` now controls the vector search.** The variable was
  documented and shown by `cass health`, but no search read it. `0` keeps every
  exact vector scan on one thread. `CASS_SIMD_DOT` and `CASS_F16_PRECONVERT`
  have nothing left to switch: health now reports what the search does and
  warns when one of them asks for something else.
- **Cyrillic and other Unicode words are searchable (#586).** The ASCII/CJK
  tokenizer discarded Cyrillic and split Greek, Arabic, Hebrew and accented
  Latin words into fragments. With the pinned Frankensearch Unicode backport
  (bc28e5e2), words stay whole, case matches through Unicode lowercasing
  (`сервер` finds `СЕРВЕР`), explicit prefixes such as `серв*` search the
  full term dictionary, quoted mixed-script queries stay exact, and the
  hyphen in `сервер-*` is kept (fc6baed45, 4eb5704b7, 10fe098d7). A
  quarantine retry now replays canonical rows that a failed lexical publish
  left out, instead of clearing quarantine while they were still missing from
  search (458b08333). Needs the rebuild in Upgrade notes. #586 is still open
  on GitHub.
- **Accented-letter queries and empty Boolean groups (#548).** Queries go
  through the same analyzer as the indexed text, NFC and NFD spellings no
  longer share a cache key, and an empty group no longer drops out of its
  expression: `NOT (backup AND ())` used to run as `NOT backup` and is now
  refused (966ed1fe6, fb5c14400, bdb7de87c, 08aa4f139). #548 is still open.
- **Tool-call hits survive multi-word queries in `cass serve` and
  `--fields snippet` (#564).** The noise filter judged a hit by its cut
  snippet. It now classifies the full text before fields are projected, and
  an index-only reader keeps a long tool call whose closing bracket fell
  outside the stored preview (c0de5f520, 78864d8c7). A follow-up keeps the
  `...` marker and `content_truncated` for `--max-content-length` (e137b4b74).
- **A successful index run reads as current.** Final metadata writes and WAL
  checkpointing moved the archive epoch after publication, so status and
  health could call a just-finished index unverified. Published documents
  are now certified against the settled archive, the startup writability
  probe runs in a rolled-back transaction instead of creating a new epoch,
  and freshness and cached counts are bound to the archive that was observed
  (bb3b6568e, 743c547cf, c5ad94ce9).
- **An interrupted lexical rebuild survives archive growth (#496).** A staged
  rebuild interrupted while the archive grew is audited against a bounded
  canonical snapshot and continued, adding missing documents and refusing
  changed or orphaned ones (9aa9065ff, c507db8bf). An interrupted
  `cass index --force-rebuild` continues its own candidate instead of
  starting over (88fc61051). #496 is still open.
- **Incremental runs no longer burn document IDs in proportion to CPU count
  (#556).** Quill ingestion uses one shard, so small batches stop stranding
  65,536-ID lease tails, and a fold Quill refuses as too large for its
  durable layout is split and retried (53a143d40, 62eeaf8aa). No index-size
  measurement is recorded; #556 is still open.
- **Search results:**
  - date browsing applies exact session-path filters before ordering and
    paging (12b1773a3);
  - filtered pages refill across uneven lexical shards (6cb42490c);
  - hybrid search keeps semantic matches beyond a partly published lexical
    generation (56b22237e);
  - `--source remote` keeps imported and host-derived sources that are no
    longer registered (a708ee73e);
  - SQLite fallback hits need a canonical message and conversation that
    still exist, so a retained FTS shadow cannot return deleted messages
    (d958bf7aa);
  - a Quill runtime that cannot start returns an error with resource-limit
    guidance instead of aborting the process (b411cedc0).
- **Indexing:**
  - a configured local source whose path covers a default root (for example
    `paths = ["~"]`) no longer indexes every session a second time under its
    own source ID (0304fda33);
  - targeted repair keeps remote history under its own source and origin
    host instead of re-deriving a local identity, and removes the exact local
    duplicates the old projection left (baccfa1b9, 48c5abae9);
  - stale `cass.origin` metadata no longer changes a source's registered
    kind (05d7ea831);
  - quarantine retry routes archived provider names such as `claude_code`
    and `openclaw/alice` to their registered reader (813b87eb7);
  - a raw capture refused by the storage budget, or interrupted by an I/O
    error, stays retryable on later runs (1df4f8bfb, 93b9ec56f, ced28bc57).
- **A torn JSONL line no longer drops the complete records after it (#553).**
  When a partial write is followed by complete records on the same physical
  line, the Pi/OMP, Codex and Claude Code readers and export recover those
  records in order, with their original line numbers. BOM-prefixed lines and
  Unicode-only blank lines are accepted the way the connectors accept them
  (ff0d2005c, 2ca69ec9e, 36d0c8548, 81d2da5f3, a53114954, d8c46196f,
  781dddc5f).
- **Exclusions and one failing source no longer force full rereads (#555).**
  With `CASS_EXCLUDE_PATHS` set, or one Codex source failing, every run
  re-read all other rollouts for diagnostics. Diagnostics now wait until a
  source is admitted, and a failed diagnostic read no longer marks a partly
  read source as fully indexed (372d6f448, 1c794da18).
- **Appends to large sessions and no-op runs do less work (#557, #558).** A
  changed source receipt is rejected before old prefixes are hashed, raw
  capture reuses unchanged stored chunks, and final validation reuses one
  strict index admission instead of reopening and hashing every live segment
  several times (913d5ad68, 4a57bc1a3, fe11412f2, d0c32f052). Both issues are
  still open.
- **The active-writer census no longer follows descriptors on network or
  FUSE mounts.** On Linux it takes a writer's device and inode from
  `/proc/<pid>/fdinfo` and mountinfo; on macOS it reads `lsof` device and
  inode fields under a 5-second deadline and a 16 MiB output cap. `fusectl`
  counts as a local filesystem. An identity the census cannot read is kept
  as an inspection gap and does not clear an earlier writer observation
  (30fa8cf5f, 298f51895, 6035299ea, bbd90536d, 1b28142d8, 8d11e5172). This
  addresses the census item in v0.11.0's Known open; bead 594o2 is still in
  progress.

### Live sessions, watch and background indexing

- **Active Codex, Claude Code and Pi/OMP sessions become searchable while
  their writer is still open.** cass indexes the newline-terminated prefix of
  a growing transcript, binds a receipt to those exact bytes and revalidates
  before completing the source, so an append, rewrite, truncation or
  replacement keeps the source retryable. A complete Codex rollout held open
  by an idle writer is admitted the same way (f9d7a0a80, 7d1f7f213,
  90e68ceac, 178499176, 74a4caf6c, 6029b4343). #559 and #563 are still open,
  and so is bead v6ysi on append-to-search latency.
- **An abandoned Codex rollout is indexed (#560).** A writer that crashed
  mid-record left an unfinished last line, and the rollout was withheld
  forever with exit 9. An inactive rollout now keeps its complete history,
  and its source bytes are not edited (d28d9674f, 298717c9a). A growing,
  unfinished, missing or malformed rollout is reported at that file instead
  of as a permissions error at the scan root (b871f75a1).
- **Watch-once replay debt clears on large archives (#578).** Clearing the
  debt replayed every message of every conversation, paying at least one
  Quill generation per conversation, and on a 3.5 GB `opencode.db` it never
  finished. Only missing or changed documents are replayed now, and a
  verified full scan acknowledges OpenCode debt. Status, health and triage
  list the pending roots in `pending.lexical_replay_roots` and recommend the
  command that clears them instead of a plain `cass index` (9ba930036,
  c21ba19ef, a21c77dfc, ff1826fb7).
- **`cass index --background` no longer exits 70 during semantic catch-up
  (#581).** Background semantic work was reported as lexical progress and
  matched the finalize-wedge check, so the stall watchdog aborted it at
  300 seconds (d5e06378c).
- **A stopped targeted `--watch-once` finishes its admitted batch** before it
  exits, so the last selected turn is searchable (2e7c0a7f0). This fixes the
  `gh515_targeted_watch_once_finishes_admitted_batch_after_stop` failure
  listed in v0.11.0's Known open; #515 itself is still open.
- **Other watch fixes:** a completed `--watch-once` certifies its lexical
  checkpoint when the audit budget allows (3005d65bf); a source that becomes
  locked between scans is deferred before its saved prefix is checked
  (d52c4ed72); a healthy source keeps its published receipt while another
  source holds root recovery open (d234b553d); oversized semantic catch-up is
  checkpointed before the model loads instead of failing the same way on
  every run (83fafd4c6).

### Connectors

- **Complete OpenCode 2.4 indexing (#590).** Read assistant text, reasoning
  and tool results from the ordered `session_part` table, retain structured
  tool calls (including calls without output and failed calls), and preserve
  message-level model/provider and API token usage. Stores that mix saved
  parts with inline continuations are handled. Earlier 2.x inline content
  remains supported. The next ordinary `cass index` revisits existing
  OpenCode history to recover previously omitted assistant turns, preserving
  canonical message IDs. Database/WAL changes refresh ongoing tool output and
  usage even when the parent session timestamp stays unchanged; failed reads
  remain retryable. Repeated indexing does not duplicate turns or token
  totals (e3455ac81, 4191e0452). #590 is still open on GitHub.
- **OpenCode watch and exclusions.** An explicit WAL watch path indexes a
  committed change even when the main file's contents and mtime are
  unchanged, live WAL commits are reconciled against the selected store, and
  a named local OpenCode source no longer imports the default database under
  a second source ID. Any `CASS_EXCLUDE_PATHS` value used to skip every
  OpenCode conversation, because the virtual session path under
  `opencode.db` failed the exclusion check with ENOTDIR; those sessions are
  indexed again and post-parse exclusions are counted in the diagnostics
  (4c9f500f3, 14a3a125e, 223a05d76, a03d25a37). #554 is still open.
- **ZCode CLI and Desktop are indexed (#573).** A new `zcode` connector reads
  `~/.zcode/cli/db/db.sqlite` (`ZCODE_SESSION_DB_PATH`, `ZCODE_SESSION_DB`
  and `ZCODE_STORAGE_DIR` override it), with token usage, `--agent zcode`,
  watch of the database and its WAL, SHM and journal, and export. The
  database also holds local settings, so it is never raw-mirrored or copied
  from remote hosts (710435869).
- **Hermes named profiles (#588).** Index the root store and immediate
  `profiles/<name>/state.db` stores into one archive, including profile-only
  homes, custom `HERMES_HOME` paths and linked or custom-named profile
  databases. Preserve profile attribution and separate equal native session
  IDs across stores. Explicit database and sidecar selections stay narrow;
  normal indexing includes older profile history and watch mode refreshes
  database/WAL changes (df800345c, d3e7ff85d). #588 is still open. `cass
  export` no longer sends Hermes `state.db` sessions to the OpenCode
  provider (#584, 2d76e194c).
- **Nested OMP and Pi sub-agents are indexed.** A sub-agent that launched its
  own sub-agents writes them one directory deeper, and those transcripts were
  never found. The franken-agent-detection pin bb07e086 walks any depth, and
  the scan-contract change in Upgrade notes rescans stores indexed before it
  (c2cb1a871, 3dd26deb9, 7421d5352; bead nhlyo).
- **Devin on Windows (#580, partial).** Default discovery selects
  `%APPDATA%\devin\cli\sessions.db` and falls back to the legacy location
  when it is absent (9b0aca2ff, c2cb1a871). The Windows CLI test has not run
  on a Windows host, and #580 is still open.
- **ChatGPT voice messages are kept (#552).** One reported export was missing
  6,487 of 10,839 messages because `audio_transcription` parts were dropped.
  Structured voice transcriptions are now indexed; re-importing an export
  refreshes an existing conversation in place, keeps native message IDs and
  history the new export omits, and accepts later model attribution
  (3274d6cda, 852edcfd7, 65fec8aa5, e5807c1c5).
- **Codex:** native web searches and page actions are indexed as tool calls
  with their queries, URLs and find-in-page patterns (b80f1cc49); tool output
  is no longer duplicated after a large session's raw extras are compacted
  (c6a0f6774).
- **Antigravity:** `--watch-once` on a `.system_generated/logs/transcript.jsonl`
  file indexes its conversation instead of reporting zero (#583, c42e53584).
- **OpenClaw explicit selections (#543).** A selected JSONL no longer widens
  to its sibling sessions, a WAL-only or since-checkpointed selection is
  reconciled, appends with provider timestamps older than the watch
  watermark are picked up, and native stores under mirror roots are polled
  (613868f84, f242b46c3, 6742fefe8, 066748cc9, 85b744bf5).
- **Freebuff and Continue:** an absolute `FREEBUFF_CONFIG_DIR` selects its
  projects directory (14297bbff); foreign JSON under an untyped root is no
  longer certified as Continue, and an excluded damaged Continue store no
  longer blocks the others (8fe0eb3c0, 01f40aabc).

### Remote sources (SSH)

- **SSH mirror indexing is incremental (#574).** An incremental `cass index`
  re-parsed every mirror root, about 4 minutes and 16 GB RSS with nothing
  new. Receipts are now kept per root and bound to parser, exclusion and
  Pi-family ownership settings, so changed roots parse only changed
  transcripts; explicit `sources reingest` still re-reads. Pi and OMP mirror
  sessions keep their remote origin (424822c00, 7e22cec92, ca26de1a3,
  72e8eb2b1).
- **Cline and Cursor stores inside mirror buckets are found (#576,
  747c3cfb6).**
- **Interrupted syncs and replaced archives.** A sync whose indexing failed
  left copied history unsearchable through later zero-transfer syncs; the
  pending index is now resumed. A completion receipt is bound to the
  receiving archive's identity, so a recreated or restored archive at the
  same path replays mirrored history (0886e42e4, ae382f90d, 23983777e).
- **Source commands follow the selected archive.** `cass --db <path>
  sources ...` keeps that database through sync, reingest, setup, status and
  purge, and `--data-dir` selects split mirror and asset storage (710d0db5a,
  6efa0d643).
- **Setup and sync:** Kimi, Clawdbot and Kiro CLI transcript directories are
  suggested, synced and indexed (3c4718640); automatic configuration selects
  session directories, and Continue, Factory and Vibe discovery stays within
  their transcript directories (42d719b0a, c62c1d3e2); a selected mirror is
  kept until its replacement has transcripts (728a2a7ac).
- **`cass sources agents exclude openclaw`** also purges slash-qualified
  OpenClaw agents, and returns a retryable index-busy error instead of
  editing config while an indexer or watcher holds the archive (15941d350,
  840714323).

### Semantic search, models and the daemon

- **Semantic search keeps serving during catch-up (#458).** A certified
  complete generation stays in use while maintenance and backfill catch up.
  Each winning passage is checked against canonical identity, provenance and
  invalidation state in one read transaction, so changed, forgotten, deleted
  or reused identities are excluded, and request-local coverage is reported
  (c72b890f2, d10b97b83, 7e1824968, 06ba06599). #458 is still open.
- **Opt-in conversation title search (#540).** With `CASS_SEMANTIC_TITLES=1`
  during indexing and search, a separate title vector is fused with each
  conversation's best body match (`CASS_TITLE_FUSION`, `CASS_TITLE_WEIGHT`
  and candidate budgets). Off by default; no relevance gain is claimed, and
  #540 stays open for its ablation (eb1e8dfeb, f3b2dadaf, 47a994676).
- **External embedder (#561, #481).** `cass status` probes the external
  embedder instead of calling it unsupported; a certified external backfill
  keeps serving its covered subset after the archive grows and reports
  partial coverage; a published native ANN graph is used for external
  vectors (f9b61f2f5, 50658c088, 9946b9d0c). #561 is still open.
- **Search uses the artifacts it declares.** A failed current shard
  generation no longer falls back to an older monolithic index while
  freshness checks read the new shard metadata; the vector index and ANN
  graph come from the active tier's manifest, and HNSW maintenance targets
  that graph and protects shard files and vector WALs (5660125b7, db6383d61,
  9219380d1, 13e9c8161, e9ebf7901, fd0bbecb1, 6fc69ab8c, 8432f6168).
- **Query vectors come from the selected model.** A multilingual daemon and
  an English MiniLM index both use 384 dimensions, and the daemon's vectors
  were accepted for the wrong space. Producer identity is now checked for
  query embeddings, daemon output and every local fallback result
  (e54b91912, 81e12fca9, b87bb733b, ad83b4da7).
- **Exactness and cancellation:** equal-score chunk ties are resolved the way
  exact search resolves them, ANN candidates are rescored with the exact
  kernels, and a cancelled request stops before inference and during
  hydration (aa268a2c5, 605fdf952, 18179309b, a4e5ecf05, d03943d7e). An
  explicit hash model is refused for `--quality-only` and `--two-tier`
  (d82789f1c).
- **`cass models`:** `install --dry-run` plans the install without
  downloading, writing or prompting (9b65b1bb1, 0ed2b1608); an incompatible
  revision is reported separately from corruption and a successful install
  requires verified state (731cda6a7); `status` and `verify` honor
  `--robot-format`, and their human output no longer hashes every model file
  (f2362d38a, aa37c9b26); offline and network installs are staged and
  serialized per model (54ec0c0df).
- **Backfill memory (#585).** `CASS_SEMANTIC_MAX_BACKFILL_RSS_MB` is checked
  after each batch; once reached, the run stops at that durable checkpoint
  and reports `memory_budget`. It is a between-batch check, not a hard
  ceiling (e4f7dcad5). Reconciliation holds less in memory at once
  (c72c91262).
- **Daemon:** two-tier jobs run the requested native fast model instead of
  forcing hash, a completed pass publishes its verified generation before
  reporting success, replacement embeddings stream into the writer, and a
  retained client reconnects after a transport failure (abd24dc52,
  3805fca6c, c2c5cc529, bdbb3db7e).

### CLI and robot output

- **`cass sessions --id` resolves native session IDs and harness URIs
  (#579).** Repeatable `--id` (alias `--session-id`) matches `external_id`
  and whole path components, never message text; exact IDs rank first,
  `codex://threads/<id>` and `conversation://<id>` are accepted, and
  ambiguous matches are all returned unless `--limit` is given. `--agent` and
  `--source` narrow the lookup (18fa49ce6).
- **`--verbose` after a subcommand reaches that command (#546).** It was
  always hoisted to the global log level, so `cass doctor check --json
  --verbose`, the command doctor itself suggests, still returned the capped
  report. `diag`, `doctor`, `pages` and `sources list/sync/setup` now get it
  (59c105254).
- **Human `cass search` and Markdown `cass pack` honor their timeouts (#568,
  #567).** Setup, query, planning and rendering run under the read-only
  deadline and exit 10 on expiry; the query-fuel `Hint:` line is shown in
  human mode again; optional reranking stays inside the request deadline
  (3cf2d445e, eefb93a64).
- **`cass expand` reads records the way ingestion does (#493).** BOM-prefixed
  and recovered torn-line records keep their physical line numbers, context
  is counted by record, and Codex events show their prompt, response or tool
  output; literal `cass view` still shows the raw file (178b5ae61).
- **Robot JSON additions** (each with a reviewed golden change): status and
  health `source_scan` and `raw_mirror_capture`, `pending.lexical_replay_roots`
  while replay debt exists, semantic `coverage`, search
  `_meta.title_search`; capabilities list `zcode`, the new `sessions` flags,
  export `--messages-only` and `--include-system-reminders`, and repeatable
  `forget` selectors. `models` advice names the model in `next_command`.
- **Stalled-rebuild hints ask for a new GitHub issue** instead of pointing
  at closed #258 (#382, 8344f8705).
- **Installer:** a lock directory with an empty or missing pid file no longer
  blocks every later install; it is treated as stale after 10 minutes
  (202044232).

### Answer packs

- **`cass pack` retrieves semantic and hybrid evidence.** Pack rejected
  semantic mode and downgraded hybrid to lexical. It now uses the shared
  semantic setup, keeps canonical citations and scope filters, and reports
  the actual fallback cause (44864e712).
- **The decision is ranked ahead of the repeated question (#577, partial).**
  When search finds a user's question, the adjacent reply that states the
  decision, including one after assistant commentary or tool output, is
  admitted as `answer_context` and can take the first evidence slot. Unused
  neighbors are reported as `context_not_selected` (f513ca780, 6e722099f,
  330b498ae, 10274e4b3, f8b7b8fc1, 6b4f3224f). #577 is still open.
- **The omitted-candidate list stays within its budget share (bead
  kdld0).** On a 54-session archive a hybrid pack listed 170 omissions
  (about 15k tokens) and failed `--max-tokens 4000` with exit 2. The list now
  stops at its share; `omitted.count` still counts every omission and
  Markdown adds "and N more". That pack now exits 0 (6b3d431ee, 40b9ffcd7).
- **Other pack fixes:** identical question text from different sessions
  takes one evidence slot (8f8bc719f); JSON is compacted before selected
  evidence is shortened or dropped (4e4ebf70c); citations are verified
  against native Claude Code JSONL and recovered Codex records (b0f888edd,
  8d85a7e5f).

### TUI

- **The doctor footer no longer says "check needed" on every launch.** The
  TUI reads the fast cached health state, which never runs the coverage
  scan, so a healthy archive stayed in a warning no `cass doctor check` could
  clear. A healthy archive now shows "doctor healthy" (6b3d431ee).
- **An explicit semantic search (Alt+S) keeps its error** instead of
  announcing semantic mode while showing lexical hits; hybrid still falls
  back to lexical (afd8bae5f).
- **Export dialog:** it works from the detail view and under covering
  overlays, completion is matched to the write that started it, and the
  export stays bound to the selected archived conversation (c21770aca,
  639f4ad10, c765da6be, 038e5362c, c7b8d906c). A Markdown save is refused
  while Encrypt is set (52826bced, 0e414d56c). Exports and screenshots are
  written through the CLI's staged publisher with owner-only permissions
  (4c20dc076).
- **Passwords and macros:** export passwords are left out of recorded
  macros, password reveal is bound to Alt+X in the password field and kept
  apart from editing, and replayed events do not feed the live recorder
  (16dd1cce1, c233d7101, 84a619978).
- **Titles in previews and saved files** are redacted before truncation,
  and injected or tool-derived titles are withheld the same way export
  withholds them (e9491c8bc, 25f12b790, 293496d54, 0a30523c0, 71100e11d,
  41862f495).

### Analytics

- **API token usage is recorded for Amp, Gemini and Qwen (bead 5hxkg).**
  cass stores assistant turns with role `agent`, and these extractors read
  usage only on role `assistant`, so their API tokens were never counted.
  The role is translated before extraction, which also covers Copilot,
  Cline's SDK store and Continue (only Amp, Gemini and Qwen have tests). On
  a 54-session sample archive, `cass analytics rebuild` raised API tokens
  from 916.5K to 1.1M and API coverage from 15% to 24% (6b3d431ee).
- **A full Track A rebuild refreshes `daily_stats`**, so session counts no
  longer describe sessions the archive has dropped (c116523d2).
- **Full analytics resets run in bounded transactions** instead of one
  archive-wide write (#565, bcbb3d246).
- **Extreme bucket IDs no longer overflow, and negative Unix timestamps are
  accepted as time filters** (b8cdb157f, 5637b7f18).
- OpenCode usage buckets are recomputed from per-message rows, so an
  appended message cannot misattribute an older assistant's tokens
  (4191e0452).

### Status, health, triage and doctor

- **Source scan currency is reported separately from index health.**
  `source_scan` gives the last completed scan's start, its age, the interval
  and `overdue` (`null` when unknown); an overdue scan recommends
  `cass index` on an otherwise healthy archive (1a1c9a3b1, b8d0db47a).
- **Corruption and quarantine come before rebuild advice.** A known-bad
  archive is never reported `healthy=true`, and status, health and triage
  recommend read-only inspection (including `cass quarantine list --json`
  when the ingest-quarantine breaker is open) ahead of stale-index or
  missing-index rebuilds (1a1c9a3b1, b8d0db47a, 4b0e405df, c05bae53e).
- **A searchable but unverified index has next steps.** After an archive
  write such as `cass analytics rebuild`, health reported unhealthy with an
  empty `recommended_commands`. It now offers `search-now` and
  `build-answer-pack` while the index is searchable (c2cb1a871).
- **Semantic asset reporting:** a missing semantic index is reported, a
  complete shard fallback is retained, and a certified ANN declaration stays
  visible (72b9f3f32, b6822400b, 1b1555e3d, 38aff5a18).
- **Doctor:** raw-mirror backfill no longer copies the whole forensic bundle
  inventory into every receipt (#545, 1e56ed3da); connector recovery staging
  cannot escape its scratch tree, and reconstructed sessions no longer
  overwrite each other (775a4f1e6, 8fa49c5ea).

### Forget and privacy fences

- **`cass forget` memory is bounded (#565, partial).** On a 21k-conversation
  archive a one-conversation forget needed more than 40 GB. The selection is
  validated first, delete intents are spooled to disk, conversations are
  deleted in batches of at most 256 (about 8 MiB of payload), a retry of the
  same selector resumes after the committed prefix, and FTS, analytics,
  token-ledger and lexical repair run in bounded steps (f8956006b, 17cddb59e,
  bcbb3d246, 4a3fe6d0a, 46f433f6b). A qualification harness was added
  (8c46aa1a9); no measured result is recorded in the commits. #565 is still
  open.
- **Repeatable source selectors.** `--source-path` and `--source-glob` can be
  repeated and form a union, applied in one durable transaction (0f318ccef).
- **Readers cannot return forgotten text (bead fenc7, partial).** A durable
  privacy epoch is published before canonical deletion. `cass serve`, retained
  lexical readers and semantic queries (native, hash and external) check it
  and refuse results after a forget, including through a database or index
  symlink, an alias created after admission, or Pi-to-OMP reclassification
  (30dc831e6, a8c51c7f6, 9e2d3a0fb, 77f7e9223, 9c337b645, e48f626ed,
  466378dba, 46537d8c0, 3f0d5e918). Forgetting through a database symlink in
  another directory is refused (ca5d56a6c), and hard-linked aliases and
  late WAL, SHM or journal sidecars stay excluded (7b2bb642a, d0bac621f).
  fenc7 is still in progress.

### Export

- **`--messages-only` for `cass export` and `cass export-html` (#550).** It
  keeps user prompts and assistant prose and omits tools, reasoning, system
  records and attachments, without changing the archive. Original source
  positions and message ordinals are kept (763bd525f, 189bfaa67). #550 is
  still open.
- **Skills and system reminders are separate opt-ins.** By default a
  recognized skill injection becomes a marker such as `[Skill loaded:
  review]` and system reminders are omitted. The check reads the whole source
  record before redaction, so a skill body in a tool argument, tool result or
  metadata no longer survives; Codex skill bodies and skill-derived titles
  are withheld too (25f76b600, fee052bef, 82102f6f4, c623e3f44, 81c3e1903,
  470740485, 33e2af219, 69674a398).
- **Tool visibility:** with tools hidden, tool blocks stay out of transcript
  bodies, Pi archives and titles derived from a tool call (cd5301a3f,
  3cdd7709a, d56538966, 9cfe94f2e, 767254e1c). TUI HTML exports use the CLI
  converter and keep structured tool calls and results (487bb8636).
- **Damaged sources:** export keeps valid records around torn lines and
  invalid UTF-8, and reports the first five damaged lines with full totals
  (becf9571f, dcb0aaefc, d440b0e81, bf236bd62).
- **Safe output:** exports are written through a staged, synced publisher
  that refuses a destination that is the source transcript, the provider
  database or the canonical archive (acf52a114). The Markdown, JSON and text
  result exporters and the TUI bulk JSON action apply the export privacy
  policy (ea72bf9c6, 643d1a4ad).
- HTML tool badges at the right edge are hoverable again (0ff909c9f).

### Security and redaction

- **Credentials inside JSON are redacted (#551).** A token in a JSON tool
  result, a quoted or doubly encoded JSON string, a truncated payload or a
  JSON fragment in prose reached exports with `redaction_applied: false`.
  The field-aware policy now applies to these at index time (for content
  indexed after upgrading) and at export, including titles; duplicate keys
  and malformed containers withhold the payload (4013eca89, 23535030b,
  885af4c94, 7ada48492, 9d881ea77, 7e3478f38).
- **Prefixed and camelCase names (#547).** `DB_PASSWORD=`, `GITHUB_TOKEN=`,
  `MY_API_KEY=` and `dbPassword`-style assignments are redacted (4013eca89,
  ad74aaa4b).
- **More credential shapes:** multiline quoted values including AWS secret
  and session keys (548ed1e00), URLs with userinfo for any scheme
  (d4fb7422f), HTTP `Authorization`, `Cookie` and `Set-Cookie` headers
  (a8dfe6104), and name/value records such as header and environment arrays
  (ebeb6767d). Swarm evidence redacts before rewriting paths (55639f14b,
  9b248c80c).
- **A FIFO cannot stall cass.** Model files and markers, Codex sources,
  quarantine ledgers, semantic metadata and witnesses, and diagnostic reads
  are opened non-blocking and checked as regular files before reading
  (677c06ee8, 734d88c0e, 4d060bf9b, 00df52188, db4731d4f, 9e6da616d,
  b6d8c2983, 62dabcad7, b317dc529).

### Pages (encrypted shared archives)

- **Locking clears plaintext at once.** Lock revokes database readers,
  cancels a pending WASM start, wipes in-flight reads, retires cached
  transcripts and pending attachment keys, and clears workspace paths and
  viewer DOM; a malformed saved deadline can no longer restore a key without
  expiry (438d1274d, 2ef390b64, 4c058d147, 4b39011e0, aa81b5ba3, 778179a06).
- **Integrity and caching:** the viewer verifies published config and
  database bytes before opening, matches the publisher fingerprint (existing
  browser trust is migrated), and keeps offline caches from different
  publications at one URL apart (5e5591b3e, fc9d9181d, abba34703,
  62e2a4c2d).
- **What a shared archive contains:** injected skill and hook records,
  source-wide analytics and encoded credentials are kept out, JSON keys and
  provider fields are protected, and archive metadata comes from the
  authoritative store (b0790db07, 25d7eed7b, e115e20dc, 7000894b6,
  5d0e58af2, c0d48f429).
- **Viewer:** search context survives navigation, remembered sessions are
  restored, daily and ISO-week activity are computed from the open archive,
  and repeat GitHub deployments publish from a clean Git root (8a851f34a,
  fcefde45b, 6bf9929e9, 4a5e7bef4).

### Raw mirror

- **Chunks are stored with zstd when that is smaller (#562).** A new
  `fixed_chunks_v2` layout records physical and decoded sizes and hashes,
  bounds decoded chunks to 4 MiB, and counts stored bytes against the mirror
  budget. Existing captures stay readable (4e083b9ea, 42fc9dcef). #562 is
  still open.
- **Budget refusals are visible (#542).** Once the mirror reaches
  `CASS_RAW_MIRROR_MAX_BYTES`, a run logs one event and one summary instead
  of a warning per source, and status and health report the last run under
  `raw_mirror_capture` (7c81c86d5). #542 is still open.

### Storage (FrankenSQLite)

- FrankenSQLite stays at 0.4.12. Schema 24 is described in Upgrade notes.
- **Archive import accepts whole-number REAL values (#589).** FrankenSQLite
  0.4.12 reads them as INTEGER, so the canonical digest did not match. Export
  hashing normalizes them, and import compares against the lossless
  canonical projection (d84636878). #589 is still open.
- **Queries avoid 0.4.12's slow plans.** Semantic catch-up and replay use
  primary-key seeks and point reads instead of `DISTINCT` and a two-`LEFT
  JOIN` that loaded whole tables, and project only post-watermark messages
  (6af39a5bd, 624711c28, a320a0e97).
- A purged agent's identity is evicted from shared caches, so a reused
  numeric ID cannot bind an import to the wrong agent (97f000edd).

### Performance

Measured in the commits on synthetic corpora; end-to-end numbers on a real
archive are not recorded.

- Full lexical rebuild: schema projection on the rayon pool, 94.7 s ->
  87.2 s (38ef5cf37); equivalence hashing moved off the writer thread,
  75.07 s -> 66.75 s (4945e3c16); a resumed interrupted `--force-rebuild`,
  31.7 s -> 10.6 s p50 when stopped halfway (88fc61051).
- End-of-rebuild fold: runs folded concurrently within available memory,
  237.7 s -> 190.4 s for 550 segments (d73bd440b); Frankensearch's concat
  merge without per-term allocations, 16.15 s -> 13.72 s (46e04e80e); freed
  ingest heap returned to the OS before the fold on glibc, peak RSS p50
  12,636 -> 10,354 MiB (065c8a70c).
- Certifying a generation opens the index once instead of twice, 262.6 ms ->
  126.2 ms at 512 segments (67ab76da6); the resume audit classifies retained
  documents in parallel (e7fd01e8b).
- SQLite fallback decodes each body and title once (770908be0); Codex
  fingerprints stream through one buffer (d18d1446f).
- Pages: exported archives ship ordered transcript indexes, export pages
  source rows, transcript windows seek from the nearer end, and encrypted
  blocks inflate straight into the archive image (0f4d2d9ae, 56903c7af,
  dcaf2b5f9, 25dcfd994).

### Windows

- `cass selftest` and `cass health` drain thread-local SQLite runtimes before
  exit, which the Windows CRT could otherwise abort (8085df84c).
- Devin's `%APPDATA%` store (#580, partial; see Connectors).
- Forget exclusions keep native UTF-16 sidecar names and match case aliases,
  semantic file checks open reparse points safely, and `cass sessions --id`
  matches Windows paths (d0bac621f, 7c81c86d5, b6d8c2983, 18fa49ce6).

### Documentation and website

- README sections for Unicode search and its rebuild, opt-in title search,
  selected-archive source commands, export skill and reminder flags, and
  answer-pack decision recovery; `docs/raw-mirror-retention.md` covers chunk
  compression and existing automatic retention; a lexical recovery report
  and native model verification notes (aa4f5d45d, 864b94358, 6efa0d643,
  b7f5bf30e, 97bbe593a).
- The project site cass-tool.com: documentation built from the README,
  screenshots captured from the real binary, and a WebAssembly build of
  cass's redaction, hash embedder and ranking that searches a sample archive
  in the page (6c7155adc, 298247aee). Other website commits are not covered
  here.

### Known open at release

- **Test evidence.** The release commit 1aed88089 was gated locally with
  `scripts/gate.sh --local` on macOS arm64: fmt, all-target clippy, the
  library build, `bookmarks_cli`, `search_metamorphic`, the cass bin tests,
  goldens and UBS on the changed files passed. The library suite reached the
  stage's 40-minute cap with 62 failures, and `cli_robot` (3),
  `pages_bundle` (4) and `search_service` (4) failed. Re-run at bbaf28f8a,
  the commit before this release's last code changes, 69 of those 73 fail
  the same way (most need non-UTF-8 file names, which APFS cannot create,
  or are macOS-specific); the other 4 pass in isolation at the release
  commit three times out of three, so they are load-sensitive. The Linux
  fleet gate could not complete: its jobs are killed at the one-hour limit.
  In `e2e_lexical_fail_open`, one pack test was fixed by 05c3059f8 and
  `pack_semantic_and_hybrid_preserve_filters_and_canonical_citations` still
  fails (semantic mode exits 13, not-found; bead ipltm).
- **Commits that landed untested.** Many commits in this window (for example
  fc6baed45, 51658f061, 44864e712, 47a994676, 9b0aca2ff, df800345c,
  4191e0452) state that their runtime tests had not executed when they
  landed, because the build hosts were short of memory. The gate above is
  the later evidence. #566 (release qualification) is still open; its last
  re-qualification, at 72e18f436, listed library and integration failures,
  and it has not been re-run on the release commit.
- **Open GitHub issues that this release works on:** #458, #496, #515, #540,
  #542, #548, #550, #554, #556, #557, #558, #559, #561, #562, #563, #565,
  #577, #580, #586, #588, #589, #590. Beads 594o2 (census), fenc7 (forget
  fences), gh565-forget-memory and v6ysi (append latency) are in progress or
  open.
- The strict whole-file UBS scan is still red (5v57k), as at v0.11.0. The
  owner asked for this release ahead of AGENTS.md's bar of holding release
  candidates until it passes.
- Aider: the connector reads Aider's `####` prompt lines as assistant text
  and its `>` status lines as the user. A franken-agent-detection fix is on
  branch `cass-0.3-aider-markers`; shipping it needs a cass migration that
  replaces an Aider conversation's messages instead of appending (bead
  k05sp).
- The cross-process SIGTERM cancellation gap (FrankenSQLite #524, bead
  0m49m) is still in progress; the two `daemon_client_integration` tests
  v0.11.0 listed were not re-checked for these notes.

### Dependencies

- franken-agent-detection `=0.3.10` moves from git revision 6b337ba4 to
  bb07e086, through narrow backports for OpenClaw, ChatGPT voice, torn-line
  recovery (#553), inactive Codex tails (#560), ZCode (#573), OpenCode 2.4
  (#590), nested sub-agents and the Windows Devin store; the `zcode` feature
  is enabled.
- frankensearch `=0.7.1` moves from the crates.io release to git revision
  bc28e5e2 (through b103f2ed and d3d58a9f) for #548 and #586. Because both
  engines are git pins, this version is not published to crates.io.
- FrankenSQLite (`fsqlite` family) stays at `=0.4.12` and asupersync at 0.5.0.
- toon (`tru`) 0.2.4 -> 0.3.0 with only the `serde` feature (76 fewer
  packages in Cargo.lock), argon2 0.5.3 -> 0.6.0, qrcode 0.14.1 -> 0.15.0,
  lru 0.18 -> 0.19, rusqlite (test fixtures only) 0.40.2 -> 0.43.0; `zstd`
  moves from a dev-dependency to a normal dependency for the raw-mirror
  codec. A lockfile refresh moved 263 packages within their existing
  requirements (189b68f21); #566's re-qualification at 72e18f436 reported
  no root `cargo audit` vulnerabilities, down from 16.

## [v0.11.0] -- 2026-11-05

Changes after v0.10.0, through main at e5a2e9e1 (2026-11-04), plus three
commits on top of it: the lexical-rebuild fix ac29a9d3, a test-harness fix,
and a fix to the active-writer census. A build-configuration commit drops an
unused `[env]` entry that dsr's strict release mode refuses. Main commits
after e5a2e9e1 are not in this release.

### Upgrade notes

- The archive schema moves from 22 to 23 (a `forgotten_conversations`
  table). v0.10.0 still opens and searches an archive this release has
  migrated.
- The first `cass index` on this release re-reads every source once: the
  ingest contract no longer hashes the package version, and
  franken-agent-detection 0.3.10 changes what several connectors produce.
- After upgrading, the first `cass index --semantic` is a full pass, or the
  next `cass models backfill` batch records the new per-embedder watermark.
- On macOS, run `cass schedule install` again so the scheduled jobs pick up
  `ProcessType=Interactive` (see Fixed).
- Robot-mode argument errors now use the standard error envelope (see
  Changed).

### Added

- **Discoverable exclusions and explicit session re-inclusion (#537).**
  `cass forget --list` reports durable shared-session exclusions and legacy
  file stamps. `--reinclude` previews an explicit release and requires
  `--apply` to commit it, followed by a plain `cass index` to restore
  preserved transcripts; the `--apply` JSON reports
  `conversations_restored: 0`, `reindex_required` and a `next_command_argv`
  bound to the same `--db` and `--data-dir`. Literal source paths, source
  provenance, provider and external session IDs can select one identity
  without releasing its siblings. An
  identity release that overlaps a path-wide legacy stamp refuses to apply;
  a separately reviewed source-only release can remove both mechanisms.
  Workspace/age filters remain deletion selectors because v23 exclusion
  records do not retain that metadata. Indexing also suppresses new raw
  snapshots of containers with durable session exclusions, including aliases
  and SQLite sidecars, while retained canonical siblings continue updating.
  Original sources and existing raw evidence are preserved. Automatic
  age-based conversation deletion remains disabled.
  GOLDEN-CHANGE: `robot/capabilities.json.golden` adds retention/exclusion
  feature flags. Its command schema and `robot/introspect.json.golden` add
  the explicit list/re-inclusion options; `robot_docs/commands.txt.golden`
  documents those modes and the explicit shared-session release policy.
  The re-inclusion help and robot-docs guidance say `cass index`, not
  `cass index --full`.

- **Retryable selective-forget recovery and bounded exclusion lookups (#537).**
  Canonical deletion records a durable pending-rebuild marker in the same
  transaction. Retrying `forget --apply` finishes failed derived-index work
  even when the selector now matches zero conversations. Indexing checks
  only the current batch's session and source exclusions through indexed
  lookups, avoiding repeated loading of all historical tombstones. The
  published v23 schema and source-stamp re-inclusion behavior are preserved.
  A four-provider diagnostic exercises unchanged and changed-session passes
  with an opt-in 31,361-conversation, 1,710,000-message synthetic corpus;
  its delivered-message counters do not claim to count internal parsing.

- **Session previews for `cass forget` (#537).** Source, workspace and age
  selectors combine with AND and remain dry-run by default. Previews now show
  up to 20 session identities, workspaces and last-message times in both human
  output and the additive JSON `sample_sessions` field. Help and the README
  make the permanent shared-session policy explicit: edits, appends, full
  rescans and changes to workspace exclusions do not restore a forgotten
  shared identity; ordinary single-session files retain size/mtime-based
  re-inclusion. There is no automatic age-based conversation pruning.
  GOLDEN-CHANGE: `robot_docs/commands.txt.golden` adds the selective forget
  command and its shared-session retention policy; existing capabilities and
  introspection descriptions are preserved.

- **Continue sessions are indexed.** Continue's IDE extension and CLI keep one
  JSON snapshot per session under `~/.continue/sessions` (or
  `$CONTINUE_GLOBAL_DIR/sessions`). A full index picks them up. `cass index
  --watch` and `--watch-once <file>` route changes to the Continue connector.
  HTML exports label the agent "Continue".
- **`cass index --rebuild-profile bounded` (#483).** One flag now runs the
  documented single-core, low-memory lexical rebuild for a wedged or
  memory-starved archive: one rebuild worker, one page-prep thread, a
  one-page pipeline, 64 conversations per fetch and a durable commit every
  64 MiB of text. An explicit `CASS_TANTIVY_REBUILD_*` value still wins over
  the preset. `cass index --json` reports `rebuild_profile`: each preset
  knob with its source (`profile` or `env`), and the effective rebuild
  settings.

- **Pi durable-harness conversations are indexed (franken_agent_detection
  #28).** Stores written by Pi's experimental durable harness
  (`@earendil-works/pi-durable`) were invisible to cass. With
  franken_agent_detection 0.3.7 the new `pi_durable` connector reads them:
  - SQLite stores at
    `<agent dir>/experimental/durable-sessions/<cwd-hash>/<ms>-<uuid>/session.sqlite`,
    with the agent dir from `PI_CODING_AGENT_DIR` or `~/.pi/agent`;
  - JSONL commit-log stores under explicit roots.

  Each conversation in a store, whether the lead, a fork or a task-owned
  child, is its own conversation. Only committed state is read.
  System prompts, task checkpoints and application documents are never
  indexed, and like Shelley and Grok Bot stores, these stores are not
  raw-mirrored, because doing so would copy the parts cass deliberately
  leaves out.

  A store cass cannot read is reported instead of looking empty: `cass index
  --json` lists it under `indexing_stats.connector_diagnostics` with kind
  `unsupported-store-format` (a durable schema or format version newer than
  the connector reads, or a Pi Session Store V2 sidecar) or
  `unreadable-source`, and a `detail` naming the version found.

  The same release also:
  - indexes `pi_agent_rust` SQLite sessions;
  - keeps Pi and Oh My Pi compaction summaries, custom messages, shell runs
    and branch provenance (franken_agent_detection #27).

- **`cass status` says whether a memory limit reached cass (#496).**
  `topology_budget.topology` now reports `host_memory_total_bytes` and
  `memory_limit_source`, next to the cgroup-clamped `memory_total_bytes`.
  The source is `host`, or the cgroup level whose limit applies (for
  example `cgroup_v2:/user.slice/run-r1.scope`). Before this, a run under
  `systemd-run -p MemoryMax=16G` that landed outside the scope looked the
  same as one inside it.

- **`cass mirror prune --keep-latest N` (#522).** Retires every capture of
  a source file except its newest N, and keeps those N out of reach of
  `--older-than` and `--max-size`. A size or age rule alone retires the
  oldest captures first, which can include the only copy of a session whose
  provider has since deleted it. `--keep-latest 1 --safety-hold-down 6h
  --apply` is a safe prune to run on a timer. When `cass index` refuses to
  start because the data dir's filesystem is short of space, the refusal
  now gives the raw mirror's size and this prune command. Doctor's
  `raw_mirror_size` finding recommends `--keep-latest 1` instead of
  `--older-than 90d`.

- **Bookmark the selected result from the TUI.** `Alt+E`, or "Bookmark
  selected result" in the command palette, saves the selected hit to the
  store `cass bookmarks list` reads. Pressing it again on the same line
  reports "Already bookmarked" instead of adding a duplicate.
- **`cass capabilities` reports whether the binary reuses completed sources
  (#426).** `source_ingest_reuse` gives `enabled` and, when it is off,
  `disabled_by`: the first dependency without a registry or git source,
  which is what turns completed-source reuse off at build time.

- **`cass guide` can repair the lexical index and index configured sources
  with `--apply`.** In v0.10.0 these steps were reported but never run.
  `cass guide repair-assets --apply` now rebuilds the lexical index from
  the selected canonical database once the plan's confirmations are given.
  It refuses a missing or empty archive before any source discovery,
  reports `already-ready` when the index is current, and succeeds only when
  a fresh, complete lexical generation has the same canonical identity and
  conversation and message counts. `cass guide onboard-source --apply`
  checks the configured sources first: `type = "local"` sources must have
  readable paths (resolved as the indexer resolves them, including `~/`),
  and remote sources get a local dry-sync preview and must already have
  mirrors staged by `cass sources sync`. After explicit confirmation it
  runs an incremental index that honors `--db` and `--data-dir`, under the
  index lock, with a 120-second deadline. The guide registers no source,
  opens no SSH connection and downloads no model. Missing paths or mirrors,
  scan errors, deferred work or a busy indexer fail the step, and an
  incremental index that started may already have changed the archive.

- **Opt-in external embeddings are listed by `cass capabilities --json`
  and `cass robot-docs env`.** An OpenAI-compatible `/v1/embeddings`
  service can act as the semantic embedder. Select `external` (for example
  `cass models backfill --embedder external`, or
  `CASS_SEMANTIC_EMBEDDER=external`) and set `CASS_EXTERNAL_EMBEDDINGS=1`
  to consent to sending archive text during backfill and query text during
  search; a configured URL alone sends nothing. The URL must be HTTPS or
  loopback HTTP and may not carry credentials, a query or a fragment.
  `CASS_EXTERNAL_EMBEDDING_MODEL`, `_DIMENSION` and `_REVISION` identify a
  separate vector space, and `cass serve --semantic-embedder external`
  needs the same consent. Discovery now lists all ten settings with their
  defaults and bounds; it never prints configured values (the API key
  included) and never contacts the endpoint.
  GOLDEN-CHANGE: `robot/capabilities.json.golden` and
  `robot_docs/env.txt.golden` add the ten settings and the `external` value
  of `CASS_SEMANTIC_EMBEDDER`.

- **A read starts a catch-up index when the last source scan is five
  minutes old, even on a healthy index (#514).** `search`, `pack` and TUI
  launch request a detached incremental `cass index --background` once the
  last completed source scan is `CASS_AUTO_REFRESH_SOURCE_SCAN_SECS`
  seconds old (default 300). This is separate from health's 30-minute
  stale threshold, and the current read still returns its existing
  results. `0` disables only this trigger; `CASS_AUTO_REFRESH=0` still
  disables all read-triggered catch-up, and the spawn cooldown, archive
  lock and failed-run breaker still apply. `--robot-meta` reports the
  trigger as `source-scan-overdue`. The variable is now listed by
  `cass capabilities --json` and `cass robot-docs env`.
  GOLDEN-CHANGE: `robot/capabilities.json.golden` and
  `robot_docs/env.txt.golden` add the variable and the updated
  `CASS_AUTO_REFRESH` description.

### Fixed

- **Starting a lexical rebuild no longer makes every search fail with
  `maintenance-required`.** An index run that committed to the live
  lexical index and was killed before its final checkpoint (for example by
  a stall abort, exit 70) left the checkpoint behind the index. Search kept
  serving that index, but the next rebuild replaced the checkpoint with its
  own progress. On an archive over the automatic-repair budget
  (`CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR_MAX_DB_BYTES`, 1 GiB by
  default) every `cass search` then failed with `maintenance-required`
  until the rebuild published. A rebuild now first certifies the index
  search was already serving, so search keeps answering from it while the
  rebuild runs. The
  output of an interrupted rebuild, a staging candidate and an index with
  fewer documents than the last certified one are still not served.

- **`cass index --watch` makes new and appended messages searchable while
  it runs (#538).** On a macOS archive of about 8,640 conversations, a
  watcher started from a shell did not make new conversations or appended
  messages searchable during the reporter's observation windows. While one
  active source kept recovery pending, every retry re-read and republished
  the whole root's history ahead of the new work. Live watch now gives each
  source a durable receipt only after its messages are stored and
  searchable, and skips unchanged sources that already have one. It also:
  - rescans configured roots after its notifications are registered, so a
    write made during startup is not missed, and finds files that have old
    modification times or changed while the watcher was stopped;
  - re-registers roots that disappear, are replaced or are reached through
    a symlink, rebuilds recursive watches lost after a notification error
    or rescan event, and rescans after an FSEvents stream restart;
  - keeps retrying work whose publication failed, including after the
    transcript or its whole root has gone, instead of dropping it with the
    notification that triggered it;
  - recovers when a periodic reopen of its database handle fails, instead
    of failing every later event;
  - scans an event under nested or symlinked roots with the deepest root by
    resolved path, not by the length of the configured spelling;
  - on macOS, retries a Devin or Shelley database directory the poller
    failed to register, and re-checks those databases after each poller
    rebuild.

  #538 stays open until this is confirmed on the reporter's machine.

- **`cass index --watch` does less work per event on a large archive and
  raw mirror, and a stall report names what it was waiting on (#538).** On
  the reporter's archive (8,560 conversations, an 11 GB raw mirror of
  20,816 files) the watcher exited 70 after about 300 seconds, again and
  again, while a standalone `cass index` finished in about 3 minutes. A
  watch event held a whole root's parsed conversations in memory and
  copied every one into the raw mirror before its first batch was stored,
  without reporting progress to the stall watchdog. Watch now spills a
  large backlog to a temporary file, stores bounded batches in order,
  captures only the batch it is about to store, and reports progress as
  filesystem work completes. Near its size cap the raw mirror no longer
  walks every file when its running totals already decide a capture, and
  an unchanged capture writes nothing. Live watch no longer reads every old
  message body to refresh its lexical checkpoint, a failed full rescan no
  longer clears the saved watermarks, and an event that arrives while the
  previous batch is being stored no longer becomes an archive-wide rescan.
  A callback that left work unpublished puts its roots back on the retry
  queue. When a stall does happen, the stall record's
  `diagnostics.raw_mirror_io` names the filesystem operation in flight,
  its path and `elapsed_ms`, and those diagnostics run off the watchdog
  thread, so a blocked path can no longer keep the watchdog from exiting
  70. The reporter's original stall has not been reproduced.

- **`cass status` and `cass health` no longer call the index ready while
  watch recovery is pending (#538).** A live watcher and a recent
  `last_indexed_at` made the lexical index look fresh even when the
  watcher still owed durable ingestion or publication for a source root.
  Both now report `pending.lexical_replay`: `true` while such work is
  recorded, `false` when a check found none, and `null` when it was not
  checked or the check failed. While work is pending, or the check failed,
  the lexical index is reported `stale` with a reason, and status warns
  that new content may not be searchable yet.
  GOLDEN-CHANGE: health, status, introspect and `robot_docs/schemas.txt`
  goldens add `pending.lexical_replay`.

- **On macOS, scheduled index jobs are no longer I/O-throttled by launchd
  (#538).** The LaunchAgents written by `cass schedule install` set
  `Nice=15` and no `ProcessType`, which launchd treats as `Standard`, and
  `Standard` still throttles I/O. The #538 reporter's scheduled indexing
  stalled on filesystem work under it; with `ProcessType=Interactive` the
  same binary finished in about 30 to 191 seconds. The plists now set
  `ProcessType=Interactive` and keep `Nice=15` and the load and idle
  gates. Jobs installed by an earlier version keep their old plist until
  `cass schedule install` runs again.

- **Background index runs keep an existing semantic index current
  (#458).** Every ingest moves the archive past the published semantic
  index, and search refuses a semantic index that is behind. Stale-on-read
  catch-up, the scheduler's incremental job and the daemon timer all run
  `cass index --background` without `--semantic`, so on an active archive
  `--mode semantic` was refused (exit 15) nearly all the time until someone
  ran `cass index --semantic`. A background run now also embeds the
  messages added since the index's watermark and republishes it. It does
  so only when the index exists for the configured embedder and carries
  that embedder's own watermark (next item). It never starts a full
  semantic build, never uses the external embedder, and a semantic failure
  is logged without failing the lexical run. Foreground runs without
  `--semantic` are unchanged.

- **A semantic index is no longer marked current by another embedder's
  run.** cass kept one embed watermark for every vector space. After a run
  with one embedder (the hash tier, say), an incremental
  `cass index --semantic` with another appended only the messages above
  that watermark to its own older index and published it as current, so
  the messages in between were missing from semantic search. Each embedder
  now keeps its own watermark, an embedder without one gets a full pass
  instead of an append, and `forget`, purge, dedup and conversation
  identity repairs clear every watermark. A `cass models backfill` batch
  that publishes its tier, or finds it unchanged, records that embedder's
  watermark, so background runs can extend a backfill-built tier.
  Watermarks from earlier versions are not trusted: after upgrading, the
  first `cass index --semantic` is a full pass, or the next backfill batch
  records the watermark.

- **`cass export`, `cass export-html` and TUI exports redact credentials by
  default.** Ingest redaction protects the archive, but an export of a
  readable source file, or of an archive indexed with
  `CASS_INDEX_REDACTION=off`, wrote recognized credentials into its output;
  v0.10.0's direct HTML and Markdown exports of a session kept a recognized
  password. Exports now redact messages, tool data, titles, workspace and
  agent name before rendering, encryption and receipts, report the policy
  on stderr, and TUI export filenames come from the redacted title and
  workspace. `--include-secrets` keeps source credentials and marks the
  output sensitive; it cannot restore a credential already removed from an
  archived record. HTML export JSON, dry runs and explain plans included,
  gains `privacy.policy`, `privacy.redaction_applied` and
  `privacy.sensitive_output`.
  GOLDEN-CHANGE: capabilities and introspect add `include-secrets` to
  `export` and `export-html`; `robot/export_html_shape.json.golden` adds
  the `privacy` object.

- **Text and generic HTML exports include tool results.** With
  `--include-tools`, `cass export --format text` and `--format html` showed
  each tool call but dropped Claude's tool-result blocks. They now print
  each result (under `[Tool Result]` in text, HTML-escaped in HTML) after
  redaction.

- **The raw mirror's size cap counts captures and prunes made by other
  cass processes.** Each process cached its measurement of the mirror for
  at least a minute and updated it only for its own captures and prunes, so
  while a watcher, an index run or `cass mirror prune` worked on the same
  mirror, one of them could admit a capture against a total that was no
  longer true. Every capture, automatic retention pass, prune and
  manifest-link update now advances a counter in the mirror's
  `.usage-generation` file, and a process re-measures when it changes. A
  capture refused by the size cap or the free-space floor no longer
  creates a staging directory or changes any file in the mirror.

- **The raw mirror no longer copies VS Code workspace state that holds no
  Copilot chat.** Indexing captured each workspace's `state.vscdb`, and the
  `workspace.json` beside it, before parsing, so the mirror kept copies of
  VS Code state for workspaces that never had a Copilot chat. Capture is
  now skipped when the database has no `interactive.sessions` entry, or
  only an empty `[]` or `{}`, and the workspace has no `chatSessions`
  transcript. The check opens the database read-only and does not change
  it. A store it cannot prove chat-free (a symlink, an unreadable or
  malformed store, a chat key present only in the WAL) is still captured,
  and the first chat in a skipped workspace is captured on the next index
  run.

- **Copilot chats that VS Code has committed only to `state.vscdb-wal`
  are indexed.** VS Code can commit chat rows to the write-ahead log
  without changing `state.vscdb`'s modification time, and an incremental
  `cass index` skipped a database whose primary file looked older than the
  last scan. It now also reads a database whose `-wal` file changed since
  then; full scans are unchanged. `cass index --watch-once` given the
  `state.vscdb-wal` path indexes the `state.vscdb` beside it, instead of
  treating the WAL as a database, and scans only that workspace.

- **`--verbose` no longer turns on FrankenSQLite statement logging.**
  Verbose mode, including with `--robot` or `--quiet`, set every log target
  to `debug`, which also enabled the storage engine's per-statement
  telemetry. That telemetry turns off the engine's fast write path and
  could stall `cass index --watch` startup. `--verbose` now logs cass and
  other dependencies at `debug` while FrankenSQLite targets stay at
  `warn`.

- **A stall report says when the rebuild was held below its memory
  reserve (#496).** A full rebuild under `MemoryMax=12G` exited 70 after
  2 h 37 min. Its stall record's `controller_reason` showed 1,931,636,736
  bytes available against a 4 GiB reserve, so the rebuild had stayed on its
  reduced startup budget, but the hint only asked for a stack trace. When
  the controller is at or below its memory reserve or emergency reserve,
  the hint now gives both figures and names
  `CASS_TANTIVY_REBUILD_STAGED_SHARD_BUILD_MEMORY_RESERVE_BYTES` and
  `CASS_TANTIVY_REBUILD_STAGED_SHARD_BUILD_EMERGENCY_MEMORY_RESERVE_BYTES`,
  which the README now documents. Under a cgroup limit it names the cgroup
  level and says the figure can be low while the host has memory free. The
  stall record also reports `rebuild_pipeline.memory_limit_source`, as
  `cass status --json` does (see Added), and the exit-70 envelope carries the
  same hint.

- **The persist-phase stall hint no longer sends reports to closed #373
  (#382).** While a giant-conversation batched persist was running, the
  stall hint asked for a stack trace on #373, which is closed. It now asks
  for a new issue, as the generic stall hint does.

- **A path through a symlink and then `..` resolves as the filesystem
  resolves it.** cass removed `..` from a path before resolving symlinks,
  so `alias/../archive.db` named the directory holding the symlink, not
  the parent of its target. A `--db` spelled that way did not match the
  index run holding that archive's lock, so `cass doctor` did not see the
  active run, and watch recovery work recorded under one spelling was not
  found under the other. Symlinks are now resolved first, and a path whose
  last components do not exist yet keeps the same identity once they are
  created.

- **`cass swarm status` reads Beads with br 0.7.x (#529).** The live Beads
  reader accepted only br 0.6.x, so with the current br it reported the
  provider unavailable and left the ready, in-progress and blocked counts
  unknown. br 0.7.x keeps the JSON shape the reader parses, and it is now
  accepted. Other versions are still refused.
- **Keyword search keeps a named local source local (#524).** A configured
  local source with its own name (anything but `local`) was labelled remote
  when an incremental index run or `cass index --watch-once` replayed its
  sessions into the lexical index, so local-only keyword searches missed
  them. A lexical rebuild labelled them correctly. Both paths now use the
  source's registered kind. Sessions indexed before the fix keep the remote
  label until `cass index --full --force-rebuild` rebuilds the lexical index;
  plain `--full` leaves an up-to-date index as it is.
- **`cass sources add` accepts a read-only rrsync key (#531).** Its
  connectivity check ran `echo ok` on the remote. A key whose forced command
  is `rrsync -ro DIR` refuses everything except rsync and `true`, so `add`
  failed with exit 12 unless `--no-test` was given. The check now runs `true`,
  as `cass sources doctor` already did.
- **A first full index no longer leaves an empty publish backup.** On a fresh
  install, `cass index --full` kept the placeholder index directory, which
  held only the rebuild's own progress checkpoint, as a retained lexical
  publish backup. `cass doctor` and `cass diag --quarantine` counted it, and
  `cass doctor cleanup` offered to prune it. A placeholder holding only that
  checkpoint and the archive fingerprint cache is now replaced on first
  publish. A directory holding anything else is still retained.
- **`cass mirror prune` reclaims capture staging left by killed captures
  (#523).** A `cass index` run killed mid-capture (for example by `timeout`)
  left its `raw-mirror/v1/tmp/capture.*` staging behind, and nothing removed
  it. One report had 14 GB in 35 such directories. The staging also counted
  against the capture budget. `cass doctor --cleanup-interrupted-artifacts`
  only moves these directories into its quarantine, so no space came back. An unscoped prune now lists
  each one untouched for an hour as a `staging` entry, and `--apply` removes
  it. The prune holds the mirror lock that every capture holds while staging,
  so a directory it finds has no live owner.
- **An appended transcript no longer adds its whole length to the raw
  mirror on every index run (#522).** Transcripts under 8 MiB were captured
  as one new blob whenever they changed, so a session appended to between
  runs was copied in full each time; one report saw the mirror grow 32 GB in
  75 minutes. Transcript captures are now 256 KiB content-addressed chunks,
  and an appended file stores only its changed tail chunk and a manifest
  ([`4c10a2a1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4c10a2a1)).
  The test workload was a 2.9 MB Codex transcript with ten 14.6 KB appends,
  each followed by `cass index`. The mirror grew 30.1 MB on v0.10.0 and
  1.3 MB with the fix.

- **`cass index --watch-once <file>` no longer fails on a session under a
  shared configured source.** When the path alone did not tie the file to an
  agent (a Codex rollout outside `~/.codex`, for example), every connector
  whose root contained it scanned it. Shelley and Devin open any explicit
  file as their database, so their scan failed and the run exited 9. They
  now get such a file only when it is a SQLite database.

- **A lexical rebuild killed between commits resumes instead of starting
  over (#523).** A rebuild checkpoints its progress every few seconds. When a
  run was killed (for example by `timeout`), the next `cass index` read the
  latest progress as committed, found the staged candidate short of it,
  moved the candidate aside as a 1 GB `.lexical-rebuild-quarantine-*`
  directory and rebuilt from zero. On a loaded host that is killed every
  run, the rebuild never finished and a new quarantine directory appeared
  each time. A killed rebuild now resumes from its last commit. Checkpoints
  written by earlier versions are read the same way.
- **SQLite engine data-integrity fixes: FrankenSQLite 0.4.12 (#516).** The
  pinned 0.4.9, and the 0.4.6 that v0.10.0 ships, are on the 0.4.10
  advisory's affected list: inserts inside an explicit transaction could
  append through a stale retained right-edge leaf and corrupt a table b-tree
  (stock `integrity_check` then reports `Rowid N out of order`). Every
  `cass index` batch writes variable-width rows inside explicit
  transactions. 0.4.12 also gives back the AUTOINCREMENT rowids a
  rolled-back transaction reserved, reads a WAL that a stock SQLite writer
  truncated to zero bytes as empty instead of corrupt (the OpenCode export
  path in #519), seeks indexes for `IN (...)` lists and
  `k = ? ORDER BY id`, and keeps explicit-rowid writes working in a table
  that holds the largest rowid.

- **`cass timeline` and `cass sessions` read `--since`/`--until` the way
  `cass search` does.** Timeline understood only dates, `today`,
  `yesterday` and day or hour offsets, and replaced anything else with its
  7-day default: `cass timeline --since 5m` showed a week, with exit 0.
  Both commands now accept search's forms (minutes and weeks, `5 minutes
  ago`, `now`, US dates, unix timestamps), an `--until` date includes that
  whole day, and a value they cannot read is a usage error (exit 2) before
  the archive is opened.

- **Factory, Vibe, Prime, Gemini and Cursor sessions synced from a remote
  source are indexed (#520).** `cass sources sync` keeps only a configured
  path's last component inside its `<path>_<hash>` mirror container, so
  `~/.factory/sessions` arrives as `<container>/sessions` without its
  `.factory` parent. Those connectors recognise a store by that parent
  chain and indexed nothing from a correctly synced mirror. cass now passes
  each configured remote path to the connectors with the mirror root, and
  they find the store inside the container. Mirrors are unchanged on disk,
  and conversations that already indexed keep their identities.

- **`cass dedup` removes the duplicate Claude and Pi rows that remote
  mirrors created before the fix below.** It now also lists every
  remote-mirror conversation archived under an agent that does not own the
  mirrored store (`misattributed_mirror` in `--json`). With `--apply` it
  deletes such a row only when the same file is also archived under the
  right agent, so nothing but a duplicate is removed. A misattributed row
  that is the only copy is reported and kept; run `cass index` to index the
  file under the right agent, then `cass dedup` again.

- **Sessions synced from a remote source are no longer also indexed as Claude
  or Pi conversations.** Every connector scanned every remote mirror
  container, and the Claude connector claimed the transcripts it found in
  other providers' mirrors: each synced Pi, Prime, Factory or Gemini session
  also appeared as a Claude conversation, and each Prime session as a Pi one.
  When a source's configured path names a known provider store
  (`~/.pi/agent/sessions`, `~/.factory/sessions`, ...), only that provider's
  connectors scan its mirror now. A path that names no known store is still
  scanned by every connector. Duplicates indexed before this fix stay in the
  archive until `cass dedup --apply` removes them (above).

- **`cass timeline` no longer runs out of memory on a large archive (#521).**
  To count each conversation's messages it joined every message row into a
  `GROUP BY`, and FrankenSQLite evaluated that over the whole messages table
  before the time window narrowed anything, so on a large archive every
  timeline was OOM-killed whatever its window or filters. Timeline now
  selects the window's conversations first and counts each one's messages
  through the messages index, so its cost follows the window.

- **`cass stats --by-source` returns on a large archive.** The per-source
  breakdown joined every message row into a `GROUP BY` by source. On a
  9.7-million-message archive, v0.10.0 was still running it after 15
  minutes, while plain `cass stats` returned in about a minute. It now takes
  each selected conversation's source from the conversations table and
  counts messages in one streaming pass over the messages index: 13.5
  seconds on the same archive.

- **A first `cass index` on a new install is no longer many times slower
  than `cass index --full`.** With an empty archive, a plain `cass index`
  rebuilt the lexical index inline from the scan. It committed the index at
  every batch, and every commit re-verified every segment, so the work grew
  with the square of the index size: 10,252 Codex sessions took 62 minutes,
  against 7 with `--full`. An empty archive now ingests first and builds
  the index once from the database, as `--full` does; on the same host and
  binary the two now take the same time. As with an interrupted `--full`, an
  interrupted first index leaves no partial lexical index; the next run
  builds it from the database before scanning the remaining sources.
- **`cass search` and `cass pack` open the lexical index once.** Before
  each search, cass checks that the lexical index is usable by opening it,
  and every open verifies the hash of every live segment. The search then
  opened and verified the index a second time. On this project's 41 GB
  index (23 live segments, cass 0.10.0), a one-hit `cass search` took a
  median of 20.1 s. The same search with `--no-maintenance`, which already
  opened the index once, took 10.6 s. The default path now reuses the
  reader the check opened, whenever the check found the index usable as it
  is.
- **A refused automatic wildcard retry no longer discards the exact hits
  (#518 follow-up).** On an index of at most 10,000 documents, a sparse
  exact search retries with `*term*` wildcards. When that retry ran out of
  Quill query fuel, the whole search failed and the exact query's hits were
  lost. Search now returns them, and robot mode reports
  `_meta.wildcard_fallback_skipped: "query_fuel_exhausted"`.
- **`cass doctor baseline save|diff|update` works on Windows.** Its path
  check refused any path with a drive prefix, and every absolute Windows
  path has one, so every baseline failed with "doctor baseline path is not
  portable-safe". It now refuses `..` components and relative requests that
  are not plain names (`D:name`, `\name`), which `join` would let escape the
  baselines directory.
- **OpenCode SQLite exports shut down the connector runtime before Windows
  process teardown (#519).** The connector keeps a separate thread-local
  Asupersync runtime. Dropping it after Windows terminated its worker
  threads could panic with `threads should not terminate unexpectedly`
  and exit `0xC0000409`, despite a complete export. FAD `=0.3.10` exposes
  early shutdown; CASS now calls it alongside both of its own bridges on
  success and error paths. Cleanup continues through all three bridges even
  if one times out. Export matching also requires the requested database,
  so an unreadable store cannot be replaced by a same-ID session from another default
  OpenCode store. The preceding WAL salt warning remains a separate
  diagnostic; FAD now logs the full chain for actual database-read errors.
  The maintainer reports native Windows reproduction and verification of
  the shutdown API in issue #519. The additional lifecycle and concurrency
  regressions remain unexecuted here because dependency compilation exceeded
  the available memory; this exact integration still needs runtime and native
  Windows qualification.
- **A two-word search no longer runs out of query fuel on a fragmented
  index (#518).** In cass 0.10.0, Quill 0.3.4 charged the dictionary
  lookups behind each term statistic again for every segment it searched,
  so a query's cost grew with the square of the segment count. On an index
  with thousands of segments, `cass search "git fixture"` spent its whole
  10,000,000-unit budget on dictionary blocks and failed. Quill 0.4.0 (see
  Changed) computes each statistic once per search. A test now runs a
  two-word query over 120 one-document segments under a 40,000-unit budget;
  it fails on v0.10.0.
- **Errors print their remedy in human mode too.** The hint (for example
  "Run 'cass index --full' once…" for a missing index, or the fuel-budget
  remedies) reached only `--robot`/`--json` error envelopes. A human-mode
  error now prints it on a `Hint:` line after the message. That includes
  a mistyped command: `cass export --format json` printed only "Could not
  parse arguments", and now also says which argument is missing and shows
  examples.
- **On Windows, `cass index` no longer fails with "Access is denied" while
  replacing a semantic index.** A semantic rebuild or reconciliation over an
  existing vector index kept its own handles to that file open while it
  renamed the new generation over it, and Windows refuses such a rename:
  `cass index --full` exited 9 with "install complete semantic rebuild |
  Access is denied". The handles now close first.
- **On Windows, a search or the TUI that has the semantic index open no
  longer blocks `cass index` from replacing it.** frankensearch-index 0.4.1
  (a lockfile update) moves a new vector or HNSW file into place with
  `std::fs::rename`. On Windows that uses POSIX rename semantics, so a reader
  keeps the generation it mapped, as on Unix, and the install no longer
  fails with "Access is denied".
- **On Windows, `cass index --semantic --build-hnsw` builds the HNSW graph
  instead of failing every time.** After dumping the graph, frankensearch-index
  flushed the graph and data files through read-only handles, and Windows
  flushes a file only through a handle with write access, so the build
  exited 9 with "failed to sync dumped HNSW sidecar ... Access is denied".
  frankensearch-index 0.4.2 (a lockfile update) flushes them through write
  handles.
- **`cass index` hashes the lexical index fewer times.** Opening the Quill
  writer verified (hashed) every segment four times: after recovery, again
  for the orphan witness and for the garbage sweep, and once more for the
  writer itself. frankensearch-quill 0.4.1 (a lockfile update) keeps the
  post-recovery view and judges the other passes against it, so a no-op
  `cass index` verifies the whole index three times instead of six.
- **On Windows, `cass doctor archive-normalize` keeps the drive in its
  plan.** The data directory in the plan's fingerprint and in the printed
  apply command lost its drive: `C:\Users\x\data` became `/Users/x/data`.
  So `C:\x` and `D:\x` produced the same plan identity, and the printed
  `--data-dir` named a path on whatever drive was current. Windows plans
  made by an older binary must be made again.
- **On Windows, `cass index --watch-once` records plain `C:\...` source
  paths.** It canonicalized each requested path with
  `std::fs::canonicalize`, which on Windows returns the verbatim spelling
  `\\?\C:\...`. A session first indexed through `--watch-once` kept that
  spelling as its source path, so search results showed `\\?\C:\...`.
  The watch-once paths, the scan roots matched against
  them and the source-ledger key now drop the `\\?\` prefix whenever the
  plain spelling names the same file, using `dunce`. Long paths and other
  names that need the prefix keep it. A watch-once run and a scan of the
  same session never created a second conversation, because both merge on
  the session's id. Three more places compared the two spellings on
  Windows:
  - `cass sessions --workspace` and `--current` dropped sessions whose
    stored workspace no longer exists.
  - The swarm status asked Agent Mail for a `\\?\C:\...` project key that
    no agent registers.
  - The guard that keeps stale-on-read refresh and the TUI's first-run index
    out of scratch data dirs missed a temp data dir that did not exist yet.
    That last guard missed the same case on macOS, where the temp dir
    resolves to `/private/var/folders/...`.
  Linux is unchanged.
- **On Windows, a stalled `cass index` exits 70 again instead of crashing.**
  After printing the `index-stalled` envelope, the stall abort called
  `std::process::exit(70)`. On Windows that ends the other threads and then
  runs the exiting thread's thread-local destructors. One of them joined a
  worker thread the exit had already killed, panicked, and the process
  aborted with 0xC0000409 ("thread local panicked on drop") instead of the
  documented exit 70. The exit now happens on a fresh thread that holds no
  such state. Linux and macOS are unchanged.
- **`cass index` verifies the lexical index one time fewer per run.** Each
  Quill open hashes every live segment, and the startup check opened the
  index twice: once for its document count and once for the contract check.
  One open now supplies both. A writer's document count also comes from the
  snapshot the writer already verified instead of a fresh reader. On a
  471,594-message test archive with a 678 MB index, a run with nothing to
  index now reads 4.1 GB through the page cache instead of 4.8 GB (disk reads
  unchanged at 703 MB). Most of the remaining work is the Quill writer open,
  which verifies the index four times; frankensearch's main branch reduces
  that to once, and cass needs a frankensearch release to pick it up.
- **`cass index` repairs duplicate `fts_messages` schema rows again instead
  of refusing the archive.** Two pre-index checks counted the duplicate row
  as archive damage, so `cass index` exited with "refusing to index: the
  canonical archive ... is malformed" (exit 9) or "index refused to modify
  an unhealthy canonical archive" (exit 5). The duplicate rows come from the
  search FTS table, which cass rebuilds from the archive, and the regular
  open already removes them. Both checks now let that open repair them; any
  other malformed archive is still refused.
- **`cass index --json` counts reused Claude Code and Codex sessions as
  indexed again.** `connector_summary.<provider>.indexed` counts unchanged
  sessions reused from the source ledger. For Claude Code and Codex, which
  no longer list unchanged sessions before reusing them, the count covered
  only the sessions parsed in that run.
- **`CASS_EXCLUDE_PATHS` now keeps excluded sessions out of the index for
  every connector.** Only the Claude Code, Codex, Codebuff and Pi readers
  consulted the variable. For Gemini, Cursor, OpenCode, Aider and the other
  connectors, an excluded session was withheld from the raw mirror but still
  stored in the database and searchable, and `cass index` exited 0. Even for
  Claude Code and Pi, an entry given through a symlink, a `..` path or a
  relative path was not applied (and on Windows, neither was a
  differently-cased spelling of a directory). cass now drops every
  conversation whose source an exclusion covers before anything is stored,
  using the same rules as the raw mirror: whole path components, a relative
  entry taken from the working directory, and aliases of an existing
  directory resolved on both sides. franken_agent_detection 0.3.8 applies
  those rules in the Claude Code, Codex and Pi readers, which therefore no
  longer read such files at all.

- **A Codebuff chat's workspace follows its `run-state.json`.** Re-indexing a
  chat whose project root changed (a full or incremental run, or
  `cass index --watch-once` on the sidecar or the chat directory) re-read
  the new root but kept the workspace from the chat's first import, in the
  archive and in search. The archive now takes the new workspace, moves the
  chat's analytics with it and rebuilds the lexical index, as it already
  did for Cursor agent sessions. A chat whose `run-state.json` is missing or
  unreadable keeps the workspace it had, and so does a chat seen again
  through another store's path.

- **On macOS, `cass index --watch` picks up new Devin and Shelley messages
  while the app is running.** FSEvents reports a write to a file that stays
  open only when the file is closed, and SQLite keeps its write-ahead log
  open for as long as the app runs, so a commit that touched only the
  `-wal` file was never noticed. The live watch now also checks each
  database and its `-wal`/`-shm` files once per watch interval.

- **Codex sessions compressed to `.jsonl.zst` are indexed (#513).** Codex's
  `local_thread_store_compression` replaces a finished session's
  `rollout-*.jsonl` with `rollout-*.jsonl.zst`. cass found only `.jsonl` and
  `.json` rollouts, so a session compressed before cass first saw it was
  never indexed, while `cass index` still reported success (the reporter had
  20 of 1,609 sessions). franken-agent-detection 0.3.6 (`codex-zstd`) reads
  them, and cass's enrichment pass reads the same decoded text. A compressed
  session keeps the id of its plain form, so a session indexed before Codex
  compressed it is not added again. Compressed files keep the plain file's old
  modification time, which an incremental scan skips, so the first index run
  on this version scans Codex with no cutoff; unchanged files already in the
  index are still skipped. Decoded text is held to `CASS_CODEX_MAX_SOURCE_BYTES`
  (100 MiB by default), and a larger session is reported as over the read
  budget instead of being indexed short.
- **A resumed full rebuild that cannot certify its document count rebuilds
  in the same run (#494).** When a resumed candidate held documents its
  checkpoint never counted, `cass index --full` replayed the rest of the
  archive and then exited 9 at `validate_candidate`, and later runs resumed
  the refused end-of-archive checkpoint into the same refusal. A resume at
  the end of the archive now checks the count before replaying, and a
  resume that is refused after replaying keeps the candidate under
  `.lexical-rebuild-quarantine-*` with the count that failed and rebuilds
  from zero in the same invocation. A from-zero rebuild whose count is
  wrong is still refused. The refusal no longer says "only sees" when the
  reader sees more documents than were counted.
- **Native Codebuff history indexes, and a connector that cannot parse a
  source says so (#511).** Codebuff writes each message's
  `timestamp` as a locale time of day such as "01:15 PM".
  franken-agent-detection 0.3.3 required a full timestamp, so no native
  Codebuff transcript was indexed. 0.3.4 takes each message's instant from
  the `Date.now()` milliseconds in its ID and never guesses a date or zone
  from the time of day. 0.3.5 keeps indexing a store's other chats when one
  transcript does not parse, and the failure names that transcript.
  Separately, every connector scan that failed on
  content was reported as `unreadable-source` with "check permissions",
  naming cass's own data directory. It is now `unparseable-source`, not
  retryable on unchanged bytes, at the connector's scan root. I/O failures
  stay `unreadable-source` and locks stay `source-locked`.
- **`cass schedule` no longer reports a failing index run as lock contention
  (#509).** Every exit 7 from the index step was reported as "another index
  run already holds the index lock; skipped this cycle". That included a
  canonical database that kept failing with `BusyRecovery` while no other
  process held the lock, so a permanently failing schedule looked like a
  benign skip. The step now claims lock contention only when the child
  reports another index run holding the lock. A busy database is reported
  as such, with the child's error message, and an exit 7 without a message
  claims no cause.
- **`cass index` keeps committing after another tool reads the archive
  read-only (#509).** With fsqlite 0.4.6, a stock SQLite read-only query on
  an archive whose WAL was empty left a WAL-index header the old writer
  could not accept. Every later `cass index` then failed with
  `BusyRecovery` until the `-shm` file was moved aside. cass now builds on
  frankensqlite 0.4.9 (tag v0.4.9, `1eacdbe0`), which accepts that header.
  `frankensqlite_compat_gates` reproduces the sequence: cass write,
  checkpoint, stock read-only query, three cass commits. It fails on 0.4.6
  and passes on 0.4.9. 0.4.7 was skipped because of its read-only
  regression; 0.4.9 contains that fix.
- **`cass doctor` repairs a 0.6.24-era archive with the #434 autoindex
  signature in place (#503).** The engine repair for the missing FTS5
  shadow autoindex ships in frankensqlite 0.4.9, so doctor now offers it.
- **Doctor run-history verbs parse as documented.** `cass doctor ls`,
  `undo`, `diff`, `explain`, `watch`, `capabilities` and
  `gc --before <ts>` are what `cass robot-docs` documents. They failed with
  "unexpected argument"; they now map to the doctor flags and the mapping
  is reported on stderr. `cass search --help` no longer points at the
  nonexistent `cass models --list`.
- **Health points quarantined conversations at a command that lists them.**
  `search_completeness.next_command` in health, status and
  `search --robot-meta` sent agents to `cass diag --json --quarantine`.
  That command inventories derived assets and never names a conversation.
  It now points at `cass quarantine list --json`. That list gains a `status`
  grouping by cause, version and retry eligibility, with `retryable_now`
  and a next command. The next command is `cass quarantine retry --json`
  only when a retry can help: a row whose source file is gone does not
  count.
- **`cass quarantine retry` recommends the command that applies its plan.**
  After a dry run it recommended `cass index`, a whole-archive rescan that
  retries only index-ingest OOM records. It now recommends
  `cass quarantine retry --apply --json` with the same `--max-attempts` and
  `--force-irreducible` options.
- **A conversation the watcher keeps deferring after a bounded-guard NoMem
  backs off (#510).** Every watch tick re-ran the batch split, the solo
  retry and the deferral for it, holding a core for hours and writing
  hundreds of MB of identical warnings. A deferral is now counted and
  retried after 1 minute, doubling to at most 1 hour. The warning repeats
  on the 1st, 2nd, 4th, 8th... deferral and names `FSQLITE_PAGE_BUFFER_MAX`.
  `cass quarantine list` shows deferred conversations, which are still
  never quarantined. `cass status` and `cass health` report their count as
  `ingest_quarantine.deferred_conversations` and name them in `warnings`;
  human `cass status` prints the same warning. A clean later batch also no
  longer advances the watch watermark past an earlier deferred one.
- **The quarantine warning no longer calls every quarantine irreducible.**
  `status` and `health` said quarantined conversations followed an
  "irreducible ingest OOM", but each entry carries retry eligibility and a
  retry can help. The warning now points at `cass quarantine list --json`,
  which says whether it can.
- **An interrupted expected-docs scan resumes (#381).** On a large archive
  the first noise-adjusted document count could outlive a caller's
  timeout, and the next run started over. The scan now saves its position
  every few seconds and continues from it if the archive has only grown
  since. It also reports activity to the stall watchdog. `cass status
  --json` and `cass health --json` show the saved position under
  `rebuild.expected_docs_scan`, and human `cass status` prints it as a
  "Coverage scan" line, so a timeout-wrapped caller can see it advance.

### Changed

- **Robot-mode argument errors use the standard error envelope.** A flag
  or argument error with `--json` or `--robot` printed a top-level
  `status: "error"`, a string `error` and `kind: "argument_parsing"`,
  unlike every other failure. It now prints
  `{"error": {"code": 2, "kind": "usage", "message", "hint",
  "retryable": false, ...}}`, the envelope an invalid `--since` already
  used, with `detail`, `examples`, `hints`, `common_mistakes` and
  `flag_syntax` inside `error`. Scripts that read the old top-level fields
  need updating. Examples now follow the subcommand that failed
  (`cass models install --json` and `cass stats` used to be offered
  `cass view` examples), and when that subcommand is known the hint names
  its `--help`. Errors from `cass archive` commands now include `hint` as
  well, `null` when there is none.
  GOLDEN-CHANGE: new `robot/parse_error_envelope.json.golden`.

- **`swarm lint`, `evidence`, `proof-debt` and `failure-patterns` read the
  live repository.** Outside fixtures they reported every provider as
  `live-provider-unimplemented` and found nothing. They now share the live
  Git, Beads, RCH, Agent Mail and health collection that `swarm status`
  uses.
- **The TUI's Swarm tab reads that live collection.** It used to show a
  placeholder with every provider "not wired yet" and every count 0.
  Entering the tab now starts one background read, `r` reads again, and a
  count whose provider could not be read shows `?` instead of 0.
- **franken-agent-detection 0.3.10 (from 0.3.8) changes what is indexed.**
  0.3.10 is 0.3.9 plus the shutdown hook of the #519 fix, and 0.3.9
  carries these connector changes. cass now indexes Qwen Code's native
  JSONL sessions and Cline's native task directories. Gemini histories are
  replayed the way Gemini CLI writes them: earlier versions of a reply are
  no longer kept as separate messages, and turns that hold only thoughts or
  tool calls are kept. Copilot CLI sessions are indexed only under
  `copilot_cli`, no longer also under `copilot`. A transcript that fails
  partway through a read is dropped instead of being indexed as complete.
  An invalid `CASS_EXCLUDE_PATHS` entry (one that cannot be resolved, or a
  relative entry with no usable working directory) is now an error from the
  Claude Code, Codex and Pi-family readers; it used to mean "no
  exclusions". The first index run with the new build re-reads sources that
  are already indexed, so existing Gemini, Cline and Copilot CLI sessions
  change then.
- **frankensearch 0.7.1 / frankensearch-quill 0.4.0.** This is the first
  main-branch quill release after the 0.3.4 hotfix, and it keeps that
  hotfix's grammar, union and date-filter fixes. Snapshot segments are
  verified concurrently on open, which shortens the per-search
  verification #501 measured; every segment is still hashed. Snippets are
  built only for returned hits. The CASS index schema is unchanged, so the
  upgrade does not rebuild the lexical index.
- **`cass sources doctor` checks sources.toml itself.** It now reports a
  missing `rsync`/`scp`, an interrupted setup and leftover
  `.sources.toml.tmp*` files as `config_validation`. Validation errors make
  it exit 1.

### Performance

- **Small incremental runs do less work that grows with the archive
  (#539).** Two `cass index --semantic --embedder minilm` runs that added
  4,908 and 1,631 passages spent an estimated 45 s and 35 s on work
  proportional to the existing archive. Three of those costs are removed:
  - counting the appended messages the lexical index must take no longer
    runs a separate `DISTINCT` query, which FrankenSQLite 0.4.12 evaluates
    by rewinding the messages table; the rowid-bounded stream the run
    already reads now counts them;
  - lexical segment counts come from the writer's verified snapshot
    instead of a freshly opened reader, and each open verifies every
    segment;
  - publishing a semantic delta no longer loads the embedding model again
    to learn its identity and dimension, and counts live vectors without
    building sets of every document ID.

  End-to-end timings after these changes have not been measured.

- **A full semantic build embeds in bounded batches.** A full build in
  `cass index --semantic` collected every passage, and then every
  embedding, in memory before writing the vector index. It now streams
  passages from one read snapshot in batches of at most 512 passages or
  1 MiB of text (a single larger passage is allowed) and writes each
  embedded batch to an unpublished index that is published only after the
  whole build validates. The model, vector writer and database still
  allocate outside that bound. A build that finds nothing to embed now
  replaces stale vectors with an empty index, and
  `cass index --full --semantic` no longer skips the build because an old
  watermark says the archive is covered.

- **A build that differs only in its version number keeps completed-source
  reuse.** Unchanged sources are skipped only while the binary's ingest
  contract matches the one that recorded them, and the contract hashed
  `Cargo.toml` and `Cargo.lock` whole, so bumping the release version made
  the next `cass index` reparse every source (and invalidated the semantic
  replay cache, which uses the same contract). The package's own version is
  now left out; dependency versions, sources, features and code changes
  still count. The new contract itself invalidates once, so the first index
  run on this release reparses every source.

### Known open at release

- `indexer::tests::gh515_targeted_watch_once_finishes_admitted_batch_after_stop`
  is red at this release: a targeted `--watch-once` run that is asked to stop
  right after admitting its batch stores 2 of the 4 expected messages. The
  test is new since v0.10.0 (544b7a76) and is tracked on 362yj (#515).
- Two `daemon_client_integration` tests of SIGTERM during cross-process
  writer contention are red, as they are at e5a2e9e1
  (`gh515_sigterm_cancels_contended_migration_before_native_busy_timeout`,
  `gh515_sigterm_bounds_contended_engine_open_and_recovers_with_resident_daemon`).
  While another process holds the database writer, FrankenSQLite's
  busy-retry loop does not observe cancellation, so the signal can wait for
  the 5-second busy timeout or forced exit (frankensqlite#524, tracked on
  0m49m). The rest of the lib suite and the gated integration targets pass
  at the release commit.
- #538 stays open until the `cass index --watch` repairs above are
  confirmed on the reporter's machine; the original stall has not been
  reproduced. #458 stays open: background runs extend an existing semantic
  index but never build one, so an archive without one still needs a single
  `cass index --semantic` (or `cass models backfill`).
- The strict whole-file UBS scan is still red, as at v0.10.0 (5v57k).
  Compared with v0.10.0 over the 469 source files changed since (pinned
  runner 5.4.4, static rules), it reports 174 critical findings those files
  did not have: 171 are in test code (test files, `#[cfg(test)]` modules,
  `#[test]` functions) or in development scripts and experiments that are
  not built into `cass`, and 3 flag `==` on values that are not secrets (a
  socket peer's uid, a content digest, an exclusion-policy signature). The
  three commits on top of e5a2e9e1 add no critical finding to the files
  they touch, and no warning outside the tests they add.
- `cass index` defers a source that another process still has open for
  writing, and finds those processes by inspecting their open files. It
  stats each session-log-named file (`.jsonl`, `.json`, `.claude`) that a
  process holds open for writing. If that file is on a network or FUSE mount
  that has stopped answering, the run waits on the mount until it answers or
  the stall watchdog ends the run. v0.10.0 did not look at other processes'
  files. Other files on such a mount are not examined: the census fix on top
  of e5a2e9e1 stopped following them (tracked on 594o2).
- The Windows binary is cross-built (`cargo xwin`). After tagging, it was
  run on Windows 11 x64: a targeted index of one session, then status,
  health and search, all as expected. A full index of a real archive was
  not run on Windows.

### Dependencies

- FrankenSQLite (`fsqlite` family) `=0.4.6` -> `=0.4.12` (#516, #509),
  frankensearch 0.6.1 -> 0.7.1 (quill 0.3.4 -> 0.4.1, index 0.3.1 -> 0.4.2),
  franken-agent-detection 0.3.3 -> 0.3.10, `dirs` 7 only (6 dropped from the
  lockfile); `dunce` and `zstd` become direct dependencies.
- franken-agent-detection is pinned to a git revision (6b337ba4), not a
  crates.io release, so this version is not published to crates.io.

## [v0.10.0] -- 2026-10-01

### Added

- **`cass doctor --repair-leaked-pages` frees leaked archive pages in place.**
  Pages that leave the freelist without entering a tree fail the engine's
  `integrity_check` with `page N is never used`. frankensqlite's one-time
  migration frees them once per archive, but later leaks stayed, and doctor
  offered no plan for them. The new surface frees them only when they are
  the only damage: the engine walks every tree and the freelist before it
  looks for unowned pages, so any doubled reference or malformed page is
  reported first and refused (exit 5 `data-corruption`). `--dry-run`
  classifies the archive; `--yes` holds the index-run lock, backs up the live
  bundle as a `leaked-pages-repair` backup that `cass doctor backups
  verify|restore` accept, frees the pages, and requires a clean
  `integrity_check` with unchanged conversation and message counts. The
  read-only `cass doctor --json` routes a leak-only failure to it.
- **Robot search says why the automatic wildcard retry did not run.** A
  sparse lexical result is retried as `*term*`, but only on indexes of at most
  10,000 documents (`CASS_AUTOMATIC_WILDCARD_FALLBACK_MAX_DOCS`) and not for
  zero-hit queries with a token over 16 characters. On a typical archive the
  retry was therefore skipped with nothing in the output to say so. `--robot-meta`
  now reports `_meta.wildcard_fallback_skipped`: `index_over_automatic_limit`,
  `automatic_retry_disabled` (cap `0`) or `long_query_term`, or null when the
  retry ran or did not apply.
- **Robot search echoes how the query was grouped.** `_meta.effective` gains
  `query_structure`, the operand grouping the lexical engine applies with
  every compound group parenthesized (`a OR b c` reads as
  `a OR (b AND c)`), and `query_recoveries`, the parentheses it recovered
  instead of rejecting. Until now only `--explain` showed the grouping.
- **`cass pack --json` echoes what its search ran.** Its `_meta.effective`
  carries the same object as `search --robot-meta`: the database path and
  what chose it, the resolved time window, the parsed filters, the query
  grouping and the argv auto-corrections. Pack's own `query.filters` was
  always empty, so a pack gave no way to check the filters it applied.
- **`CASS_RAW_MIRROR=0` turns raw-mirror capture off (#506).** `0`, `false`,
  `no` or `off` stops copying session source files into `raw-mirror/v1/`, so
  a `cass mirror prune` is no longer undone by the next index run. Indexing
  is unchanged, and existing captures stay until they are pruned. Doctor
  reports `raw_mirror_capture_disabled` as the operator's choice rather than
  a fault: a file its provider later deletes survives only in the archive
  database (e0213341).
- **An empty search filtered to one workspace says why.** `--workspace` is
  matched exactly, so a trailing slash, a case difference or a moved checkout
  returned zero hits that read like "nothing matches". When such a search
  finds nothing, cass checks the indexed workspace paths and probes the query
  once without the filter, within the remaining robot budget. Robot output
  carries `zero_result_diagnosis`: the verdict, ranked candidate workspaces
  and a suggested rerun (31eb05e1).

### Fixed

- **An index run that rebuilds the lexical index no longer drops the
  conversations batched around a giant one.** When a run rebuilt the index
  inline (a missing or replaced index, without `--full`) and one batch held a
  conversation large enough to persist in slices (37675c69), only the
  conversations in the batch's last part were indexed. Ordinary conversations
  before the giant one, or the giant one itself when ordinary conversations
  followed it, were stored but never searchable, and `cass status` stayed
  stale until a `--full` rebuild. Only the giant conversation's earlier slices
  now skip the lexical replay; its final slice replays the whole conversation.
- **`cass pack` redacts its `_meta.effective` echo.** The new echo of what the
  pack's search ran (raw query, query grouping, database path, workspace
  filters) bypassed the strict redaction the rest of the pack applies, so a
  secret or a home-directory path in the query came back verbatim there.
  Every string in it is now redacted and counted like the rest of the
  envelope.
- **`zero_result_diagnosis` no longer explains a page past the last hit.** A
  `--workspace` search with `--offset` beyond its matches returned an empty
  page that was diagnosed as "the workspace has no match" next to a nonzero
  `total_matches`. The diagnosis now requires the search itself to be empty.
- **`cargo fmt --check` is clean again** on the lexical reconcile code
  (baeaf43c).
- **OpenCode 2.x sessions are indexed (#504).** franken-agent-detection
  0.3.3 reads OpenCode's `session_v2` and `session_message` tables, so
  sessions stored only there are no longer skipped. A session migrated from
  1.x is indexed once, not twice (6d75777e).
- **`cass pack` says why it used lexical evidence (#507).** A default pack
  reported `fallback_mode: "lexical"` with no cause, even when direct
  semantic search worked. Pack selects evidence lexically, so the fallback is
  by design. `realized.fallback_reason` now carries the typed cause
  (`pack_enrichment_unavailable`, with the same codes as search's
  `_meta.semantic_fallback_reason`). A fallback that arrives without a cause
  is flagged `semantic_fallback_reason_unreported`. The recommended action
  no longer suggests installing a model that would not change the result.
  An explicit `--mode lexical` pack reports no fallback (ae2c0cc2).
- **`sources setup --tailscale` skips Mullvad exit nodes (#505).** Automatic
  discovery probed Mullvad exit nodes as SSH hosts. Peers tagged
  `tag:mullvad-exit-node` or under Mullvad's DNS suffix are now excluded
  before probing, and a resumed setup refreshes an unfinished peer list
  instead of replaying the unfiltered one (3a48d211).
- **`cass index --watch-once` sees commits that exist only in a SQLite
  source's WAL (#502).** With an OpenClaw writer held open and autocheckpoint
  off, a new message lands only in `openclaw-agent.sqlite-wal`. A targeted
  watch-once on the database or on its `-wal` compared only the main file's
  mtime, exited 0 and read nothing. It now checks the WAL too (b4206781).
- **Codex rollouts above 100 MiB index again when
  `CASS_CODEX_MAX_SOURCE_BYTES` allows them.** franken-agent-detection 0.3.1
  capped its rollout reader at 100 MiB regardless of the cass policy. cass
  now hands the reader its resolved budget (1fc07269). A rollout over the
  budget is reported as `source-over-read-budget` with its own path and the
  setting to raise. The previous report blamed the cass data directory and
  suggested checking permissions (c7c67ef6).
- **A giant conversation is persisted in bounded slices.** A conversation
  over 16,384 messages or 32 MiB of content is written as consecutive
  transactions and lexical updates. It used to be one transaction and one
  batch, with memory growing with the whole conversation. On a machine
  already swapping, a 1 GiB Codex rollout's persist outlived the index
  watchdog (exit 70) (37675c69, fb195d0d, acccf050, 81f14db8).
- **Index runs on large archives stop dying at startup and at the end.**
  Counting the conversations touched since the last run joined every message
  row, content included: 25+ minutes at startup on an 8.3M-message archive,
  and a watchdog kill (exit 70) after ingest had finished. It now reads a
  rowid range of the new messages (95b8e91d).
- **The one-time legacy analytics rebuild no longer loads the whole archive
  into memory.** An archive writer's point lookups and a table-existence
  check each made the engine read every page of the file. On a 16 GB archive
  copy the token-rollup stage went from 17.3 GB to 1.1 GB (3c8b35e9,
  0871c89d, 15248979, 9c830c01).
- **`cass status` reports the memory limit the process runs under (#496).**
  The topology planner read host RAM even under a cgroup limit such as
  `systemd-run -p MemoryMax=16G`, and sized caches for memory the process
  could not use. It now uses the same cgroup-aware probes as the indexer
  (71759163).
- **Logical archives from v0.9.0 (schema v21) and v20 restore into the
  current schema again.** Schema v22 (`forgotten_sources`, for `cass forget`)
  broke `cass archive import --allow-compatible-schema`: the only reviewed
  bridge was v20 -> v21, so both older versions were refused. The reviewed
  bridges are now v20 and v21 -> v22. The archive's canonical tables must
  match the current schema apart from `forgotten_sources`, which is created
  empty as an in-place upgrade creates it. An old archive that carries that
  table is refused, and so is a later identical retry onto a destination
  where it gained rows. Receipts name the mode: `reviewed_v20_to_v22` or
  `reviewed_v21_to_v22`.
- **`cass status` no longer calls a retired FTS shadow a pending repair
  (#495).** Over `CASS_FTS_SHADOW_MAX_MESSAGES`, the SQL-fallback shadow is
  retired as not viable, and doctor plans nothing more for it. `status`
  still reported `index.fallback_fts_repair.pending: true`, although its own
  detail said "settled state, not a pending repair". It now reports
  `pending: false` with `retired_not_viable: true` and keeps the detail.
  Other markers (a suspended or budget-stopped shadow repair) still report
  `pending: true`.
- **A missing `sqlite3` CLI is named.** The paths that still run the external
  `sqlite3` tool (duplicate schema-row repair, historical-bundle recovery,
  FTS metadata scrub) failed with a bare "No such file or directory" on hosts
  without it. The error now names the missing tool and what needed it
  (2ed4da16).
- **FrankenSQLite 0.4.6: a live B-tree page can no longer be freed and handed
  out again.** Across a WAL generation, the engine could free a page still in
  use and grant it again, the corruption `integrity_check` reports as `page N
  is referenced multiple times`. A concurrent schema change could also build
  an index from a snapshot that missed a peer's rows (e69c1414).

- **Long sessions are searchable past their first 8 MiB.** The lexical
  index capped each conversation's text at 8 MiB in total, so every message
  after that point was stored but never searchable, in rebuilds and in
  incremental updates alike. On one owner archive that was 1,458,931 of
  3,681,541 non-empty messages (39.6%) across 71 conversations. The cap now
  applies to each message on its own (`CASS_LEXICAL_MAX_MESSAGE_CONTENT_BYTES`,
  still 8 MiB). Rebuilds and incremental updates read a long session in
  bounded chunks instead of holding it whole. After upgrading, the first
  `cass index` (a routine, background or scheduled run, on an archive of any
  size) finds an index built under the old cap short of documents and
  rebuilds it once from the database. An index built under the old cap can
  no longer be certified as complete.
- **An open TUI keeps searching after the index is rebuilt.** A rebuild
  (`cass forget`, `dedup --apply`, an agent purge, `cass index --full`, the
  background repair) publishes a new index in place of the old one. A TUI
  that was already open then failed every search with "Keeper generation N
  identifies two different MANIFEST images" until it was restarted. Search
  now notices the new index, opens it, and drops results cached from the
  old one. After a forget, the open TUI stops showing the forgotten
  conversation.
- **The Pages viewer accepts a typed recovery key.** RECOVERY.md and the
  bundle's recovery.html tell a reader who lost the password to choose "Use
  Recovery Key" and enter the secret, but the unlock screen only offered a QR
  scanner, so someone holding only the text `cass pages key add-recovery`
  prints could not unlock. The screen now has a "Use Recovery Key" form that
  sends the typed secret through the same worker unlock path as a scanned QR
  code.
- **Claude Code prompts typed while the agent is mid-turn are searchable
  (GH #500).** Claude Code saves them as `queued_command` attachments, which
  the connector dropped. franken-agent-detection 0.3.1 indexes person-typed
  ones as user messages in transcript order. Sessions indexed before this
  version keep their old rows; `cass index --full` picks up their queued
  prompts. 0.3.1 also honors `CASS_EXCLUDE_PATHS` in the Codex and Pi-family
  connectors (GH #486) and caps session reads while reading.
- **Semantic search comes back after `forget`, `dedup --apply` and
  `sources agents exclude`.** Deleting canonical rows left the semantic embed
  watermark covering them, so every later `cass index --semantic` (even with
  `--full`) took the "nothing new to embed" shortcut and never re-certified
  the vector index: semantic search stayed `semantic-unavailable` for good
  (the v0.9.0 known issue). Because SQLite reuses freed message ids, messages
  ingested afterwards could also be skipped or resolve to the deleted text's
  vectors. Deletions now drop the watermark, so the next
  `cass index --semantic` re-embeds from the canonical rows.
- **Every robot error kind is kebab-case.** The lexical artifact-manifest
  error reported `err.kind` `lexical_generation`, borrowing the quarantine
  `artifact_kind` spelling. It is now `lexical-generation`, and the three
  other borrowed spellings in the typed kind vocabulary moved with it
  (`lexical-shard`, `failed-seed-bundle-file`, `retained-publish-backup`).
  `artifact_kind` in status, diag and doctor quarantine output keeps its
  snake_case values. The kind-taxonomy test no longer exempts underscores.
- **A forgotten session stays forgotten when its neighbors change.**
  `cass forget --apply` deleted the canonical rows, but the next index run
  triggered by any new session in the same directory re-read the forgotten,
  unchanged source and ingested it as a new conversation, bringing the text
  back into search. Forget now records each forgotten source's size and
  modification time (schema v22, `forgotten_sources`), and ingest skips a
  source that is unchanged since then. A source its agent appends to later is
  still ingested again, whole, and its record is cleared.
- **A plain `cass index` finishes a purge that was interrupted.** When
  `forget`, `dedup --apply` or an agent purge deleted canonical rows but its
  lexical rebuild failed or was killed, the deleted text stayed searchable and
  `cass status` stayed stale through any number of incremental runs; only
  `--full` repaired it. The incremental preflight now sees that the canonical
  archive holds fewer conversations than the lexical generation was
  certified against and rebuilds it from the canonical rows.

### Known open at release

- `ann_shards::wal_tests` (3 tests) are still red at this release, as at
  v0.9.0: the fixtures carry a non-native graph sidecar
  (`SidecarNotNative`), tracked on 962e8. The module is unchanged since
  v0.9.0. The rest of the lib suite (7,930 tests) and the gated integration
  targets (`cli_robot`, `bookmarks_cli`, `search_metamorphic`,
  `pages_bundle`) and goldens pass at the release commit.
- `cass index --semantic` reads each conversation whole: 938bf986 lifted the
  8 MiB per-conversation text cap so lexical indexing covers every message
  of a long session, and the semantic batch fetch now inherits that. On an
  archive with a very large conversation (hundreds of MiB of text), a
  semantic pass holds that whole conversation in memory at once. No data is
  lost; a bounded semantic fetch is follow-up work.
- The strict whole-file UBS scan of the files changed since v0.9.0 is still
  red, as the README's dependency source contract records ("strict UBS gate
  ... pending"); none of its sampled critical findings is in this release's
  own changes.

### Dependencies

- `dirs` 6 -> 7 (its only breaking change is Windows `preference_dir`, which
  cass does not call), plus semver-compatible lockfile updates: bloomfilter
  3.0.2, clap 4.6.7, clap_complete 4.6.11, flate2 1.1.10, lru 0.18.5, rand
  0.10.3, rustls 0.23.45, smallvec 1.16.2, thiserror 2.0.21, which 8.0.6,
  xxhash-rust 0.8.19.
- Held back on purpose: the SQLite family stays at `=0.4.6` (0.4.7 regresses
  strict read-only opens; see 0450b116), and FrankenTUI stays at `=0.5.0`
  (0.7.0 removes `ColorProfile` and the `TerminalCapabilities` color fields
  the TUI uses, and turns BOCPD resize coalescing on by default; that port is
  its own change).

## [v0.9.0] -- 2026-09-25

Cargo.toml moved to 0.9.0 on 2026-09-18; the release was cut on 2026-09-25.
This section lists what landed after that version bump; the section below it
covers the work up to the bump.

### Known open at release

These tests were red in at least one release-candidate full-suite run and ship
knowingly. None covers a fix in this release; Beads ids name where each is
tracked.

- Deterministic in every run: `ann_shards::wal_tests` (3 tests) and
  `semantic::unchanged::...tombstoned_vector_image` (FSVI v2 / native ANN
  contract under older fixtures, 962e8),
  `message_topk_integration::wal_exact_large_requests_...` (nohx1), and
  `sources::probe::...share_deadline...` (an optional-command deadline
  assertion in the remote-source probe script; not yet filed).
- `watch_notification_backlog_overflow_...` and
  `gh473_preflight::writer_preflight_contention_regression` (fqt9s): red in
  earlier runs; the watch test's negative control was reworked on
  2026-09-25 (41af9387).
- Run-to-run flakes under host load, each passing when re-run alone:
  `gh477_readonly_openers_recover_only_derived_wal_index` (vpsls),
  `search_service::admission::exact_slot_count_...`,
  `semantic::artifacts::checkpoint_tests::restoring_checkpoint_...`,
  `storage::sqlite::tests::insert_conversations_batched_flushes_large_fts_batches`,
  `search_service::canonical::tests::canonical_batch_...`,
  `regression_behavioral::aider_detect_must_not_scan_recursively` and
  `agent_detection_completeness::devin_file_override_watch_...` (index-busy
  race; 2 of 3 isolated re-runs passed).
- Wall-clock deadline tests in `spec_search_format_contracts`
  (`timed_out_search_trust_projection_is_shed_without_discarding_hits`,
  `timed_out_search_meta_preserves_completed_hits_and_names_metadata_gaps`)
  failed on I/O-saturated gate hosts at the release commit and passed in
  some isolated re-runs; they assert a sub-4.2 s end-to-end budget.

### Changed (contract)

- An explicit `--mode semantic` search whose remaining robot budget cannot
  admit semantic setup or dispatch fails with exit 10, kind `timeout`,
  retryable, instead of exiting 0 with an empty semantic envelope. Lexical
  hits are never substituted. Hybrid searches still demote to lexical with
  `semantic_budget_limited` ([c3ac835a](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c3ac835a)).
- `cass archive` errors have distinct exit codes and kinds: 2 usage,
  5 integrity, 7 busy (retryable), 14 I/O (retryable), 9 other. Every archive
  error used to exit 2 ([0c2cab13](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/0c2cab13)).
- `cass view` / `expand` follow a search hit with `--message-index` (the
  hit's `line_number`, a canonical message ordinal); `--line` addresses only
  a physical JSONL line and no longer substitutes archived content. Payloads
  name `coordinate_space` and `content_source`, and `cass introspect`
  describes them (#493, [5173f7db](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5173f7db), [73995e20](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/73995e20)).
- An index run that could not read a source (for example a rollout with no
  parseable record) keeps what it committed but exits 9, retryable, naming the
  incomplete scan ([80b68f76](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/80b68f76)).

### Fixed

- **`cass index --full` on multi-million-document archives no longer fails at
  `checkpoint_after_fold`** with "posting validation limit exceeded"; every
  lexical fold stays within the per-term posting limit
  (#498, [da06837c](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/da06837c)).
- **The full-rebuild disk check no longer locks a failed large rebuild out of
  its retry.** A failed rebuild's leftover `.rebuild-staging` generation is no
  longer doubled (#496, [149ee210](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/149ee210)) and is now credited against
  the requirement, since the next rebuild resumes into it or clears it first:
  `max(512 MiB, 2*db + 2*lexical - staging)` ([060807c5](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/060807c5)).
- **`cass doctor --rebuild-canonical-fts --yes` settles an oversized FTS
  shadow.** Retiring it is reported as a completed repair (exit 0, not 13),
  an already retired archive is not rewritten, the interrupted-artifact
  cleanup is named, and the repair-pending marker is cleared after a verified
  rebuild so `cass status` stops reporting a pending repair
  (#495, #497, [89e053f3](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/89e053f3), [71b72ed2](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/71b72ed2)).
- **macOS: a wedged `footprint(1)` can no longer stall indexing.** Every OS
  telemetry probe (`footprint`, `ps`, `sysctl`, `vm_stat`, `ioreg`) now has a
  3 s deadline, after which it is killed and treated as unavailable; a
  footprint timeout switches process memory to the `ps` fallback for the rest
  of the run. Before, `cass index` sat at 0% CPU until the stall watchdog
  aborted it (exit 70) ([8c9ba0b0](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8c9ba0b0)).
- **GitHub Copilot Chat history kept only in VS Code's native stores is
  indexed.** Detection now also recognises `workspaceStorage/*/chatSessions`,
  the empty-window and transferred session stores and legacy `state.vscdb`
  sessions; before, the connector was never run for such users
  ([cc16f0aa](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cc16f0aa)).
- **Robot semantic and hybrid searches set up semantics once, inside their
  budget.** The bounded setup worker ran, and then the same setup ran again
  on the main thread: the cost was paid twice, the second time outside the
  budget (and again after the worker had timed out), and that path could
  spawn the warm-model daemon that robot searches must never spawn.
  Reranking under a budget no longer spawns it either. `_meta.effective.daemon`
  reports `use_existing`, `auto_spawn_requested` and `auto_spawn`, so
  `--daemon` on a robot search is visible as requested but not applied.
- **`cass forget` says what it removes and how a failed purge is finished.**
  Its help and README row now state that source files are kept: an unchanged
  source stays forgotten across `cass index` and `cass index --full`, but a
  source its agent appends to later is indexed again, whole. When the lexical
  rebuild fails after the canonical rows are deleted, forget exits 5
  (`lexical-rebuild`) with a `cass index --full` hint. Tests now prove that
  lexical, hybrid and `pack` stop returning forgotten conversations, that
  explicit semantic search fails closed (`semantic-unavailable`) rather than
  returning them, and that a dry run leaves every derived asset
  byte-identical. Known issue: semantic search does not yet recover after a
  forget; `cass index --semantic` (even `--full`) leaves it unavailable.
- **`cass doctor` advertises the exit codes it actually returns.**
  `--emit-capabilities` listed 5 as `concurrency-lost`, but doctor exits 5
  with kind `doctor` when failed checks remain. It never listed 7
  `index-busy` (a repair blocked by an operation lock), and it listed 1, 6
  and 73, which nothing returns. Robot-docs said findings exit 1; they exit
  0, and the payload's `operation_outcome.exit_code_kind` names them. Archive
  export, support-bundle and baseline I/O failures exited 4, which is the
  global network code; they now exit 14 `io` like every other I/O failure.
- **Date-filtered search works on a long-lived index again (GH #499).** Every
  `--days`/`--since`/`--until` search failed with `posting cursor invariant
  failed: Boolean children belong to different segment domains` (exit 9) once
  an incremental run had tombstoned a row in a sealed index segment. The
  engine fix shipped in frankensearch-quill 0.3.2, a hotfix of 0.3.1, and the
  lock now resolves 0.3.4, which carries it, so no re-index is needed. An engine invariant failure is now also
  reported `retryable: false`, with `cass index --full --force-rebuild` as the
  remedy, instead of inviting endless retries.
- **Search no longer strands a missing or unusable lexical index on a large
  archive.** When search needs a repair it will not run inline (the archive is
  over the inline repair budget, or a robot caller faces `checkpoint_incomplete`),
  it starts a detached `cass index --full --background` and names the pid in the
  error hint; a small archive still repairs inline as before. A robot search
  during a first build returns exit 7 `index-busy` with progress at once.
  Previously nothing built the index: an agent's own `cass index --full` died
  with its command timeout and every retry started from zero
  ([76306c0c](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/76306c0c)).
- **`total_matches` is exact up to 5M documents** (was 50k). On a 1M-document
  archive the capped value read 11 for a term with 11,915 matches; exact counts
  cost 0.00-0.11 s CPU there
  ([1ca2503e](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1ca2503e)).
- **Boolean queries follow the documented grammar.** NOT binds tightest, then
  AND (explicit, `&&`, or implied between words), then OR (`OR`, `||`), and
  parentheses group. The engine used to bind OR tighter than AND and read
  parentheses as part of a word, so `a OR b AND c` meant `(a OR b) AND c`
  and `(a AND x) OR b` returned nothing. The lock resolves
  frankensearch-quill 0.3.4, which carries the grammar; the SQLite fallback
  lanes apply the same grammar. `(` groups only at the start of a word, so
  `foo(bar)` stays one term, and an unclosed `(` closes at the end of the
  query. `--explain` and `--dry-run` show the grouping searched in
  `parsed.structure` and warn when parentheses were recovered.
- **`(a OR b) AND c` no longer misses results after an index merge.** On an
  index that `cass index` had merged (every staged rebuild and most long-lived
  archives), a disjunction under a conjunction could silently drop matches:
  the engine's union answered a skip request from exhausted children
  instead of its buffer. Under the old grammar every mixed query such as
  `auth OR login error` took this shape. frankensearch-quill 0.3.4 fixes it;
  the metamorphic search oracle (tests/search_metamorphic.rs) found it, and a
  layout-sweep engine test pins it.

### Performance

- **Secret redaction ~26x faster on real text.** Unicode `\b` in the secret
  patterns forced the regex engine off its DFA for every message containing a
  non-ASCII byte; the patterns now use ASCII boundaries, which redact at least
  as much. Measured 10 → 261-284 MiB/s on 593 MiB of session text, and 9.5x
  more messages ingested per CPU-second in an A/B incremental index on a clone
  of a 2.1M-message archive
  ([ff6d6485](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ff6d6485)).
- **Large incremental catch-ups no longer slow down as they run.** Every lexical
  publish re-verifies all live segments, so it costs time in proportion to the
  whole index. The streaming indexer committed every 5 s and folded segments
  only after the run: a big catch-up re-hashed gigabytes of unchanged segments
  several times a minute and grew one generation past 3,000 segments. Commits
  are now paced by their measured cost (the next waits at least 4x as long as
  the last took, capped at 120 s), and the run folds its small segment tail
  with one bounded merge every few minutes. On a clone of a real archive the
  same catch-up added 5.71M messages in 1 h 50 min instead of 1.76M in 5 h 12 min.

### Through the 2026-09-18 version bump

#### Added

- **Sharded native ANN semantic search.** Semantic retrieval is now served from
  an immutable, owner-backed sharded reader. Complete ordered shard cohorts are
  published and retained together, approximate retrieval routes across every
  retained shard and merges globally rather than per-shard, and a reader keeps
  serving the publication it opened while a newer one is published beside it.
  Exact-owner ANN admission means a shard's vectors are only used by the owner
  that produced them.
- **Exact recovery when the approximate path cannot answer.** Filtered and
  chunk-starved ANN pages fall back to a bounded exact message refill instead of
  returning short results, and chunk-dominated result sets are refilled back to
  whole messages.
- **A daemon that stays answerable while it is busy.** Health, shutdown and
  control-plane requests are served during owned model warm-up rather than
  blocking behind it. Embedding and inference work runs under bounded admission
  with job-scoped cancellation and cooperative batch budgets, jobs report
  truthful controls and exact cancellation receipts, the client transport is
  deadline-owned and nonblocking, and model publication is staged without
  blocking readers. Model contracts are validated and MiniLM quality aliases are
  canonicalized before admission.
- **Transcript pages that stay responsive on large sessions.** Transcript
  sources load lazily with metadata-only deep links, only visible messages are
  hydrated, stale deep links are cancelled, and complete result sets paginate
  under bounded cancellable navigation.
- **Codex freeform session ingest.** Freeform session files are ingested and
  their tool input is searchable, without merging distinct tool calls into one
  another.

- Linux index summaries report physical write bytes across the indexing run,
  including final checkpointing, to help diagnose disk write amplification (#479).
- TUI result grouping cycles with Alt+F and persists in saved views (#464).
- Native backfill can process multiple durable batches with one loaded model.
  Scheduled nightly enrichment uses one worker per tier and carries the
  remaining work budget between batches (#471, #472).
- Long messages produce bounded passage embeddings under the passages-v2
  contract. Search hydrates passages back to their canonical messages (#470).
- Local Shelley and Grok Bot session indexing. Their source containers are
  excluded from raw mirroring; Grok Bot containers are also excluded from
  generated remote-sync sources. Grok Bot keeps its own provider identity
  and native message IDs (#415, #447).

#### Fixed

- Incremental lexical merges combine similarly sized segments, avoiding repeated
  rewrites of a large segment for each small append while preserving merge caps (#479).
- Incremental semantic append validates its base before loading the model,
  embedding new messages, or advancing a filtered-only watermark (#481).
- An explicit index or backfill embedder overrides the environment default in
  both monolingual and multilingual model selection (#480).
- Continuous semantic watch retains pending changes across cooldowns and failed
  publication attempts, then reconciles them against canonical archive content.
- TUI source menus remain visible with more than 65,000 sources, and timestamp
  sparklines handle the full timestamp range without arithmetic overflow.
- Source names reject Windows drive prefixes and alternate-stream separators,
  keeping mirror paths under the configured remote-source directory.
- Trust correlation ignores unsupported repository identifier prefixes instead
  of panicking when commit subjects contain a matching Unicode prefix.
- `view` and `expand` bound context ranges safely even at the largest accepted
  context value, avoiding integer overflow near the beginning or end of a session.
- Index idempotency replay rejects malformed or non-object cached results and
  performs indexing instead of panicking or reporting a false cache hit. The
  first index can also persist its result when the data directory is new.
- Linux release recipes preserve the installer's glibc 2.28 compatibility floor
  with pinned Zig builds and reject binaries requiring a newer glibc version.
- Explicit watch-once paths retain their connector hint when symlink resolution
  leads to a directory without a provider marker (#478).
- FTS shadow recreation applies the configured message limit even when no
  prior not-viable marker exists (#476).
- Ordinary read-only archive opens can request recovery of a stale derived
  WAL index. Strict diagnostic opens remain non-mutating, and recovery must
  acquire the native locks without changing the database or WAL (#477).
- Index writers default to a 10 ms inner busy wait, retaining bounded
  transaction retries and the explicit timeout override (#473).
- Large single-conversation batches redact messages across bounded worker
  chunks while retaining message order and progress heartbeats (#474).
- ANN sidecar presence no longer claims native readiness. Status, health and
  doctor distinguish absent, uninspected and present-but-unverified assets.
- Doctor's model-install recommendations use supported command-line options.
- Native model selection and admission happen before writable backfill storage
  is opened; supported MiniLM aliases resolve to their explicit model (#467).
- Raw-mirror blob capture caches persist across processes and are pruned by
  the selected source (#461).
- Remote synchronization recognizes openrsync transfer counts when deciding
  whether local reindexing is needed (#468).
- Watch failures retain lexical replay debt instead of losing unfinished work.
- Source-configuration backups use exclusive file creation and bounded
  collision retries, preserving an existing destination or symlink target.
- Fleet setup retains resumable progress while its final sync is pending,
  including after a failed sync or JSON-mode deferral.
- Fleet auto-discovery excludes Muse's authentication file and configuration
  directory from generated sync sources while retaining its session data.
  Existing source configurations are unchanged.
- Devin incremental scans retain messages committed within the watermark's
  whole second. WAL-only appends and replay preserve message identity (#449).
- Codebuff message revisions replace stale searchable content while preserving
  canonical message identity; replay does not duplicate messages (#423).
- Pending OMP analytics repair appears in status, validation and doctor.
  A full, unscoped analytics rebuild completes all affected projections;
  scoped repairs retain the pending state. Analytics mutations share the
  data directory's maintenance lock with indexing (#413, #426).
- Interrupted indexing can resume from durably completed source files. Reuse
  checks the parser build contract and source observations, so changed files,
  changed parsers and incomplete sources are parsed again (#426).
- Indexing handles SIGINT and SIGTERM through its progress loop, stops at
  supported durable checkpoints, and returns a retryable interrupted result.
- Legacy analytics repair commits bounded message batches and retains a resume
  cursor. Cancellation preserves completed work, and progress identifies the
  analytics phase in message units. Initial clearing of ordinary rowid tables
  is also batched; unexpected `WITHOUT ROWID` layouts retain the transactional
  fallback. These bounds do not cap total process memory (#413, #426).
- `stats` reports storage failures as errors instead of successful zero counts.
  Empty archives and unmatched source filters still return real zeros. Agent
  and workspace ordering remains deterministic; large-archive latency and
  memory requirements remain open (#452).
- Explicit Prime watch requests keep the selected file scope and classify
  `.prime/agent/sessions` correctly (#388).
- Current-schema archive opens avoid the engine's whole-database hydration
  path for already migrated archives, retaining required migration and schema
  repair checks (#443, #450).
- Semantic backfill rebuilds the known legacy hash-vector format. On Unix,
  unchanged completed backfills can skip canonical replay and publication;
  the cache checks archive, WAL, vector and producer identity, and changes
  still trigger reconciliation (#458).
- `sources reingest --source` restricts ingestion to the selected remote
  mirrors and rejects unknown names even when mixed with valid names. Reingest
  preserves local scan watermarks, so later ordinary indexing still discovers
  local history. Mirror previews no longer open the database before the index
  lock, and mirror lookup uses the same configured path keys as sync, including
  a bare `~` (bead `av59c`).
- The private fleet test harness resolves its artifact directory before
  checking repository containment. A `TMPDIR` symlink into the checkout can no
  longer place the private inventory there.

## [v0.8.0] -- 2026-09-10

### Known open at release

Two tests are red on this tree and are shipped knowingly; both are reporting
defects, not indexing or search defects.

- `swarm_proof_debt_cli_prioritizes_and_suppresses_debt`. The swarm evidence
  redactor's `absolute_path_with_spaces` rule excludes quotes and newlines from
  its character class but not spaces, so once it matches a private path it
  consumes the rest of the line. On a proof whose recorded shape is
  `rch exec -- env CARGO_TARGET_DIR=/data/tmp/cass-proof cargo clippy
  --all-targets -- -D warnings` the output is
  `rch exec -- env CARGO_TARGET_DIR=/data[REDACTED_PATH]` -- the path is hidden
  and so is the command. The proof-debt classifier keys on `cargo clippy`
  without `cargo test`/`cargo check`, so it can no longer see the shape it is
  meant to flag and the `incomplete-proof-command-set` debt goes unreported.
  This is over-redaction with information loss rather than a privacy hole. The
  fix is a redaction-engine change, not a pattern tweak: a space may only
  continue a path when the following token still looks like a path, and Rust's
  `regex` has no lookahead to express that, so it has to move out of the
  pattern. Left for a change that can be reviewed on its own. The operations
  dashboard hit the same rule and is fixed below, because there the command had
  already cleared a strict allow-list.
- `timed_out_search_returns_before_slow_operation_and_names_shed_sections`. The
  scoped search-timeout retry advice is mid-flight work whose own tracker entry
  is still open; the surrounding behavior -- the retry preserving database,
  filters, time bounds and pagination -- is in this release.

Two further tests are order-dependent rather than broken --
`search_cursor_manifest_marks_rebuilding_generation_best_effort` (a concurrent
index run makes a parallel search exit `index-busy`) and
`devin_cli_indexes_searches_and_reopens_without_duplicates`. Both pass when run
alone; neither indicates a product defect.

Indexing, archive diagnostics, answer packs, maintenance commands, and dependency
updates from the reality-check bridge work. Existing archive corruption and
mixed-engine concurrent-WAL safety remain outside this release's repair claims.

### Delivered capability and evidence

**Maintenance commands and indexing.** Bookmarks and encrypted Pages key
management are reachable from the CLI. Targeted lexical reconciliation repairs
one conversation, while resume reconciliation and maintenance heartbeats make
interrupted indexing easier to recover and diagnose. Representative commits:
[bookmarks](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b4b792899803300f5202c83c03aa12b991384221),
[single-conversation reconcile](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/20970d4d00bfb45a5f45d43b19978c49a9074b6c),
[maintenance heartbeats](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/81ea0649c588972ece48c9a05584d9b4ddf7b837),
and [Pages keys, diagnostics, and installer changes](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5f05938484b7613cb531088453f43e94c4d4b9ec).

**Connector and semantic reliability.** Muse sessions gain an adapter; remote
probe/install commands use file-backed stdin; interrupted Pages publication
recovery takes the output lock. ANN descriptors no longer depend on FSVI WAL
identity, and zero-norm hash embeddings recover to usable vectors. Representative
commits: [Muse](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9a1da8e95008038a37aa5edb082ab820f238b2a1),
[remote stdin](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fb8d93a48b0cf83a98ea973b4c427878da831a38),
[Pages recovery lock](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b0e1f216b76704b88e7e3e49baead24e9a42cf0f),
[ANN identity](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/59aab8926e9d0815360793fbe9864e47ab6c4b7b),
and [hash-vector recovery](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3375db2375d1966229d25a55adcb132a5f5c92e5).

**Archive pressure and truthful readiness.** Background refresh backs off after
failed attempts, derived FTS work has time/message limits, and final WAL
checkpoints have deadlines. A matching archive fingerprint covers age-only
staleness; missing proof remains unknown, and deferred integrity checks say so.
These changes bound CASS's work and reporting; they do not certify recovery of
an already damaged archive. Representative commits:
[refresh backoff](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2651e3631441bb06c9e77ad41f9069bc14bcf39c),
[FTS budgets](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f5625f734dfbd095054c1b8157c7beb26641e23a),
[message-count limit](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f5a7c0ec64f8535b36db0652d27cd702150365eb),
[checkpoint deadline](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b06ba9d0ec16eab6b559231d5210b3d1511fab64),
[age-only staleness](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6a3985356b4a4739230d469cb19c48f31ec034ee),
and [deferred integrity status](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/63d472934856de7154680f3439b904852353029a).

**Answer-pack contracts and path isolation.** Packs verify citations against
ingested redacted text, bind IDs to verified spans, preserve literal excerpts
in Markdown, and admit output against its serialized token budget. Explicit
field/skill-content controls join those contracts. Full indexing ignores saved
incremental cutoffs, and model backfill resolves archive and asset overrides
together. Representative commits:
[serialized budget](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8ac7ee2b7018c08cc23f9999d3e37b62a0b542ad),
[citation verification](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/73ad6e5a51352d78dab52c88b6934ec65404a99d),
[pack controls](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ce2b00896470ce5982b855c56c62b32e1bbec9d6),
[full-scan cutoffs](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aba176bab4157d8b185ffe08b17f3dfb227f2b01),
and [backfill paths](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bcaaf31a0bf3412f2d2891783004e062382dbb1e).

**Engine and connector adoption.** The complete FrankenSQLite family reaches
0.3.18; FrankenSearch 0.4.3/Quill 0.2.3 uses receipt-aged segment collection;
Asupersync 0.4.10 supplies its runtime API. Franken Agent Detection 0.2.3 expands
Antigravity/Claude discovery, and CASS routes enabled adapters through watch and
quarantine retry paths. Representative commits:
[FrankenSQLite](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3babc08bc550f3137041fd13e5db87f722cbd3a4),
[FrankenSearch](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6fb902063b56be2e9cbe9e29ef7b176ce7133a7e),
[runtime and connector routing](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/257204c8d27d21fdca860bb6e79ad5d58cc29a69),
and [recovery identity quarantine](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b8e233735fd00fbcae05685d1d0752e6c2d6d280).

**Incomplete search generations and merge memory.** The latest main change
compares the live Quill document count with the completed checkpoint, reports
a severely depleted generation as `hollow`, and refuses to certify it at the
end of indexing. Merge planning charges both input bytes and the covered
document-ID range against a 1 GiB default output estimate. This bounds planned
merge outputs, not total process RSS. See the
[implementation](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6b2ab22d30892fe6f7762d851477feea0e6f80f8),
[hollow-index report #457](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/457),
and [memory report #456](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/456).

### Workstreams and acceptance

Closed workstreams include
[targeted reconcile (`qhiv2`)](https://github.com/Dicklesworthstone/coding_agent_session_search/blob/dbe940c7d61d33d2f3ac4880e32d39d6fc4b620c/.beads/issues.jsonl#L1688),
[Pages key CLI (`ctigq`)](https://github.com/Dicklesworthstone/coding_agent_session_search/blob/dbe940c7d61d33d2f3ac4880e32d39d6fc4b620c/.beads/issues.jsonl#L1124),
and [persistent fingerprint caching (`nsleh`)](https://github.com/Dicklesworthstone/coding_agent_session_search/blob/dbe940c7d61d33d2f3ac4880e32d39d6fc4b620c/.beads/issues.jsonl#L1595).
The [answer-pack conformance workstream](https://github.com/Dicklesworthstone/coding_agent_session_search/blob/dbe940c7d61d33d2f3ac4880e32d39d6fc4b620c/.beads/issues.jsonl#L369)
and [release acceptance](https://github.com/Dicklesworthstone/coding_agent_session_search/blob/dbe940c7d61d33d2f3ac4880e32d39d6fc4b620c/.beads/issues.jsonl#L878)
remain open at this research snapshot. Landed code and targeted tests do not
mean that every acceptance row, platform, or reporter archive has been verified.

### Added

- `sources discover --tailscale` and `sources setup --tailscale` optionally add
  online tailnet peers using their IPv4 addresses. Matching SSH aliases retain
  their configuration; unavailable Tailscale produces a warning and falls back
  to SSH-config discovery. SSH authentication and host-key checks still apply.
- An opt-in real-SSH fleet test harness accepts an external private inventory
  and exercises discovery, sync, indexing, source-scoped search, replay,
  incremental append, busy-index recovery, and an unavailable source. Raw
  receipts stay outside git; unreachable hosts keep the overall result failed.
- Muse AI sessions can be discovered and indexed through the connector registry.
- Local Devin `sessions.db` ingestion is enabled through FAD's SQLite parser,
  preserving the selected message chain and the `devin` identity. Cloud session
  acquisition remains outside this integration. See [#449](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/449).
- Prime Agent's default session directory is included in Linux/macOS source
  presets and remote probe classification, with its own `prime_agent` identity
  and documented environment overrides. Targeted and configured-root watch
  support still requires the upstream root-admission repair tracked under
  [#388](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/388).
- A targeted, idempotent lexical reconciliation path replaces one conversation's
  search documents from its canonical archive rows without rebuilding the corpus.
- `cass pack --field-mask` selects the existing field projection, including the
  documented `standard` and `full` presets. `--fields` accepts the same presets.
- `cass pack --include-skill-content` explicitly includes skill payload excerpts
  while keeping credential redaction active. Default packs still exclude these
  payloads; privacy metadata reports only skill evidence retained in the output.
- `cass bookmarks add|list|search|remove|export|import` — the bookmarks module the
  README advertised is now reachable from the CLI (exit codes 13 not-found, 14 io).
- `cass search --robot` reports `_meta.lexical_degrade_reason` (`query_fuel_exhausted`)
  when a hybrid query drops its lexical leg instead of failing (GH #441).
- `cass status --json` / `cass health --json` expose `database.db_bytes`,
  `database.wal_bytes`, and `database.shm_present`, read from file metadata only,
  so an untruncated WAL is visible without a shell.
- The exit-70 stall abort now writes the standard error envelope
  (`kind: "index-stalled"`, `code: 70`, `phase`, `stall_elapsed_ms`, hint) on stderr
  before exiting (GH #439).
- `cass analytics rebuild --json` reports `wal_checkpoint` and closes its handle
  through the same checkpointing path as `cass index`.
- Robot/JSON mode prints every argument auto-correction as
  `note: auto-corrected: …` on stderr (stdout stays data-only).
- `scripts/gate.sh`: the blocking quality gate batched into one rch admission with
  per-stage receipts, pinned UBS, and positive test-count requirements. Release
  preparation runs these checks remotely; this release does not use GitHub Actions.
- `cass pages key list|add-password|add-recovery|revoke|rotate --archive <bundle>`:
  key-slot management for exported encrypted bundles over the previously uncalled
  key-management engine; passwords via prompt or `--password-stdin`, never argv;
  `docs/RECOVERY.md` rewritten to the real surface.
- `cass doctor` checks `archive_wal` (an untruncated WAL sidecar above 64 MiB is
  reported with its size; `--fix` checkpoints it and reports pass, blocked, or
  failed truthfully) and `index_segments` (a lexical generation fragmented past
  8× the merge threshold is reported with the incremental `cass index` remedy,
  whose maintenance pass folds it in place).
- `cass index --gc` (GH #453): run the lexical engine's grace-period garbage
  sweep on its own and report the merge-retired segment files and bytes it
  reclaimed (`--json` for automation). Every incremental `cass index` performs
  the same sweep at open; a folded segment file is unlinked only once no
  published MANIFEST generation has referenced it for the engine's 300 s grace
  period, so readers on the previous generation are never broken.
- `cass doctor --json` `storage_pressure.full_rebuild_readiness` reports
  `retired_segment_bytes`, `retired_segment_files`, and
  `retained_publish_backup_bytes` next to the live `lexical_index_bytes`, with a
  note naming the path that reclaims each class (GH #453).
- `cass status --json` / `cass health --json` report `index.segment_files`, a
  metadata-only upper bound on the published lexical segment count.
- `install.sh` probes the host's glibc before downloading a Linux prebuilt
  binary and falls back to build-from-source below 2.38 (proven on Ubuntu 22.04
  and 24.04 containers).
- `cass doctor --fix`'s WAL checkpoint runs under a wall-clock deadline (120 s,
  `CASS_DOCTOR_WAL_CHECKPOINT_TIMEOUT_SECS`); on an archive whose frankensqlite
  writable open loops (GH #382) the `archive_wal` check fails truthfully, names
  the issue and the stock-sqlite remedy, and doctor returns instead of hanging.
  The read-only warning names the same loop shape.
- End-to-end proofs for GH #439 (a slow-but-heartbeating post-publish FTS repair
  survives the stall window; a parked one exits 70 with the envelope), GH #440
  (a force rebuild killed between the staged commit and the checkpoint write
  resumes with a plain `cass index`, no duplicate identities), and GH #441 (a
  40-segment generation is folded by a plain `cass index`).

### Fixed

- The operations dashboard's "next proof" command is runnable again. Every
  dynamic field on that surface went through the swarm path redactor, so the
  one field whose entire purpose is to be copied and executed came out as
  `CARGO_TARGET_DIR=[REDACTED_PATH]` on any host with a matching path root --
  and looked correct on a developer machine that had none. The command is
  rendered verbatim now. It is not a redaction hole: it is only rendered at all
  after clearing an allow-list that rejects every shell metacharacter and then
  admits exactly two shapes, a pinned read-only `cass` subcommand carrying
  `--json`/`--robot` with no mutating flag, or `rch exec -- env
  CARGO_TARGET_DIR=/data/tmp/cass-<suffix> cargo test|check|clippy|bench|fmt`
  -- a path prefix the validator itself hard-codes. Neighbouring free-text
  fields keep the redactor, and HTML escaping is unchanged.
- Fleet discovery keeps `Match` options out of preceding SSH host metadata,
  handles quoted aliases and comments, and retains first-value precedence.
  `--skip-existing` compares connection targets instead of source labels; the
  displayed add-source command uses valid positional and option syntax.
- Setup probes share a bounded budget for optional health, statistics and
  directory measurements, so large archives do not consume the whole SSH
  deadline. Missing measurements remain unknown, and an incomplete index
  inspection does not trigger remote reindexing. On hosts without `timeout`
  or `gtimeout`, setup retains detected paths and skips these measurements.
- Tailscale status output is bounded during pipe collection, with child cleanup
  on collection errors. Null or missing peer address lists are treated as empty,
  so a peer without addresses does not disable discovery. The live fleet harness
  refuses optimized Python runs
  that would disable its checks, protects private initialization errors, and
  compares global and source-filtered content and provenance.

- A pre-scan authoritative lexical repair no longer strands its own run's
  checkpoint. The repair rebuilds the lexical index from the canonical database
  and persists an *exact* completed checkpoint, and the run then continues into
  the incremental source scan --- an ordering unique to this path, since the
  canonical-only full rebuild runs no scan and the post-scan rebuilds run after
  ingest. When that follow-up scan ingested new rows the end-of-run refresh was
  skipped as already-exact, so the checkpoint kept the pre-scan
  `COUNT`/`MAX(id)` content fingerprint: search's fingerprint check reported
  "storage fingerprint no longer matches" and `cass status` reported the lexical
  assets stale until some later run happened to rewrite the checkpoint. The run
  now re-derives its exact canonical totals from the post-scan database and
  refreshes the checkpoint before exiting; the totals matter as much as the
  refresh, because the final refresh consumes them verbatim. Follow-on to
  [GH #457](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/457).
- SSH host discovery uses `CASS_SSH_CONFIG`, matching the transport commands,
  and follows included configuration files with bounded recursion and duplicate
  alias handling. A private configuration no longer yields an empty discovery
  result while direct connections through the same file work (bead `av59c`).
- `sources sync --json` and `sources reingest --json` return one document with
  the nested indexing result. Indexing failures report `status: "index_failed"`
  and retain the nonzero exit code, rather than printing a premature sync
  success and a second JSON document (bead `av59c`).
- Doctor preserves multiple `quick_check` findings instead of replacing them
  with a single-row query error. It inspects every returned row before declaring
  health, bounds displayed diagnostics, and rejects empty or malformed results.
  The same check runs after candidate promotion (bead `9lz4y`).
- Search timeout retry commands retain the selected database, read-only policy,
  agent/workspace/source/session filters, resolved time bounds, pagination,
  semantic options and robot output limits. Both setup and metadata timeouts
  use the same scoped retry; stdin-scoped searches still omit replay advice
  ([GH #422](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/422)).
- Incremental indexing no longer advances a connector's scan watermark after
  a conversation is deferred or quarantined without being persisted. Unrelated
  completed connectors can still advance; a later successful retry saves the
  missing messages without duplicating them. Streaming and batch paths share
  this rule (GH #426). The full per-source resume ledger remains unfinished.
- The primary database writer recognizes the FTS virtual table by catalog
  type instead of requiring a positive B-tree root page. New and appended
  messages now reach an existing fallback search shadow without a rebuild;
  replay remains deduplicated and shadow-size limits still apply
  ([`ca621f9d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ca621f9d2a3d48ffcc18447132ee4e15787ef61a), bead `igh4d`).
- Semantic backfill reuses compatible vectors across intervening ingest and
  compares current document content and provenance before retaining them.
  Missing checkpoint files restart coverage safely; partial repairs revoke
  stale readiness, and publication retains the prior WAL before validating the
  replacement. Backfills share the indexing lock and report real progress.
  Seven storage/vector regressions and a native MiniLM lifecycle pass. The
  native probe covers six documents across seven bounded quality batches,
  intervening ingest, and exact lexical/semantic source identity agreement.
  The reporter subsequently confirmed progress surviving ingest and publication
  of 425,762 quality vectors on the original roughly 547,000-message archive.
  Their maintenance batches still spend about five minutes walking canonical
  identities; this is field-reported correctness evidence, not a throughput win.
  See [the field results](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/458#issuecomment-5604445676).
  See [#458](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/458).
- Watches of an explicit Devin database follow its WAL/SHM events without
  ingesting neighboring databases. Provider timestamps older than filesystem
  events no longer hide later WAL commits. See [#449](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/449).
- Watch mode retains files deferred as actively written and retries them after
  the safety window even if no further filesystem event arrives. Reported
  reindex failures keep those files queued for retry. See [#455](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/455).
- Legacy incomplete lexical checkpoints apply the fallback FTS shadow's corpus
  bound before opening readonly rebuild workers, matching the ordinary indexing
  path. This addresses the restart-path bypass in [#413](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/413),
  without claiming that every archive-scale memory or doctor-open problem is resolved.
- Completed lexical resumes publish exact canonical message counts and replace
  pending fingerprints before returning, including canonical messages omitted
  from lexical search. An ordinary search is no longer needed to repair that
  metadata. See the follow-up in [#440](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/440).
- Doctor distinguishes a queryable FTS table from verified structural integrity;
  a successful query no longer dismisses a structural checker failure as a
  harmless engine difference. See [#438](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/438).
- Introspection describes the emitted rebuild engine-compatibility and orphan
  raw-blob counters. Triage schemas distinguish uninspected sections and unknown
  values when its budget expires, while ordinary status schemas retain their
  observed-value types. The real CLI contract regression includes a minimal
  accepted triage budget; the corrected schema test and all 68 contract goldens
  pass on the remote candidate.
- Swarm trace redaction covers temporary archive paths on Linux, macOS and
  Windows, including configured temporary directories under the user's home.
  It applies full-path redaction before home-prefix shortening. This corrects
  a path leak found by the full suite; the unchanged CLI privacy regression
  and new path cases pass remotely, along with all 64 trace CLI tests. The
  mandatory scanner gate remains unresolved, so this is not release clearance.
- Cursor workspace repair preserves session/message identity and stored token
  and cost amounts while correcting canonical attribution and analytics totals.
  Replay repairs stale analytics without inserting duplicate messages; inconsistent
  rollups cause the transaction to roll back. Storage and real CLI regressions
  pass with an upstream connector candidate whose trusted-workspace parsing is
  not yet published. See [#459](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/459).
- A hollow published Quill generation — one serving a handful of documents
  while its completed rebuild checkpoint, content fingerprint and generation
  manifest all still look right — no longer reads as healthy (GH #457).
  Readiness now compares the live document count from the engine's MANIFEST
  (metadata only, no segment open) against the count the completed checkpoint
  certified: `cass status`/`cass health` report `index.status: "hollow"`,
  `index.hollow`, `index.live_documents`, an `index hollow` error and a
  `cass index` recommendation; `cass doctor check` warns in
  `index_sync` (also when the index serves under 10% of the archive's
  messages); readiness projections classify it as rebuild-now. On the publish
  side, a rebuild's post-publish document-count proof fails when the count
  cannot be observed instead of being skipped, the direct-commit rebuild writes
  the generation manifest before marking its checkpoint completed, and every
  `cass index` run re-checks the served count at its end and refuses to
  certify a hollow generation (a plain `cass index` already rebuilds one it
  finds at startup through the pre-scan sparse-index repair).
- Lexical merge runs are planned under a byte cap (GH #456):
  `CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES`, default 1 GiB, charged with the docid
  hull a Q1-preserving concat merge carries. The end-of-rebuild fold used to
  merge every segment into one and the incremental fold could plan one run over
  a fully fragmented generation; the engine assembles each merge output as one
  in-memory buffer sized to the finished file, so the fold's memory scaled with
  the whole index (GH #453's 6.75 GB single segment). A generation now
  is folded in bounded planned runs; oversized singleton segments are left
  unmerged. The cap controls estimated merge-output allocation, not the total
  RSS of indexing or every engine allocation.
- Route every enabled connector through filesystem watching and quarantine
  retries, including Prime Agent, Kiro, Devin, OpenHands, Goose, Crush, and Hermes.
  The candidate also enables FAD's optional `devin` parser. Dispatch registration
  alone does not establish every provider's watch-root behavior; the remaining
  Prime and Devin watch cases stay tracked in their original issues.
- HTML export and robot diagnostics use specific Prime Agent, Kiro, and Devin
  identities instead of generic provider labels.
- Make the release formatting gate fail when rustfmt aborts or is killed.
- Register the FTS shadow viability startup phase so watch indexing reaches the
  scan instead of panicking during preflight.
- Redact the archive directory inside doctor baseline explanations as well as
  path fields.
- Preserve requested search mode and report skipped optional sections when the
  robot deadline expires during setup. Session-filter resolution now uses a
  bounded, strictly read-only archive query in robot mode.
- Keep `cass --version` parseable as a plain semantic version.
- Extract repository lessons lazily when pack evidence actually references a
  known commit or closed bead, avoiding that work for unrelated evidence.
- Defer pack Git-history traversal until an explicit identifier needs it. The
  deferred lookup uses the HEAD captured when the query's correlation index was
  constructed, so a concurrent commit cannot change its view.
- `cass models backfill` honors `--data-dir` and `--db` when choosing the archive
  and publishing semantic assets, including separate archive/asset directories.
- An old index with a matching archive fingerprint remains ready; age alone no
  longer forces a refresh. Missing timestamps or fingerprint mismatches still
  report the appropriate incomplete/stale state (GH #452).
- Search keeps serving a readable lexical generation when duplicate fallback
  FTS schema rows prevent archive fingerprinting. Schema repair remains on
  the indexing path.
- `cass doctor --recover-from-archive` quarantines a canonical row whose
  identity columns (`agent_slug`, `workspace`, `external_id`, `source_path`,
  `source_id`, `origin_host`) held a non-text value, or whose `source_path`
  was NULL or empty, instead of exporting it under a synthetic identity
  (GH #391). Those values violate CASS's identity contract; their types alone
  do not prove page aliasing or establish which messages belong to the row.
  The row is counted
  (`rows_quarantined` in the JSON envelope and the text summary), listed in
  `sessions` with a `quarantined canonical row` reason and its coercions,
  and paging continues past it; a row whose only coercions are title or
  timestamp columns is still exported and reported under `rows_coerced`.
- Full indexing and deliberate repair scans now ignore saved connector cutoffs,
  so older local sessions are rescanned as requested. Incremental scans retain
  their connector-specific timestamps.
- Search hydrates message IDs using validated integer literals, avoiding the
  FrankenSQLite parameterized-`IN` query shape that could return no message
  bodies even when Quill found matching documents
  ([hydration fix](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6057b8e4ab8768052ae5321ede03413b4cac2e7e)).
- Answer packs verify citations against ingested, redacted source messages,
  bind evidence IDs to the verified spans, and retain the same excerpts across
  JSON and Markdown projections. Whole-message skill and hook injections are
  excluded before truncation. The serialized output must fit the requested
  token budget; an envelope that cannot retain required evidence returns
  `pack-budget-too-small` (exit 2).
- Answer-pack source verification receives its phase allowance after planning
  completes, capped by the remaining request budget. Slow planning no longer
  consumes the citation-check allowance before verification starts.
- The full-rebuild headroom preflight (`cass index --full`, doctor's
  `full_rebuild_readiness`) doubles only the LIVE lexical bytes — what the
  current MANIFEST references — instead of the recursive size of `index/`
  (GH #453). Merge-retired segment files awaiting the engine sweep and prior
  generations under `index/.lexical-publish-backups/` are already on disk and
  are not rewritten by a rebuild; counting them twice refused a rebuild the
  disk could hold (48 GB demanded, 37 GB needed, 43 GB free on the reporting
  archive). The `index_segments` warning and the query-fuel hint name the
  incremental `cass index` remedy instead of the rebuild the shortfall blocks.
- `cass status --json` / `cass health --json` no longer report a lexical
  checkpoint as healthy while search defers repair on a storage-fingerprint
  mismatch (GH #353). The skip-open surfaces (health watermark lane,
  count-less status) now compare the same fingerprint search defers on,
  served from the identity-keyed sidecar cache without ever opening the
  archive — an absent sidecar stays an honest null instead of an
  assumed-good — and the search-side deferral warning names the repair that
  actually runs: `cass index --full` on an archive above the
  incremental-repair size policy, where plain `cass index` defers the same
  repair.
- Stale-on-read auto-refresh no longer respawns a doomed background catch-up
  on every read. On 2026-09-03 a catch-up spawned by an agent's `cass search`
  inherited that session's 16 GB cgroup, crawled the FTS5 shadow write path
  for an hour on a 10 GB archive, was OOM-killed at 14 GB without advancing
  `last_indexed_at`, and the next stale read respawned it. The spawner now
  judges the previous spawn against the index watermark: a spawn the index did
  not outlive counts as a failure (1 h, then 6 h before the next attempt;
  three in a row trip the breaker until any run completes). Surfaced as
  `auto_refresh.outcome` = `backed_off`/`tripped` with `consecutive_failures`
  and `detail` in `--robot-meta`/`status --json`, in `schedule status`, and as
  a `doctor` warning.
- An index run whose inline `fts_messages` shadow writes exceed a budget
  (`CASS_FTS_INLINE_BUDGET_SECS`, default 300 s) skips the shadow for the rest
  of the run instead of crawling for hours: canonical rows and the Quill index
  still land and `last_indexed_at` advances; the shadow (read only by the SQL
  search fallback) is left Partial with the reason persisted for `doctor`. The
  paged shadow repair/rebuild gets a per-page budget
  (`CASS_FTS_REPAIR_PAGE_BUDGET_SECS`, default 120 s) so `index --full` and
  `doctor --fix` stop truthfully at the same engine wall (GH #413,
  frankensqlite#405/#406).
- The `fts_messages` SQL-fallback shadow is bounded by corpus size
  (`CASS_FTS_SHADOW_MAX_MESSAGES`, default 100,000 indexable messages).
  Measured on a copy of a 10 GB, 631k-message archive: fsqlite re-tokenizes
  the whole shadow into memory at every memdb reload after a write
  transaction (frankensqlite#408), 20 GB resident and about two minutes per
  statement boundary before cass has indexed anything, and every later write
  transaction clones it — the actual reason the owner's background catch-ups
  died and spent an hour in `preparing`. Above the bound the index run
  drops the shadow before its first write (deferred-FTS5 connection, nothing
  hydrated), a run whose ingest crosses the bound stops feeding it and drops
  it at finalize, `index --full`/`doctor --fix` refuse to recreate it while
  the corpus is over the bound (nonfatal, reason persisted), and `doctor`'s
  `fts_table` check says the drop was deliberate. Quill is the lexical engine;
  the SQL fallback scans `messages` when no shadow exists.
- `cass doctor --json` reports `reason_code: "integrity_unchecked"` (also in
  `degraded_reason_codes`) when the deep page-integrity probe was deferred, so
  an agent no longer reads a `healthy` status on a large archive as "the
  archive is verified"; `status`/`healthy` keep their fail-count contract.
- Avoid a per-statement FTS savepoint clone in batch inserts (GH #413).
  On the earlier engine, every `INSERT INTO fts_messages` statement was
  making frankensqlite deep-clone the whole in-memory FTS5 table for its
  per-statement savepoint (O(table) per statement, a ~35 GB transient at
  538k rows). The batch insert now skips the statement savepoint; the batch
  transaction remains the rollback boundary. The adopted engine also includes
  the upstream FTS savepoint undo-log fix. This is not a guarantee that every
  reported large-archive stall is resolved.
- Archive recovery pages by `id`, records unreadable IDs and failed message
  reconstruction, and continues when a total-count query fails. Identity-column
  type violations are quarantined as described above; recovery no longer
  coerces those fields into apparently valid session identities (GH #391).
- Antigravity source presets recognize the IDE store (GH #454). The default
  source presets, `cass resume` agent detection, and the docs now cover the
  IDE store `~/.gemini/antigravity/` alongside the `agy` CLI store
  `~/.gemini/antigravity-cli/`. The published `franken-agent-detection` 0.2.3
  probes both roots and keys IDE conversations as `ide/<uuid>`.
  A conversation re-keyed from the bare UUID
  will reuse its existing canonical row by transcript path instead of
  duplicating it.

### Changed
- **Linux release binaries are cross-built with `cargo zigbuild` at a pinned
  `GLIBC_2.28` ABI floor** instead of natively on the release host. A native
  build inherits the host's glibc, and every build host now runs 2.42/2.43:
  `acosf`, `asinf`, `coshf`, `log10f` and `sinhf` picked up glibc 2.43's new
  single-precision libm symbol version, so the binary demanded `GLIBC_2.43`.
  `install.sh` admitted any host at the old `MIN_GLIBC=2.38`, which meant
  Ubuntu 24.04 LTS (2.39), 25.04 (2.41) and 25.10 (2.42) would have installed
  it and then failed at load. `MIN_GLIBC` now reads `2.28` to match the
  measured artifacts, which also restores prebuilt support for Debian 12
  (2.36), Ubuntu 22.04 LTS (2.35), RHEL/Rocky 9 (2.34) and Amazon Linux 2023
  (2.34) -- all of which the old floor pushed to a source build. Verified with
  `objdump -p` and `readelf -V` on both shipped Linux binaries. macOS and
  Windows artifacts are unaffected.
- The lockfile adopts `chacha20` 0.10.2 and `libssh2-sys` 0.3.3; crypto
  vectors, round-trip properties, and the real Docker SFTP fallback passed
  with these patch updates.
- `asupersync` is pinned to crates.io `=0.4.10`, which publishes the
  `Cx::is_cancelled` API required by FrankenSearch 0.4.3.
- `frankensearch` is pinned to `=0.4.3` (Quill `0.2.3`). Segment collection
  clocks the 300 s grace period from each retirement receipt, allowing
  `cass index --gc` to reclaim old folded inputs while newer generations
  continue publishing. This release deliberately **holds** that pin rather
  than taking the newer published `0.5.0` / Quill `0.2.4`: the GC fix
  `cass index --gc` depends on shipped in `0.4.3`, so `0.5.0` adds nothing
  for it, while the two upstream fixes that would justify moving --- the
  corrected `asupersync >= 0.4.10` floor declaration and the live-document
  publication floor that discards a failed replacement ingest instead of
  committing a tombstone-only MANIFEST (the engine half of GH #457) --- are
  on frankensearch `main` and are *not* in `0.5.0`. Taking `0.5.0` today
  would also pull the `frankensearch-rerank` `0.3.0` semver-major and stamp a
  new engine version into every fresh MANIFEST for no correctness gain. cass
  carries its own consumer-side hollow-generation detection either way.
- `franken-agent-detection` pinned from crates.io `=0.2.2` to `=0.2.3`: the
  Antigravity connector probes the IDE store (`~/.gemini/antigravity`) as
  well as the `agy` CLI store, so IDE sessions index without
  `CASS_ANTIGRAVITY_DATA_ROOT` (GH #454); Claude Code detection honors
  `CLAUDE_CONFIG_DIR` / `XDG_CONFIG_HOME` (GH #448); Codex token usage is
  read from real rollouts; Claude tool results are kept as `role:"tool"`
  messages; Cursor/OpenCode mirrors are deduped; the 100 MB scan cap applies
  to every connector; Shelley discovery names the canonical database path
  like scan. The optional `devin` feature is enabled for local store ingestion.
- Upgraded the complete FrankenSQLite family from the `0.3.13` line in v0.7.1
  to registry `0.3.18`. This adds parameterized rowid seeks (GH#415/cass#382),
  read-only WAL byte/timestamp preservation, reader-registration error
  propagation and I/O buffer lifetime fixes. It retains incremental WAL-tail
  folding (GH#382), reserved lock-byte/freelist repair (GH#410), FTS metadata and foreign-write
  visibility fixes (GH#408), incremental FTS segment writes and savepoint undo
  logs, prefix-BM25 ranking fixes, and prepared-read schema-retry cleanup.
  All 20 family crates share the exact pin.
  These fixes do not establish repair of an already corrupted archive, and
  upstream GH#411 mixed-engine concurrent-WAL safety remains unresolved.
- The index run's final `wal_checkpoint(TRUNCATE)` runs under a wall-clock
  budget (900 s, `CASS_INDEX_FINAL_WAL_CHECKPOINT_TIMEOUT_SECS`): on an archive
  whose frankensqlite writable path loops (GH #382) the run no longer hangs
  after a successful publish; the WAL is left for the next opener and a
  warning names the remedy. The loop itself is fixed upstream in frankensqlite
  [the WAL-tail indexing fix](https://github.com/Dicklesworthstone/frankensqlite/commit/8d012706a),
  included in the `0.3.18` engine consumed here.
- The TUI analytics dashboard's load task is one production function with the
  detached-rebuild spawn injected (`load_chart_data_with_auto_rebuild`); the
  test-only stub that returned canned data is gone, and unit tests prove that
  missing rollups spawn exactly one detached `cass analytics rebuild` and never
  rebuild in-process (GH #395).
- Quill is opened everywhere with one cass configuration: engine visibility-lag
  publication is disabled (snapshots publish only on cass commits), the query fuel
  budget stays at the engine default with `CASS_QUILL_QUERY_FUEL_BUDGET` as an
  escape hatch, incremental runs fold published runs when they exceed the merge
  threshold, and `cass index --full` consolidates the generation (GH #440, #441).
- `cass health` uses the same strict, mutation-free, 30 s-bounded owner-thread
  archive probe as `cass status`; it never checkpoints a dirty WAL.
- The default `cass search` no longer re-reads the archive WAL on every call: the
  lexical self-heal fingerprint is memoized on the archive's physical identity in
  `<index>/.archive-fingerprint-cache.json`.
- The TUI loads the semantic context lazily before the first frame and spawns
  analytics rollup rebuilds as a detached `cass analytics rebuild` child (GH #395).
- The post-publish FTS shadow rebuild ticks the stall watchdog per page (GH #439).
- `#![deny(unsafe_code)]` outside tests with scoped, commented allows on the
  audited FFI/env sites.
- The Rust toolchain is pinned to `nightly-2026-08-31`.
- README and AGENTS.md corrected against the code (schema v20, key bindings, dedup
  keys, `--timeout` semantics, swarm fixture-only status, export flags, installer and
  self-update reality, hidden subcommands documented).

### Validation and documentation

- `main` compiled again after a stale renamed constant left by concurrent edits
  (`CASS_QUILL_QUERY_FUEL_BUDGET_ENV`).
- Golden tests no longer absorb a host's real Pi Agent sessions. The writer was
  the robot-CLI test binary, whose tests use the committed fixture archive in
  place: stale-on-read auto-refresh indexed the host's sessions into it. Those
  tests now run with `CASS_AUTO_REFRESH=0`; the golden harness also pins
  `PI_SESSIONS_DIR`, `PI_CODING_AGENT_DIR`, and `PI_CODING_AGENT_SESSION_DIR`.
- `forget --apply`, `dedup --apply`, and `analytics validate --fix` close their
  archive handle through the same checkpointing path as `cass index`, so the
  next opener does not replay their rewrites from the WAL.
- `cass introspect`/`capabilities` report `has_json_output: true` for commands
  whose JSON flag lives on a subcommand (bookmarks, pages key, sources, …).
- The `--highlight` flag doc and README no longer claim `<mark>` wrapping for an
  HTML output that search does not have; only `**bold**` markers exist.
- The unreachable `Alt+W => swarm cockpit` key arm (shadowed by the documented
  workspace-filter palette) was removed.
- Connector/index fixtures use explicit roots and child-process environments,
  reducing process-global environment leakage. The explicit Docker SFTP test
  requires the native transport and exact transferred file bytes; unavailable
  Docker or failed setup cannot count as a successful transfer.
- Rust tests use the repository's 128 MiB stack reservation. The gate rejects
  rustfmt termination, missing terminal receipts, and zero-test selections.
- A real-process regression covers a search-triggered lexical refresh that
  stalls after committing a batch while its heartbeat continues (GH #422).
  It verifies exit 70, lock release, and a subsequent cold query rebuilding
  complete search assets without losing or duplicating canonical messages.
  This validates the existing watchdog on a controlled fixture; acceptance
  on the reporter's large archive remains open.
- Release validation is still in progress. Existing targeted passes do not
  constitute a full-suite or four-platform release verdict; strict UBS remains
  blocking, and full-history pack latency has not met its unchanged SLO on the
  retained loaded-host run. No performance improvement is certified here.

## [v0.7.1] -- 2026-08-31

> crates.io `0.7.0` was published from commit `1f6cdcf9` on 2026-08-25;
> `v0.7.1` is the first tagged GitHub Release of the 0.7 line (binaries for
> that crates.io publish were never shipped, so `v0.7.1` supersedes it).

### Added

- Added OS-native scheduled maintenance and stale-on-read catch-up, with
  launchd/systemd installation, bounded nightly model backfill, machine-pressure
  gates, daemon-driven refresh, truthful robot metadata, and a pure-read
  `search --no-maintenance` escape hatch
  ([`81516c01`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/81516c01),
  [`f58d9f61`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f58d9f61),
  [`fdac5715`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fdac5715)).
- Replaced full-copy raw-mirror snapshots for sources at least 8 MiB with
  byte-exact 4 MiB content-addressed chunks. Growing JSONL and mutable SQLite
  sources now reuse unchanged regions across versions; verification,
  reconstruction, pruning, doctor diagnostics, and legacy whole-blob manifests
  all understand the mixed layout
  ([`402515f8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/402515f8),
  [`56a5ad57`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/56a5ad57),
  [#430](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/430)).
- Added per-archive protocol-v2 daemon attestation for embedding and reranking,
  including pinned connection identity, auto-spawned verified rerank clients,
  and explicit local fallback when attestation cannot be established
  ([`fbabc4e2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fbabc4e2),
  [`2139e73e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2139e73e)).
- Added a binary-only `selftest` error/JSON contract so packaging gates can
  distinguish executable failure from archive readiness
  ([`5adce792`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5adce792)).

### Changed

- Advanced the FrankenSQLite engine pin to `0.3.13` (rev `2d8a68b9`), which
  carries the autoindex-vanish corruption-writer fixes — the writer-side class
  behind the FTS5-corrupt-archive refusals tracked in
  [#434](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/434)
  ([`39d85c9f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/39d85c9f)).
- Advanced the registry dependency line to FrankenSQLite `0.3.11` and
  Frankensearch `0.4.1`. This carries the Windows read-only reopen repair and
  native Quill `LockFileEx` writer admission, and the build contract now rejects
  a stale or mixed lockfile family
  ([`e16d39a2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e16d39a2),
  [#402](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/402),
  [#429](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/429)).
- Reworked analytics and daily-stat rebuilds into short keyset-paginated
  transactions with in-memory dimension maps and canonical message-byte
  semantics. Filtered-out pages advance the cursor, orphan messages retain the
  former inner-join behavior, and the long rebuild-spanning write transaction is
  gone
  ([`58072668`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/58072668),
  [`722f3f35`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/722f3f35),
  [#424](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/424)).
- Reduced indexing queue and canonical-replay memory retention, tightened
  working-set reservations after responsiveness-governor clamps, and cached the
  expensive macOS physical-footprint probe
  ([`4937c134`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4937c134),
  [`1bfc929b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1bfc929b),
  [`ac49507d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ac49507d)).

### Fixed
- Fixed the GH#413 index-wedge class: the lexical-rebuild sink now flushes on
  starvation so retained byte reservations cannot deadlock the pipeline
  ([`424765b3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/424765b3)),
  and the stall watchdog grants a bounded preparing-phase grace window while
  process block IO still advances
  ([`f2f0aaff`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f2f0aaff),
  [`cd419c6f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cd419c6f),
  [#413](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/413)).
- A successful `cass index` run now validates that searchable lexical
  artifacts were actually published (exit 9 otherwise), closing the
  silent-success half of the search-refresh liveness report; runs against a
  provably empty canonical archive are exempt
  ([`f6d1e0ab`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f6d1e0ab),
  [`9157effc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9157effc),
  [`5dce0f61`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5dce0f61),
  [#422](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/422)).
- Metadata refresh is now gated on a noise-adjusted document count and the
  archive DB is probed before taking the index lock, so a refresh can no
  longer thrash on noise deltas or hold the lock against an unopenable DB
  ([`02a3165e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/02a3165e),
  [#435](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/435),
  [#436](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/436)).
- Fixed the unsafe watermark portions of the interrupted-incremental-index
  report: streaming mode advances each connector watermark only after that
  connector completes and its batches commit, batch mode no longer advances a
  timed global watermark while other connectors' batches are pending, and an
  active/skipped source withholds only its own connector watermark. The exact
  per-file resume ledger remains open pending an upstream connector seam
  ([#426](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/426)).
- Fixed empty-query browse-by-date ordering at TUI startup and made
  browse paging skip conversations with no messages, so an empty newest
  conversation cannot steal a page slot
  ([`ca088e9d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ca088e9d),
  [`c728035e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c728035e),
  [#395](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/395)).
- Doctor now scales the archive-DB probe budget with database and WAL bundle
  size and bounds the raw-mirror manifest listing by default, so large
  archives cannot time out or flood the report
  ([`91ddd68d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/91ddd68d),
  [`5f288040`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5f288040),
  [`b6c245e8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b6c245e8),
  [#374](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/374)).
- `cass status` reports a legacy Tantivy generation as engine-incompatible
  with the exact rebuild contract instead of ready, and the status lane uses a
  strict read-only, hard-bounded archive probe
  ([`b61af339`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b61af339),
  [`f6bad77f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f6bad77f),
  [#382](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/382)).
- Completed kind-first local/remote provenance across analytics, incident
  discovery, stats, timeline, semantic filtering, TUI local-file actions, and
  doctor/raw-mirror diagnostics, and storage ingestion. Named local-kind
  sources such as backup roots now remain local without collapsing their
  stable source IDs; incomplete legacy conversation metadata no longer
  overwrites authoritative source-registry kinds, while exact-source filters
  and source menus still preserve those identities (bead `rril3`, follow-up to
  `5bf29`).
- Bounded lexical-rebuild preparation by the cumulative per-conversation
  content ceiling, made the guardrail fallback prepare one conversation at a
  time, and compiled CASS's projection to FrankenSQLite's
  `ColumnSubstrPrefix`/`ColumnOctetLength` fast paths. Interrupted legacy
  checkpoints with no recorded execution mode now take the count-free
  restart-from-zero route instead of hydrating a multi-gigabyte archive during
  phase zero
  ([`f8d1cdb7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f8d1cdb7),
  [`f273ccc4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f273ccc4),
  [`bc39bf94`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bc39bf94),
  [#413](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/413)).
- Made Windows startup and shutdown viable under MSVC: the binary and index
  worker receive explicit stack budgets, cached FrankenSQLite/Quill bridge
  runtimes shut down before CRT thread-local destruction, and platform-specific
  path/lock code compiles without Unix-only assumptions
  ([`d9477c69`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d9477c69)).
- Hardened transient search-map recovery and semantic marker handling: a
  temporary map lock now requires a complete reopen before success, reload
  completion observations are rate-limited and accurate, and unreadable
  semantic markers fail closed rather than admitting stale vectors
  ([`3fcfb995`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3fcfb995),
  [`d959f035`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d959f035),
  [`20d92acf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/20d92acf)).
- Secured daemon spawn-lock creation with no-follow semantics and private mode,
  and made schedule reinstall remove obsolete jobs such as a previously enabled
  nightly timer
  ([`876d816e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/876d816e),
  [`72b15ebd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/72b15ebd)).
- Hardened first-class OMP v18 ownership and resume behavior for relocated XDG
  stores, named profiles, copied archives, and Pi-family ambiguity. Legacy
  identity reclassification now uses the same provider-qualified path evidence.
- Made nested analytics-deferral guards concurrency-safe and preserved explicit
  analytics update dispositions during indexing.
- Tightened lesson and repro-capsule secret redaction, including valid `=`
  characters in email local parts without swallowing known metadata prefixes.
- Hardened bounded quarantine retry and recovery, Pages bundle verification and
  publication, semantic fail-open readiness, installer argument and checksum
  behavior, and update-check state locking.
- Pinned the release toolchain to `nightly-2026-08-20` and tightened
  exact-version release and package verification.

## [v0.7.0] -- 2026-08-25

> Note: this section accumulated since **v0.6.25**. `v0.6.26` was tagged
> without moving its notes out of `[Unreleased]`, so the entries below cover
> both the v0.6.26 line and the work released here.

### Added

- **First-class Oh My Pi (`omp`) v18 support** ([#411](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/411)).
  cass now indexes OMP as its own agent instead of folding `.omp` transcripts
  into `pi_agent`. Discovery covers the default store, every named profile,
  existence-gated XDG stores, direct session/agent-directory overrides, and
  per-session sub-agent transcripts. OMP is wired through incremental watch,
  remote-source presets and probing, capabilities/diagnostics, token
  extraction, profile-aware `cass resume`, the TUI, and HTML export. On first
  index after upgrade, canonical legacy `.omp/agent` rows are reclassified in
  SQLite and the derived lexical/analytics assets are rebuilt, preventing one
  transcript from surviving under both `pi_agent` and `omp`.
- **Build commit embedded in the binary** ([#399](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/399)).
  `cass --version` now prints `cass <semver> (<short-sha> <commit-date>)` for
  builds made from a git checkout (with a `-dirty` suffix for uncommitted
  worktrees), so a `main` build and the nearest tagged release are no longer
  indistinguishable at runtime. `capabilities --json` and `api-version --json`
  gain machine-readable `build_commit` / `build_commit_date` fields
  (`"unknown"` for builds without git metadata, e.g. crates.io). The commit is
  resolved at
  compile time against the crate's own checkout — never at runtime against the
  process CWD.
- **`cass health --binary-only`** ([#398](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/398)).
  Same readiness report, but the exit code reflects only whether the
  executable itself works — archive conditions (stale index, active rebuild,
  uninitialized or degraded archive) are still fully reported yet never fail
  the exit code. Built for binary promotion gates and packaging smoke tests
  that must validate a candidate binary on a host whose archive happens to be
  stale. The JSON payload carries the active `exit_policy`
  (`"archive"`/`"binary-only"`).

### Changed

- **FrankenSQLite family pin `=0.3.4` -> `=0.3.8`**
  ([`5a09be4e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5a09be4e)).
  This is the engine uptake several open reports were explicitly waiting on.
  0.3.6/0.3.7 carried the FTS5 open-path hydration and lazy-lifecycle work
  (frankensqlite#358/#359), but cass could not move off `=0.3.4` because
  `fsqlite-ext-json` 0.3.6+ enabled serde_json's viral `arbitrary_precision`
  feature (frankensqlite#375), which breaks float fields in cass's tagged
  enums. 0.3.8 puts that behind an opt-in gate, so this is the first cass
  release able to carry the hydration fixes. Issues gated on this uptake and
  now eligible for re-measurement:
  [#320](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/320),
  [#349](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/349),
  [#379](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/379),
  [#381](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/381),
  [#382](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/382),
  [#390](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/390),
  [#398](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/398),
  [#401](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/401),
  [#402](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/402),
  [#406](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/406).
  Re-measurement is what closes them; the pin alone is not evidence.

- **Lexical backend flipped from Tantivy to Quill; a one-time `cass index
  --full` is required after upgrading** ([`ac2fe916`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ac2fe916),
  follow-ups through [#400](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/400)).
  The lexical index is keyed by its schema generation (`index/<generation>/`),
  and the flip bumped that generation to `v9-quill`, a sibling of the
  Tantivy-era `v8` directory. An archive indexed by v0.6.25 or earlier is
  therefore reported by `cass status` as `Not found - run 'cass index --full'`
  — not stale, not corrupt — until it is rebuilt once. The SQLite archive,
  analytics rollups and semantic vectors are untouched by the rebuild, and the
  old `v8` directory is left in place until the next schema-mismatch wipe.
  Interrupted rebuilds now resume rather than restart from zero, and the
  staged Tantivy merge path that large-archive rebuilds stalled in
  (#400) no longer exists.

### Fixed

- **`main` did not build: the committed `Cargo.lock` resolved `fsqlite-error`
  at `0.3.9` while `build.rs` requires a single `0.3.8` engine family**, so
  every build aborted with `dependency source contract violation`. Only
  `fsqlite` and `fsqlite-types` carry `=` exact pins; the other 18 family
  members ride caret ranges, so a bare `cargo update` can float one member
  off-pin. Repinned with `cargo update -p fsqlite-error --precise 0.3.8`;
  all 20 family members now resolve uniformly at 0.3.8. The check in
  `build.rs` was deliberately left as-is rather than relaxed.

- **`analytics rebuild --since`/`--days` were parsed and silently ignored;
  every run was a full rescan with quadratic pagination and no progress**
  ([#412](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/412)).
  The rebuild now honors `--since <date|-Nd>` / `--days N`: the window is
  widened to the start of the UTC day containing the cutoff, rollup rows for
  those days are dropped, and only messages on or after that day start are
  rescanned — older rollups are left intact. Pagination is keyset
  (`WHERE id > last_id`) instead of `LIMIT/OFFSET`, so a full rebuild is
  linear in the archive instead of re-reading every preceding row per chunk.
  Each 10k-message chunk logs an `analytics_rebuild_progress` event
  (processed/total, rate) so a long run is distinguishable from a hang.
  `--until`, `--agent`, `--workspace` and `--source` are query-time filters a
  rebuild cannot honor and are now rejected with a usage error instead of
  being accepted and ignored; `--since`/`--days` do not apply to Track B
  (`token_daily_stats`), which says so on stderr and rebuilds fully.
- **`--source remote` returned nothing on the lexical lane; `--source local`
  excluded named local-kind sources** (bead 5bf29). The Quill backend's
  `Remote` clause matches the `origin_kind` term `ssh` while cass indexes
  remote provenance as `remote`, so after the Tantivy→Quill flip a remote
  filter could never match a cass document. Remote selection now happens on
  hydrated hits through the same over-fetch/retry path `--sessions-from`
  uses, and `local`/`remote` select by origin *kind* on every lane (lexical,
  SQLite fallback, semantic filter maps), so a configured local-kind source
  such as a backup root or `chatgpt-import` is local. Analytics and
  incident-discovery filters still classify by id.
- **Stale or mid-backfill vector assets are no longer consulted by search**
  ([#404](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/404)).
  The query path admitted any FSVI/HNSW artifact that parsed, so a default
  (hybrid) search against a vector index built for an older database returned
  `k` arbitrary nearest neighbours for an out-of-vocabulary term while
  `cass status` reported `can_search:false` / `fallback_mode:"lexical"`.
  Semantic context loading now applies the same manifest-vs-live-DB readiness
  verdict status uses (computed on the DB handle it already opens, no second
  archive open): hybrid fails open to lexical with the reason in `_meta`,
  explicit `--mode semantic` returns exit 15. New
  `SemanticAvailability::IndexStale`. The response schema now documents that
  `total_matches` is a page-window lower bound unless
  `_meta.pagination.count_precision` is `exact`.
- **`cass import chatgpt <path> --json` is accepted** (previously only the
  leading `cass --json import …` form worked; the trailing flag was a clap
  error). `--robot` is an alias, matching the other subcommands.
- **Explicit `--mode semantic` no longer runs lexical self-heal first**
  ([#407](https://github.com/Dicklesworthstone/coding_agent_session_search/pull/407)
  idea, reimplemented). A semantic-only request never fails open to lexical,
  so repairing or lock-waiting on a stale lexical checkpoint before reaching
  HNSW was pure latency; hybrid/lexical requests keep the repair path.
- **Doctor's `>256 MiB` full-page integrity deferral now names its override**
  ([#390](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/390)).
  `CASS_DOCTOR_FULL_PAGE_INTEGRITY_PROBE=1` lifts the byte cap (the probe
  still runs under `CASS_DOCTOR_DB_PROBE_TIMEOUT_SECS`), so operators on
  long-lived archives can run the full frankensqlite `integrity_check`
  through doctor instead of only stock `sqlite3`.
- **Serial persist chunks retry transient engine contention**
  ([#401](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/401),
  [#406](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/406)).
  A single `BusySnapshot`/`WriteConflict` on one batch was surfaced as a fatal
  `exit 7` that discarded the run; the serial writer path now reuses the
  existing jittered bounded retry (8 attempts, ~1.5 s) before giving up.
- **`cass analytics rebuild --track b` checkpoints and resumes**
  ([#386](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/386)).
  `rebuild_token_daily_stats` was one transaction with in-memory cursors, so
  every interruption restarted the message scan from zero. It now aggregates
  into a persistent `token_daily_stats_rebuild_stage` table, commits every
  1000-conversation batch together with a `meta` cursor (ledger fingerprint +
  last conversation id), resumes from that cursor when the `token_usage`
  ledger is unchanged, swaps stage→live atomically at the end, and drops the
  scratch table so a finished rebuild leaves the archive schema untouched.
- **`cass import chatgpt` output is now indexed on Linux and Windows**
  ([#378](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/378)).
  The connector's only default root is the macOS app-support dir and the
  indexer scans default roots only for detected agents, so imported files sat
  in a directory nothing scanned. Import now registers its resolved output
  directory as an explicit local source (`chatgpt-import`) in `sources.toml`
  (on non-macOS, or whenever `--output-dir` is given); explicit roots are
  scanned regardless of detection. `--json` output carries `scan_root`.
  Output filenames are now derived safely: an export `id` is used verbatim
  only when it is a plain token, otherwise (path separators, whitespace,
  missing id) the file is named by a BLAKE3 digest of the conversation —
  content-keyed rather than positional, so a re-export in a different order
  no longer silently skips different conversations. Covered end to end by
  `tests/e2e_import_chatgpt.rs` (import → index → search through the binary).
- **Daemon fallback is no longer silent**
  ([#409](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/409)).
  At the pinned frankensearch rev the legacy `DaemonFallbackEmbedder`
  constructor rejects every caller-supplied daemon identity, so a reachable
  warm daemon was bypassed for full in-process inference with only a
  debug-level trace. cass now prints a stderr warning naming the cause
  whenever a reachable daemon is bypassed. The producer-attested daemon
  protocol itself is tracked as follow-up work.
- **`--db` now isolates the whole sandbox, not just the SQLite file**
  ([#403](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/403)).
  When `--db` points outside the default data dir, derived assets — lexical
  index, raw-mirror, checkpoints, `index-run.lock` — resolve to the db file's
  parent directory instead of silently reading and writing the LIVE install's
  data dir (which previously let a throwaway `--db` rebuild overwrite the live
  lexical checkpoint fingerprint and contend for live locks). An explicit
  `--data-dir` still wins; `--db` inside the default data dir keeps today's
  behavior.
- **`cass health` no longer reports `db=available` / "Search usable now: yes"
  on an unopenable archive** ([#396](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/396)).
  The health fast surface still elides busy/lock-class open failures (a
  concurrent writer is not a degraded-state signal), but hard failures —
  CANTOPEN, corrupt header, permissions — now surface as an open error, flip
  the readiness class to `db=open-failed`, and exit unhealthy, matching what
  `cass search` actually experiences.

## [v0.6.25] -- 2026-08-14

**The FrankenSQLite 0.3.1 engine wave plus the post-v0.6.24 GitHub-issue
triage fixes. The whole franken dependency family moves in lockstep: fsqlite
`=0.3.1` (crates.io), asupersync `=0.4.4`, frankensearch remote head
`14d1480a` (tantivy 0.27), and franken-agent-detection `57d2789e`.**

### Changed

- **FrankenSQLite `=0.2.1` → `=0.3.1`.** Carries the asupersync-0.4.3 runtime
  migration, the 0.3.0 fix wave (GH#333 concurrent-open BusyRecovery retries;
  GH#334 `FileIdentity` re-derivation after file replacement — including the
  cass#393 macOS post-reboot `st_dev` namespace-sidecar repair; the 8-writer
  rollback cascade; cross-connection visibility), and the 0.3.1 correctness
  wave (allocator post-savepoint page-aliasing quarantine, committed-freelist
  resurrection refusal, shared concurrent-writer EOF high-water, sidecar-less
  read-only first-contact opens [fsqlite GH#140], Darwin OFD locking).
- **asupersync `=0.3.10` → `=0.4.4`** (fsqlite 0.3.x requires the 0.4.x line;
  the 0.3.x and 0.4.x asupersync type universes are non-interchangeable.
  0.4.4 preserves a spawned task's typed result across cancellation
  acknowledgement instead of letting a concurrent abort erase it).
- **frankensearch pinned to remote head `14d1480a`** (491 commits past the
  previous `fbde8022` pin; brings tantivy 0.27). cass's segment-assembly path
  was ported off the removed `SegmentMeta::list_files()` API and the
  progressive-lexical adapter's `doc_count` now returns `Result`.
- **franken-agent-detection `88fc6783` → `57d2789e`** (fsqlite 0.3.x +
  asupersync 0.4.3 lockstep bump; 1004 tests green on the new stack).

### Fixed

- **#394**: one-shot `cass index --semantic` no longer re-embeds the entire
  corpus when the embedding watermark already covers the newest message and a
  vector index exists (the skip was previously gated on watch mode only).
- **#392**: `cass sources sync` now tells the truth when transfers fail:
  top-level `status` is `complete`/`partial`/`failed` (with
  `sources_attempted`/`sources_with_failures`/`sources_fully_failed` counts),
  exit 12 when every attempted source failed all paths, exit 8 on partial
  failure.
- **#377**: watch-once paths are absolutized and symlink-resolved at resolve
  time, so relative or symlinked inputs match connector scan roots instead of
  silently producing a skipped run; uncanonicalizable paths warn loudly.
- **#383** (partial): the semantic-resume "has message after cursor" probe now
  answers from `conversation_tail_state` plus one exact `(conversation_id,
  idx)` point lookup instead of walking conversation histories, with fallback
  to the exhaustive probe when tail state is absent.
- **#397**: the TUI no longer triggers a full analytics auto-rebuild on every
  launch for corpora with no API token metadata — an empty `token_usage`
  ledger with an empty `token_daily_stats` rollup is now a terminal fresh
  state for Track B. And `cass analytics rebuild --track a|b|all` now exists,
  so the `--track all` action that `analytics validate` has been recommending
  is finally runnable (Track B rebuilds route through
  `rebuild_token_daily_stats`).

## [v0.6.24] -- 2026-08-11

**Everything in the 98 commits since v0.6.23: the post-v0.6.23 GitHub-issue
triage wave documented below, plus the frankensqlite dependency re-pin that
turns two of those entries from "pending" into shipped, doctor's
corrupt-FTS5-shadow repair wiring, wall-clock budgets across index/search,
and status/health truthfulness under repair. Field-validated the day of
release on a production incident: a 9.3 GB corpus whose v0.6.23 binary
busy-spun indefinitely on open now gets a bounded 30 s open refusal, an
honest 27 ms `cass health` state report during rebuild, and a working
set-aside + full-reindex recovery (sub-second search afterward).**

### Fixed (release-gate wave, 2026-08-11 -- bead t8gor)

The v0.6.24 release gate itself caught three cross-platform defects in the
storage repair/recovery paths plus a darwin-only failure family; all are
fixed in this release:

- **Lexical-rebuild planner no longer under-plans on a stale-low tail
  cache** (`70713db0`): footprints are raised from `MAX(idx)+1` via the
  covering index, so a stale-low `conversation_tail_state` cannot trip the
  doc>plan invariant (the 0.6.23 anti-wedge restriction is preserved for
  the mixed-coverage path).
- **Legacy duplicate `fts_messages` schema rows no longer lose FTS content
  on rebuild** (`66c3add6`): when the surviving DDL is not cass's canonical
  `content=''` registration, the rebuild routes to drop/recreate (which
  collapses every same-named catalog row) instead of delete-all -- closing
  the contentless-write/content-hydrated-read split at the engine's
  rootpage-zero dedup exception.
- **`seed_canonical` restore works under the engine's fail-closed
  namespace semantics** (`70713db0`): after promoting a staged bundle, one
  writable open republishes the namespace identity for the promoted bytes
  (the bundle move deliberately does not carry `-fsqlite-ns-*` sidecars).
- **darwin: semantic-manifest publishing works under symlinked temp roots**
  (`f823aa11`): path link-checks anchor at the trusted data root instead of
  walking from the filesystem root (macOS `/var` symlinks to `private/var`
  and broke every publish); in-tree symlink rejection is unchanged.
- **darwin: transient Busy on connection close no longer fails persists**
  (`b4d9ce05`, `466faf05`): frankensqlite close retries Busy-class errors
  with backoff (close-time commit/checkpoint does not honor the busy
  timeout at the pinned rev), and the test env-lock recovers from poison.

Post-release note: fsqlite 0.2.1 (crates.io, 2026-08-11) now contains this
release's pinned engine line plus the GH#294 mutation-free opens; migrating
off the git pin to the registry is the next release's first unit.

### Changed (dependency re-pin and repair wiring, post-triage)

- **frankensqlite is now pinned to git rev `2351c6c5`** (`12129e25`,
  budgets/pin wave `f6cd6376`): the shipped binary now actually contains the
  multi-leaf FTS5 segment writer for #369 and the deferred-FTS5-validation
  open mode for #368 defect 3 -- both previously noted below as "pending a
  dependency re-pin" -- plus the 2026-07-21 namespace-lifecycle durability
  wave (`ReadOnlyExisting`).
- **doctor can rebuild a structurally-corrupt FTS5 shadow that blocks its own
  open** (#368 defect 3, `0ae97aaa`, e2e-covered `8cc94f78`), riding the
  deferred-validation open above.
- **Wall-clock budgets for index/search plus storage hardening**
  (`f6cd6376`); **large-archive rebuild, search budget, and status freshness
  fixes** (`fd78c5af`); **FSVI opened read-only with fail-closed two-tier
  sync** (`ee8b585d`).
- **Long connector scans tick activity via ScanContext progress-tick**
  (#373 Variant A, `3523bf20`).
- **Redaction memo-cache performance rounds** (`f5f4d7ba`, `e4a15698`,
  `ec20b699`): prefilter-first bypass, O(log n) LRU, and a 64 KiB memo input
  cap bounding cache memory.

Post-v0.6.23 GitHub-issue triage: the second half of the
[#368](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/368)
FTS5 corruption-opacity defects, three fresh v0.6.x reports, and the genuine
engine fix for the shipped
[#369](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/369)
FTS5 leaf-overflow (implemented + tested in frankensqlite, pending a dependency
re-pin).

### Fixed

- **A stale-low tail cache no longer under-plans the lexical shards.** The
  0.6.24 wedge fix stopped running the exact-count pass whenever every
  conversation already had tail coverage. That pass was also the only thing
  catching a tail cache that *understates* reality. Both
  `conversations.last_message_idx` and `conversation_tail_state` are caches,
  and when both go stale-low the planner sized shards from the stale number
  and tripped the `doc>plan` invariant mid-rebuild. Footprints are now raised
  from `MAX(idx)` read through the covering index
  `idx_messages_conv_idx(conversation_id, idx)`. That is a per-conversation
  seek, and the same query the missing-tail path already ran, so the multi-GB
  prepare wedge stays fixed; the expensive unindexed `COUNT(*) ... GROUP BY`
  that caused the wedge stays restricted to the mixed-coverage case.
  `MAX(idx)+1` over-estimates when idx values are sparse, which is the safe
  direction, since over-planning costs shards while under-planning corrupts
  the rebuild. The release test gate caught this as a regression against
  v0.6.23.

- **[#368](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/368)
  defect 2 -- readiness no longer reports "search usable" while search hard-fails
  on a corrupt FTS structure**
  ([`9bce58f4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9bce58f4),
  headline accuracy
  [`49efd299`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/49efd299)).
  A non-quarantine asset-inspection error (the lexical-fingerprint open failing
  on a corrupt FTS5 structure) fell through the `fresh=false ->
  StaleButSearchable` mapping, and the fingerprint open was skipped entirely for
  DBs > 256 MiB. Both fixed at the shared root, so `status`/`doctor`/`support-bundle`
  are all truthful; non-regressing for the absent-shadow (Tantivy-served) case.
  3 of 4 #368 defects now resolved (defect 3 is frankensqlite-blocked).

- **[#350](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/350)
  -- targeted `--watch-once <paths>` bounds to its paths instead of scanning the
  whole archive**
  ([`64b73dca`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/64b73dca)).
  A populated archive whose derived index looked stale silently broadened a
  targeted watch-once into a full-corpus rebuild (`processed_conversations=16301`
  for one changed session). The gate now bounds work to the supplied paths and
  defers any broader rebuild, as the plain-index path does.

- **[#353](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/353)
  -- the lexical-repair forever-defer loop is broken**
  ([`47fb0724`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/47fb0724)).
  Search deferred on a content-fingerprint mismatch while `cass index`
  re-preserved the stale checkpoint fingerprint above the 1 GiB auto-repair cap
  -- repeating every run. The deferred branch now runs a cheap, doc-count-gated
  metadata refresh that advances the fingerprint only when the live Tantivy index
  is provably equivalent (breaking the loop) and safely no-ops otherwise (never
  masking real staleness).

- **[#369](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/369)
  -- clearer doctor diagnostic for the oversized-leaf FTS shadow**
  ([`99fb72d4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/99fb72d4)),
  and the genuine engine fix (a multi-leaf FTS5 segment writer that partitions an
  oversized flush across leaves) implemented + tested in frankensqlite (branch
  `fts5-multileaf-cass369`, commit `30d31d51`), pending a dependency re-pin.

### Added (connectors)

- **Goose sessions are now indexed**
  ([`1967c7aa`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1967c7aa)).
  Block's Goose agent writes to `~/.local/share/goose/sessions/sessions.db`
  (SQLite) from v1.20 onward, and to per-session `*.jsonl` files under
  `~/.goose/sessions` before that. Both layouts are read through
  `franken_agent_detection`. This brings the connector count to 24;
  `cass capabilities --json | jq .connectors` remains the canonical inventory.

### Added (observability)

- **Half-built canonical FTS shadow surfaced in `status`/`index --json`** (zn1xn
  F5,
  [`ee39e37f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ee39e37f)):
  a skipped/failed derived fallback-FTS repair records a durable marker exposed
  additively under `/index/fallback_fts_repair`, so agents see a half-rebuilt
  shadow immediately rather than only when doctor's next parity check catches it.

- **Persistent lexical-repair deferral streak surfaced** (zn1xn F4,
  [`3ac90b85`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3ac90b85)):
  a consecutive-deferral counter + reason under `/index/lexical_repair_deferred`,
  exposing the recurring full-rebuild amplification that was previously only a
  stderr warn.

- **Memory-pressure attribution in ingest poison records**
  ([#364](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/364),
  [`83346cc4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/83346cc4)):
  a quarantine now records whether it was genuine host pressure vs a
  precautionary large-conversation quarantine.

### Investigated / tracked

- **[#345](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/345)**
  (FTS dry-run content faults) and
  **[#349](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/349)**
  (base-schema migration OOM on legacy internal-content `fts_messages`) are
  documented with precise findings: both need frankensqlite enhancements
  (index-only rowid projection; bounded WITHOUT-ROWID teardown) -- the same class
  as #368 defect 3. #364's chunked single-conversation ingest core (a perf
  optimization; the conversation is already indexed via a deferred rebuild) has a
  full implementation design on its tracking bead.

---

## [v0.6.23] -- 2026-07-30

**Everything landed in the 128 commits between the [v0.6.22 GitHub
Release](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.6.22)
(2026-07-06) and 2026-07-30: a hybrid semantic search subsystem plus
operations/incident observability, two connector expansions (Grok Build;
current Kimi Code + Oh My Pi), a late-July GitHub-issue triage wave (37
issues closed in the window), the first half of the
[#368](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/368)
FTS5 corruption-opacity defects, and a pinned-dependency wave
(frankensqlite `62a58ee3` hotfix, franken-agent-detection `1557300b`,
frankensearch `ad8e29ea`, asupersync `=0.3.9`). Shipping this as a release
binary also unblocks
[#352](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/352),
which was open only because the resumable fast-backfill fix (#348) existed
solely on `main`. 61 tracked workstreams were closed in
`.beads/issues.jsonl` over the same window.**

### Added

- **Grok Build (xAI's official `grok` coding CLI) is now a covered connector**
  (#328). Detection was already scaffolded; the parser + factory land via
  `franken-agent-detection` 0.1.10 (`6d24c532`). Sessions under
  `$GROK_HOME/sessions/<percent-encoded-cwd>/<session-uuid>/` are read from
  `updates.jsonl` — the ACP session-update stream the CLI's own docs call the
  authoritative conversation log — with `summary.json` supplying title,
  workspace (`info.cwd`), timestamps, and model, and `chat_history.jsonl`
  serving as a fallback so real user prompts still index when every model
  call in a session failed. Streaming chunk kinds coalesce, `tool_call` /
  `tool_call_update` events become tool messages with structured
  invocations, and unknown update kinds are skipped tolerantly. Registered
  end-to-end: connector factory, watch-root `ConnectorKind` (`gk`), source
  discovery/raw-mirror coverage, and the `capabilities --json` inventory
  (now 23 connectors).

- **Current Kimi Code layout + Oh My Pi coverage**
  ([#351](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/351);
  commits
  [`71aefb7e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/71aefb7e),
  [`8c01f50c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8c01f50c)).
  The Kimi connector now reads the modern `$KIMI_CODE_HOME` (default
  `~/.kimi-code`) tree — `sessions/<workDirKey>/<sessionId>/state.json`
  plus per-agent `agents/<agentId>/wire.jsonl` transcripts with the new
  event envelope (prompt-echo dedup, `tool.result` folded onto the
  originating call, collision-free `<sessionId>:<agentId>` sub-agent IDs) —
  while legacy `~/.kimi` behavior is preserved verbatim. Oh My Pi (`omp`)
  surfaces in the pi_agent connector: `.omp/agent` probe roots plus
  per-session sub-agent transcripts. Fresh-eyes hardening in the final
  `1557300b` pin: canonical scan-root dedup for symlinked `~/.kimi` →
  `~/.kimi-code`, `KIMI_CODE_HOME` override replaces (not prepends) the
  default roots, and out-of-order/duplicate tool results surface as
  standalone tool messages instead of dropping.

- **Lightweight semantic + hybrid search subsystem with trust-scored
  reranking** (commit
  [`31f8c14b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/31f8c14b)).
  Embedders behind an `embedder_registry` (FNV-1a feature hashing as an
  explicit degraded mode, pure-Rust native MiniLM), pure-Rust cross-encoder
  reranking with RRF-style fusion, and trust scoring/correlation weighting
  results, with storage-integrity and contention diagnostics keeping the
  vector path safe.

- **Analytics, operations dashboard, and guided-ops observability** (commit
  [`ebc181ae`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ebc181ae)).
  Operator-facing analytics (derive/query/types), the operations dashboard
  and pages bundle/wizard, and the daemon/indexer/storage plumbing behind
  them, gated by e2e contracts (onboarding, lessons, guided-ops golden,
  operations-dashboard contract, bounded quarantine-retry, robot-json).

- **Incident discovery, classification, and redaction for support bundles**
  (commits
  [`48c5ee78`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/48c5ee78),
  [`3699aca3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3699aca3),
  [`ee78f33d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ee78f33d)).
  Raw session evidence is classified into incident categories and passed
  through a redaction policy/manifest before it leaves the process, archive
  discovery and replay are hard-bounded, and the top incident-bearing
  sessions are summarized for the bundle.

- **Immutable, schema-versioned semantic generation manifests with atomic
  pointer publish** (commit
  [`7009b076`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7009b076)).
  Generations persist under `generations/<id>/` and are never mutated after
  publish; `current.json` swaps only after the target generation's manifest
  validates, so a restarted consumer resolves exact, digest-verified
  artifacts instead of conventional vector filenames — and serving consumes
  the exact FSVI artifacts (commit
  [`e6198947`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e6198947)).

- **Additive budget-envelope metadata on robot payloads** (commit
  [`e1ad3575`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e1ad3575)):
  optional top-level `budget` accounting (token/row/time) that existing
  consumers ignore and budget-aware clients read.

- **`cass sessions --since`, and crash-orphaned lexical staging dirs are
  reclaimed at startup**
  ([#324](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/324);
  commit
  [`4fddb21f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4fddb21f)
  — one crash loop had leaked 410 GB of `cass-lexical-*` staging overnight).
  `cass sessions --limit` also stays off the full-scan path via an
  `INDEXED BY` hint
  ([#323](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/323);
  commit
  [`46ccb036`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/46ccb036)).

- **`cass doctor` full-verify mode for the raw-mirror integrity check**
  (commit
  [`d6c2093e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d6c2093e)),
  and **encrypted-archive KDF parameter / key-slot validation on decrypt**
  (commit
  [`5a679b02`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5a679b02)).

### Changed

- **FrankenSQLite is pinned to the FTS5 overlong-term hotfix branch**
  `fts5-overlong-hotfix-cass362` @ `62a58ee3` (`0.1.19`), closing
  [#362](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/362)
  (commit
  [`19b664d2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/19b664d2)):
  terms over 1024 bytes are skipped at a shared capped tokenizer factory —
  a 91,548-byte token (normal data in coding-agent corpora) previously
  corrupted the `%_data` segment write and blocked every repair path,
  including from-scratch rebuilds; the porter stemmer passes >64-byte
  tokens through unstemmed; and a failed pending-flush is a hard error
  instead of silently writing an empty structure row. Pin journey inside
  this window: `=0.1.13` → `=0.1.18` (commit
  [`aa92a453`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aa92a453))
  → crates.io family (commit
  [`3abf6165`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3abf6165))
  → the git hotfix pin, because upstream main has moved to an async-first
  API and the full forward bump is a separate validated pass.

- **franken-agent-detection advanced to `1557300b`** (0.1.10): `6d24c532`
  (Grok Build parser/factory, commit
  [`aa92a453`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aa92a453))
  → `f7f38440` (OpenCode remote-root scan isolation, so local
  `opencode.db` sessions are no longer double-tagged under configured
  remote SSH sources —
  [#357](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/357);
  commit
  [`e2151f95`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e2151f95))
  → `1a258873` (Kimi Code / Oh My Pi, commit
  [`71aefb7e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/71aefb7e))
  → `1557300b` (fresh-eyes hardening, commit
  [`8c01f50c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8c01f50c)).

- **frankensearch pinned to `ad8e29ea`** with the explicit
  `lexical_tantivy` CASS compatibility surface and cancellation-safe facade
  opening (commits
  [`e6198947`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e6198947),
  [`b976d49d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b976d49d)
  — the latter also enforces exact dependency and daemon identity
  contracts).

- **asupersync `=0.3.5` → `=0.3.9`** (commits
  [`047f70a4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/047f70a4),
  [`aa92a453`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aa92a453)).

- **Release engineering**: simplified per-target release matrix and
  installer version/artifact handling (commit
  [`f83da705`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f83da705));
  the fresh-clone CI guard rejects only sibling-path `[patch]` overrides,
  so the checked-in hotfix pins build from a clean clone
  ([#361](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/361) /
  [#365](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/365);
  commit
  [`472983c2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/472983c2)).

### Fixed

- **`cass forget --robot` and `cass upgrade` parse again, and no longer sit
  in the typo-attractor net**
  ([#367](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/367);
  commits
  [`d62bb6a5`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d62bb6a5),
  [`d887ae20`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d887ae20)).
  `forget`/`upgrade` joined `CANONICAL_TOP_LEVEL_COMMANDS` — the list is
  now pinned to the clap tree in both directions — and side-effect commands
  are matched exactly only: the Levenshtein-2 net had made `cass format`
  hard-fail on `forget`'s required `--source-glob` and made `cass parade`
  silently *execute* the upgrade release-check.

- **cass dies quietly on stdout EPIPE**
  ([#356](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/356);
  commit
  [`87a39572`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/87a39572))
  via the default SIGPIPE disposition — an early-exiting pipe consumer no
  longer produces a SIGABRT and a macOS crash report.

- **Watch-once no longer quarantines a session on a false OOM**
  ([#364](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/364),
  the quarantine-poisoning half; commit
  [`ef7e2595`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ef7e2595)):
  an ingest `NoMem` while the host reports ample memory now defers instead
  of quarantining the session. The issue stays open for its remaining half.

- **Stall-watchdog liveness across the ingest → staged-shard-build
  hand-off**
  ([#366](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/366)
  and the watchdog half of
  [#359](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/359);
  mitigates #329/#345; commits
  [`368467d6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/368467d6),
  [`8b42750a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8b42750a)).
  `cass index --full --force-rebuild` on a large corpus no longer aborts
  (exit 70) in a legitimate hand-off window; park-site flapping between
  waiting states no longer resets the stall clock; and an optional FTS
  repair failure no longer fails a completed `index --full`.

- **Truthful deferral verdicts for large archives**
  ([#359](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/359);
  commit
  [`5fb24973`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5fb24973)).
  Plain `cass index` now states when it deferred the authoritative lexical
  rebuild and names `cass index --full` as the completing command, and the
  `checkpoint_incomplete` hint is size-aware instead of recommending the
  exact command that defers again. "index completed" is also no longer
  printed after a failed run (commit
  [`8b42750a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8b42750a)).

- **`cass sources add` merges `--preset` with explicit `--path` instead of
  silently dropping the custom paths**
  ([#358](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/358)),
  and **doctor flags a queryable-but-partial canonical FTS shadow
  (PartialParity) instead of passing it**
  ([#355](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/355))
  — commit
  [`2c85eeaf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2c85eeaf),
  with the parity warning noting that small drift during an active index
  run is transient (commit
  [`8b42750a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8b42750a)).

- **First half of the #368 FTS5-corruption failure chain**
  ([#368](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/368),
  defects 1 and 4 of 4; commit
  [`d887ae20`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d887ae20)).
  Every fingerprint-failure render site now formats the full `anyhow` chain
  with `{err:#}`, so the root cause (`fts5: corrupt %_data record ...`) is
  no longer swallowed by the outer "opening readonly storage" context. A
  `doctor --fix` that crashed mid-repair now self-heals its stale
  mutation-lock state — evidence-gated (flock acquirable *and* heartbeat
  beyond a 24 h bound), markers moved (never deleted) into
  `doctor/reclaimed/<ts>-stale-repair-state/` with a `receipt.json` — where
  it previously left a 9-day dead end with no way out. And the new
  `DoctorFtsTableState::ShadowCorrupt` classification warns on a queryable
  `fts_messages` whose docsize shadow cannot be counted instead of passing
  with the error buried. Defects 2–3 remain open.

- **Resumed semantic candidate selection remains bounded across sparse parent
  gaps** (#348). Resume scans now stream eligible rows once from the canonical
  global message cursor and retain only the smallest bounded set of
  conversation IDs. This removes thousands of per-parent probes (and their
  multi-gigabyte allocator growth) while preserving exact ascending
  conversation checkpoint order even when message IDs arrive out of order.
  A 6,668-parent-gap regression proves bounded row visits, memory, and time.

- **Semantic CLI searches discover an already-running embedding daemon by
  default without eagerly loading a local model** (#347). Explicit `--daemon`
  additionally permits auto-spawn, while `--no-daemon` keeps direct local
  inference. The local quality embedder is lazy and only initializes on daemon
  fallback. Every daemon response must identify the embedder that owns the
  active vector index, and fast-only mode is pinned to the hash vector space,
  so a same-width but incompatible vector can never silently contaminate an
  index.

- **Large-archive doctor inventory and raw-mirror accounting are streaming and
  bounded** (#330). Source inventory aggregation now happens in bounded Rust
  maps over one-row metadata streams instead of a FrankenSQLite
  `GROUP BY`/`ORDER BY` materialization. Raw-mirror message counts use one
  narrow composite-index stream (or one legacy table-scan fallback) instead of
  a correlated full message scan per conversation. Plan regressions forbid
  temporary sorters and verify exact counts on sparse fixtures.

- **`daily_stats` recovery no longer attempts an archive-sized packet rebuild
  before its nominal fallback** (#329). Production now has one authoritative,
  failure-atomic staging rebuild. Canonical messages are read through one
  prepared, row-streaming composite-index scan, with bounded pages, explicit
  phase/cursor diagnostics, retry shrinkage on memory pressure, and exact,
  idempotent publication. Packet projection remains test-only as an oracle.

- **Canonical FTS doctor repair now scales to multi-million-message archives**
  (#345). Exact dry-run parity is classified from canonical, indexed, and
  intersection cardinalities using fused composite-index parent-run counts and
  a single shadow-driven primary-key probe stream instead of repeatedly
  rescanning 4,096-row keyset pages or retaining the complete shadow rowid
  domain. The FrankenSQLite
  pin was advanced to 0.1.18 (superseded later in this same release by the
  `62a58ee3` hotfix pin — see *Changed*), whose fused composite-index equality-run
  counter supplies the bounded canonical count and whose bounded clean-page
  reclamation prevents the false `OutOfMemory` failure observed while creating
  an absent FTS shadow inside a 24 GiB cgroup. Failure-atomic publication and
  canonical-row preservation are unchanged.

- **`cass status --json` no longer synthesizes `storage_state: "ok"` from
  openability alone** (#331). When the only probe that ran is `db_open`, the
  lightweight readiness surfaces (`status --json`, `search --robot-meta`) now
  report the honest `storage_state: "unchecked"` / `source_of_truth_risk:
  "unknown"` with an explicit `checks_not_attempted: [quick_check]` entry.
  `ok` is reserved for real structural evidence: the doctor's completed
  integrity probe now persists a fingerprinted attestation
  (`integrity_attestation.json`, keyed on db+WAL size/mtime, 7-day TTL) that
  status projects with `attestation_source: "cached"` — including a cached
  FAIL, which projects `integrity_failed`/`high`, gates top-level
  `healthy: false`, and adds an explicit recovery warning, so a
  quick_check-provable corrupted archive can no longer read as healthy just
  because it still opens.

- **`cass index --full` no longer emits false `stall_detected` events during
  active parsing, and progress ETAs no longer regress as discovery expands
  the total** (#332). The stall watchdog now watches a monotonic
  work-liveness tick (`activity`: parsed conversations on the producer side,
  received/persisted batches and chunks on the consumer side) in addition to
  the published `current` counter, so a long parse of one large source
  artifact between coarse batch publications is forward progress, not a
  stall. Progress snapshots additionally carry `unit` (connectors /
  conversations / messages / vectors per phase) and `total_is_final`;
  `eta_seconds` is suppressed while `total` is still a lazily expanding
  "discovered so far" count instead of regressing by hours.

- **Semantic rebuilds are failure-atomic, and the index → embed hand-off no
  longer deadlocks (fastembed) or panics (hash)**
  ([#333](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/333);
  commit
  [`486801f9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/486801f9)
  — the same commit fixed the macOS daemon-socket refusal on the symlinked
  `/tmp` → `/private/tmp` parent,
  [#346](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/346)).
  Semantic rebuild progress is reported
  ([#342](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/342);
  commit
  [`93401d54`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/93401d54)),
  and resumed semantic selection is bounded
  ([#343](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/343);
  commit
  [`75e66a17`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/75e66a17),
  completed by the #348 work above).

- **Canonical FTS repair is resumable and failure-atomic**
  ([#344](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/344);
  commit
  [`77c16b07`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/77c16b07)).
  The same change gives `doctor --rebuild-canonical-fts --dry-run`
  unconditional precedence over `--yes` — the non-mutating preview that
  [#354](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/354)
  reported as missing.

- **Connector regressions**: Gemini CLI's current `session-*.jsonl`
  sessions ingest again
  ([#341](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/341);
  commit
  [`11900a44`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/11900a44));
  the Codex connector preserves modern `function_call` arguments in
  searchable content
  ([#339](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/339);
  commit
  [`8eb80495`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8eb80495));
  mutable watch-once semantic artifacts reconcile
  ([#336](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/336);
  commit
  [`af95327b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/af95327b));
  guide planner aliases are disambiguated
  ([#337](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/337);
  commit
  [`84d71f25`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/84d71f25)).

- **Early-window indexer reliability**: the post-publish WAL checkpoint is
  no longer killed as a finalize wedge
  ([#319](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/319) /
  [#321](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/321);
  commit
  [`e4360670`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e4360670));
  a corrupt derived fallback-FTS after a successful full index run is
  non-fatal
  ([#327](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/327);
  commit
  [`8110944f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8110944f));
  deferred-checkpoint mode uses the bounded bulk-import WAL cadence instead
  of disabling autocheckpoint (commit
  [`968a5f3c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/968a5f3c)).

- **Storage/doctor/fleet batch (2026-07-22)**: embedder verification,
  quality-eval sanitization, and FTS5 duplicate recovery (commit
  [`78d25b7f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/78d25b7f));
  the daemon reconciles the semantic index with canonical messages (commit
  [`ada71e79`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ada71e79));
  `daily_stats` rebuild stays bounded (commit
  [`51ca7e9f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/51ca7e9f));
  sources-doctor assesses local storage without mutating the source path
  (commit
  [`34676c12`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/34676c12))
  and prefers preservation evidence over the generic unreadable-path signal
  (commit
  [`a5edfe67`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a5edfe67));
  fleet doctor state stays truthful (commit
  [`52e03506`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/52e03506))
  and unsuccessful upgrade rehearsals fail (commit
  [`28c92ca1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/28c92ca1));
  repro emits a runnable, share-safe rerun contract (commit
  [`82927dfc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/82927dfc)).

- **Test-infrastructure and pinned-dependency fallout**: frankensqlite VFS
  namespace lock sidecars (`-fsqlite-ns-gate` / `-fsqlite-ns-use`) are
  never treated as historical bundles in salvage (commit
  [`d3adf9da`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d3adf9da))
  and are skipped by the archive-export / support-bundle manifest walkers
  and candidate promotion (commit
  [`d887ae20`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d887ae20));
  pre-existing lib-suite breakage was repaired so `main` is green (commit
  [`a37c9069`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a37c9069));
  introspect golden coverage is bound to the executable matrix (commit
  [`fdf28d22`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fdf28d22));
  compatibility and manifest proofs were hardened (commit
  [`9d02210c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9d02210c));
  and the E2E suite binds strict-RCH evidence to immutable runs (commits
  [`78ea1ecb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/78ea1ecb),
  [`29b87cd6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/29b87cd6)),
  isolates child-process environments (commit
  [`704a49f1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/704a49f1)),
  and bounds semantic trace artifacts (commit
  [`aefd6357`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aefd6357)).

> **Still open after this release**:
> [#329](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/329)
> (daily_stats RSS on a 967k-message corpus),
> [#345](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/345)
> (dry-run cost on a large partial shadow),
> [#349](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/349) /
> [#350](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/350)
> (macOS migration OOM / watch-once scan breadth),
> [#353](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/353)
> (status/search fingerprint disagreement — circular mechanism analyzed and
> an equivalence-gated repair designed on the tracker), the remaining half
> of
> [#364](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/364),
> and defects 2–3 of
> [#368](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/368).

## [v0.6.20] -- 2026-06-30

**Linux x86-64 reliability release: a pure-Rust embedder backend (no more
ONNX runtime), two indexer fixes for watch-mode and large-batch memory, the
`cass upgrade` installer-asset repair, and the modern-Codex transcript fix
via a `franken-agent-detection` bump.**

### Changed

- **Dropped the ONNX runtime / fastembed stack for a pure-Rust native
  embedder + reranker** (commit
  [`82547d35`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/82547d35), #308). The default MiniLM
  quality-tier embedder no longer depends on `onnxruntime`, which on Linux
  x86-64 (AVX2) failed with `LayerNormalization ... GetElementType is not
  implemented` and embedded 0 docs → stall-abort exit 70. A single binary now
  serves all x86_64 (the `-baseline` AVX split is obsolete).

### Fixed

- **`cass index --watch` deterministic exit-70 crash-loop** (commit
  [`345f1ccc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/345f1ccc), #311). The F4 stall
  watchdog's #297 finalize-wedge abort fired on a `--watch` daemon's normal
  quiescent idle (phase 0, `current >= total`, pipeline quiescent), exiting 70
  every ~300s. The watchdog is now watch-aware: that resting state is treated
  as healthy idle in watch mode, while genuine phase-2 wedges (and the oneshot
  post-publish wedge #297 was written for) are still detected and aborted.
- **`cass models backfill --tier quality` memory-blowup / CPU-spin** (commit
  [`345f1ccc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/345f1ccc), #309). Fixed-128-row
  embed batches padded every row to the longest member, so one long message
  inflated the padded tensor to multiple GB. Length-aware batching now caps
  both row count and `row_count × max_canonical_len` (default 16 KiB, env
  `CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET`), order-preserving and embedder-agnostic.
- **`cass upgrade` 404** (#310). The v0.6.18/v0.6.19 GitHub Releases were
  missing the installer assets the self-updater fetches; they were restored
  (`install.sh`/`install.ps1` + `SHA256SUMS` rows) and verified end-to-end.
  Future releases go through the canonical `release.yml`, which attaches them.
- **Modern Codex transcripts** via **`franken-agent-detection` 0.1.8 → 0.1.9**
  (commit [`c60943e7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c60943e7), upstream #13). The
  Codex connector now captures modern `output_text` assistant messages and
  `response_item` tool calls/outputs that were previously dropped.

## [v0.6.9] -- 2026-05-30

**Two correctness fixes uncovered by a fresh-eyes review of the v0.6.7
watchdog: ARM memory-ordering soundness + lock-file write-race against
the heartbeat thread.**

### Fixed

- **ARM (AArch64) memory-ordering soundness for watchdog state
  observation** (commit [`f20e6497`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f20e6497), INV2). The v0.6.7
  `WatchStartupPreflightState::enter` wrote `current_step_idx` first
  (Relaxed) then `step_started_at_ms` (Relaxed). On ARM's
  weakly-ordered memory model — production targets
  `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin` — the watchdog
  thread could observe these two Relaxed stores out of order: new
  `step_idx` with stale `step_started_at_ms == 0`, computing
  `elapsed_ms = now_ms - 0 ≈ 1.7×10¹² ms`, exceeding any timeout, and
  firing a spurious `_TIMEOUT` on the very first poll tick after step
  entry. Fix: write `step_started_at_ms` first (Relaxed), then
  `current_step_idx` with `Release` ordering; watchdog loads
  `current_step_idx` with `Acquire`. The Release-Acquire pair
  establishes happens-before so the subsequent `step_started_at_ms`
  load sees the value written before the Release store.

- **Watchdog `_TIMEOUT` breadcrumb no longer silently overwritten by
  the heartbeat thread** (same commit, INV3). The v0.6.7
  `rewrite_lock_phase_for_timeout` did NOT hold
  `metadata_write_lock` during its lock-file rewrite, so a heartbeat
  tick interleaving between the watchdog's `set_len(0)`/write and the
  process exit could overwrite the `_TIMEOUT` breadcrumb with the
  prior-phase content. Operators reading `cass health --json` after
  the abort would see no `_TIMEOUT` suffix, defeating the diagnostic
  feature. Fix: watchdog now acquires `metadata_write_lock` for the
  duration of the rewrite. Regression test:
  `watchdog_timeout_rewrite_serialised_by_metadata_write_lock`.

### Notes

- Same fresh-eyes-review meta-pattern as v0.6.5 (#256 partial fix) and
  v0.6.8 (cross-surface accumulator storm). Each pass keeps finding
  real bugs. Recommend continuing the review-pass discipline.
- v0.6.7 and v0.6.8 BOTH ship the ARM bug. v0.6.9 is recommended for
  all users; v0.6.7/v0.6.8 should be yanked from crates.io after
  v0.6.9 confirms green on the prebuilt-binary smoke tests.

## [v0.6.8] -- 2026-05-30

**Cross-surface retry-storm fix uncovered by a fresh-eyes review of the
v0.6.7 legacy quarantine retry (`is_version_stale_for_retry`).**

### Fixed

- **Stale-poison version accumulator no longer false-positives when one
  surface stamps `cass_version_at_quarantine = current_version` but the
  other surface's save fails** (commit [`7510d6c1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7510d6c1)). The v0.6.7 retry
  logic checked each surface independently — if `mark_stale_index_ingest_jsonl_retry_attempted`
  succeeded (stamped JSONL with current_version) but
  `mark_stale_index_ingest_structured_retry_attempted` failed at the
  structured-state save step (disk full / permissions / etc.), the next
  scan would see:
  - JSONL: `cass_version_at_quarantine == current_version` → no-op
  - Structured: `cass_version_at_quarantine == None` → "legacy, retry
    eligible"
  And retrigger a full quarantine scan every single run forever.

  Fix: `StalePoisonVersionAccumulator` gains an `already_current_keys:
  BTreeSet<(String, i64)>` cross-surface dedup. When ANY surface observes
  `cass_version == current_version` for a key, the key is added to
  `already_current_keys` and removed from `stale_keys`/`legacy_keys`.
  Order-independent: the final state is always "not stale" if any surface
  says current, regardless of observation order.

  Regression test:
  `cross_surface_current_version_suppresses_legacy_structured_entry`.

### Notes

- The bug shape is the exact same as the inert-#258-writer the FIRST
  fresh-eyes review caught (and as #256's partial-fix that the third
  review caught). Each fresh-eyes pass continues to yield real defects.

## [v0.6.7] -- 2026-05-30

**watch_startup wedge hardening + legacy quarantine retry. Closes [cass#258
ask #5](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/258) (legacy quarantine entries) and ships the user-facing defensive
infrastructure that v0.6.6 set up via the sub-phase taxonomy. Reporter of
[cass#265](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/265) can unblock today via `CASS_SKIP_PREFLIGHT_CLEANUP_ORPHAN_FK_ROWS=1`.**

### Fixed

- **Legacy v0.5.1-era `index-ingest-out-of-memory` quarantine entries are
  now retry-eligible** (commit [`e5898858`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e5898858)). Pre-v0.6.x quarantine
  entries have `attempt_count=1` but LACK the `cass_version_at_quarantine`
  field, so the v0.6.x retry gate silently skipped them — they remained
  quarantined forever even after the underlying v0.5.x ingest-OOM bug was
  fixed. Read-side fix: `QuarantineRecord::is_version_stale_for_retry`
  returns `true` for `None` (legacy entries pre-date the bug-fix the gate
  is gated on, so retry is the right default). Regression test:
  `legacy_entry_missing_cass_version_deserialises_and_is_retry_eligible`.

### Added

- **Per-op `watch_startup` preflight watchdog with skip env vars** (commit
  [`5348ff2a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5348ff2a), 733 insertions). Each of the 14 documented preflight sub-phases
  now arms a watchdog at entry (`state.enter(step_idx, now_ms)`) and
  disarms at exit (`state.exit()`). Default timeout
  `CASS_PREFLIGHT_OP_TIMEOUT_SECS=180` (clamp `[1, 3600]`). When the
  watchdog fires:
  - The lock file's `phase=` breadcrumb is rewritten to
    `watch_startup:<step>_TIMEOUT` (so operators see exactly which step
    wedged).
  - All other lock fields (pid, started_at_ms, db_path, mode, job_id,
    job_kind) are preserved verbatim.
  - The process exits with a clear error message.
- **Per-op skip env vars** for the four wedge-candidate operations
  (`CASS_SKIP_PREFLIGHT_CLEANUP_ORPHAN_FK_ROWS=1`,
  `CASS_SKIP_PREFLIGHT_VALIDATE_FTS_MESSAGES=1`,
  `CASS_SKIP_PREFLIGHT_COUNT_TOTAL_MESSAGES=1`,
  `CASS_SKIP_PREFLIGHT_PUBLISHED_INDEX_VALIDATE=1`). Operators on cass#265
  can set the relevant variable as a workaround while the underlying
  fsqlite issue is rooted out. The reporter's empirical evidence points
  most strongly at `cleanup_orphan_fk_rows`.
- Regression test
  `watch_startup_preflight_watchdog_fires_on_wedged_step` simulates a
  wedge by calling `state.enter` and never exiting; asserts within 750 ms
  that `state.tripped == true`, the lock-file `phase=` is rewritten to
  the `*_TIMEOUT` form, and all other fields are preserved.

### Recommended diagnostic workflow for cass#265

If you're hitting the `watch_startup` wedge:

1. Upgrade to v0.6.7.
2. Re-run `cass index --watch`.
3. If it still wedges, the watchdog will exit at +180s with the wedged
   step in the error message and in the lock file's `phase=` breadcrumb.
4. Set the corresponding `CASS_SKIP_PREFLIGHT_<NAME>=1` env var as a
   workaround.
5. Report the wedged step on [cass#265](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/265) so the underlying fsqlite issue
   can be narrowed.

### Notes

- v0.6.7 ships diagnostic infrastructure + workarounds, NOT a root-cause
  fix to the underlying fsqlite wedge. The root cause is most likely a
  multi-level B-tree forward-scan path in fsqlite that the
  `cleanup_orphan_fk_rows` SQL query triggers; the actual fix lives in
  frankensqlite and will land in a future fsqlite release + cass repin.

## [v0.6.6] -- 2026-05-29

**Investigation-cluster release for [cass#265](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/265) (`watch_startup` wedge persists). Adds the sub-phase
breadcrumb taxonomy needed to narrow the wedge down from "preflight"
(14 operations) to a specific step. Diagnostic-only; v0.6.7 ships the
operator-facing workarounds.**

### Added

- **`WATCH_STARTUP_SUB_PHASE_TAXONOMY`** — 14 documented preflight
  sub-phase strings (commit [`fad3f03d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fad3f03d)). Each preflight operation now
  calls `set_phase(WatchStartup::SubPhase::*)` so the on-disk lock
  file's `phase=` breadcrumb reflects which step is currently
  executing. Operator visibility into the 14-step preflight block
  (previously all reported as `phase=watch_startup`).
- Regression test
  `watch_startup_sub_phase_taxonomy_is_documented_and_stable` pins the
  14 strings as a public operator contract.
- Regression test `set_phase_writes_sub_phase_breadcrumb_and_bumps_progress`
  exercises the new `set_phase` writer through `acquire_index_run_lock`
  and asserts on-disk `phase=` updates, `mode=` invariance,
  strict-monotonic `last_progress_at_ms`, and atomic-mirror consistency.

### Notes

- v0.6.6 ships the diagnostic infrastructure only. The reporter of
  [cass#265](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/265)
  needed to re-run cass against their corpus and share the
  `phase=watch_startup:<step>` string at +150s. v0.6.7 (this is the
  v0.6.7 entry below — read up) supersedes the manual workflow with
  an automated watchdog that fails fast at the wedged step.

## [v0.6.5] -- 2026-05-28

**Definitive close-out of cass#256 via a feature-gated `semantic` build, plus the cass#258 follow-on liveness work that v0.6.4's `last_progress_at_ms` plumbing left half-done.**

### Pre-AVX2 Windows + Linux baseline binaries (cass#256 — fully closed)

v0.6.3 added `RUSTFLAGS=-C target-cpu=x86-64-v2` as a defense-in-depth measure for the Windows release codegen. v0.6.4's CHANGELOG correction acknowledged that this was *necessary but not sufficient*: the `fastembed` crate enables `ort-download-binaries-rustls-tls`, which links prebuilt Microsoft ONNX Runtime binaries that already carry AVX/AVX2/FMA-dispatched code. `RUSTFLAGS` only constrains `rustc`'s own codegen and cannot reach object code linked from a vendor prebuilt, so `cass --version` continued to die with `STATUS_ILLEGAL_INSTRUCTION` (`0xC000001D`) on Ivy Bridge hardware (confirmed by reporter @Dlows-Vibe on an i7-3770K). v0.6.5 closes this for good.

- **New `semantic` Cargo feature ([`d9b98126`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d9b98126)).** `fastembed` is now `optional = true`, and the `frankensqlite/fastembed-reranker` re-pull is gated behind the same flag. The umbrella feature is declared as `semantic = ["dep:fastembed", "frankensearch/fastembed-reranker"]` and is included in `default = ["qr", "encryption", "semantic"]`, so the default `cargo build` / `cargo install` path is byte-for-byte equivalent to v0.6.4 and existing users see no behavioural change. Disabling the feature (`--no-default-features --features qr,encryption`) drops the entire ONNX Runtime stack from the link line, including the AVX2-dispatched prebuilt objects.
- **Two new baseline-build release artifacts.** The release workflow now produces `cass-windows-amd64-baseline.zip` and `cass-linux-amd64-baseline.tar.gz` alongside the regular artifacts. Both are built with `--no-default-features --features qr,encryption` and have an end-to-end smoke test in CI that asserts `cass --version` runs cleanly on the GitHub-hosted runner. They ship with the same `.sig`/`.crt`/`.sha256` sidecars as every other artifact. Hard-float / SSE2-baseline amd64 hardware (Sandy Bridge, Ivy Bridge, pre-Excavator AMD) can run these binaries; everything except `cass search --mode semantic`, `cass index --backfill quality`, and the embedding-tier maintenance paths continues to work.
- **install.sh / install.ps1 runtime AVX2 detection ([`fb75daab`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fb75daab)).** Both installers now probe the host for AVX2 before choosing an asset. On Linux they read `/proc/cpuinfo`; on Windows-under-MSYS they prefer real CPU flags, then fall back to `wmic cpu get name` / `Get-CimInstance Win32_Processor` model-name heuristics and `Avx2.IsSupported` via PowerShell .NET intrinsics; on ARM/macOS they keep the canonical artifact name. When AVX2 is not detected, the installers pull the `-baseline` artifact automatically. `CASS_FORCE_BASELINE=1` forces the baseline selection on AVX2-capable hosts (useful for testing and for operators who do not need embeddings). A startup AVX2 self-check inside the binary itself remains gated to `semantic` builds so the baseline binary does not abort on pre-AVX2 hosts. JSON goldens were refreshed to reflect the new asset-list shape.

The `RUSTFLAGS=-C target-cpu=x86-64-v2` pin on the canonical Windows build stays as defense-in-depth for the Rust-codegen layer.

### `IndexRunLockGuard` atomic progress bump + ms-precision (cass#258 follow-on)

v0.6.4 introduced the separate `last_progress_at_ms` lock-file field that distinguishes "the heartbeat is alive" from "the indexing thread is making forward progress". Field reports on long single-mode indexing runs surfaced a remaining false-positive: when the indexer was busy with a single multi-batch phase that does not trigger `write_metadata`/`set_mode` calls, `last_progress_at_ms` could stay frozen long enough for `cass health --robot` to flip to `status: "stalled"` even though the indexer was healthy and making batch-level progress.

- **`IndexRunLockGuard::last_progress_at_ms_atomic: Arc<AtomicI64>` ([`397d0443`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/397d0443)).** A lock-free atomic now carries the canonical progress timestamp. The indexer calls a cheap `bump_progress()` after every batch (typed-source replay, embed batch, staging write, checkpoint save, publish), and the background `IndexRunLockHeartbeat` thread folds the in-memory atomic into the on-disk `last_progress_at_ms=` field on every refresh tick. The lock-file fold preserves the v0.6.4 invariant — only the indexer can advance `last_progress_at_ms`, the heartbeat just persists what the indexer already wrote in memory — but it eliminates the per-batch lock-file write cost. The result is that `cass status --json` now reports `last_progress_age_ms` on the order of single-digit milliseconds during normal indexing, instead of seconds-old timestamps that only refresh on phase boundaries.
- **`now_ms` ms-precision plumbing through `InspectSearchAssetsInput`.** The maintenance coordination layer was downgrading the new ms-resolution timestamps to seconds before evaluating the stall threshold, which discarded most of the precision the atomic bump bought us. `InspectSearchAssetsInput` and `evaluate_maintenance_coordination` now thread `now_ms: i64` end-to-end, and the stall threshold comparison is fully ms-precision. Single-mode indexing runs on archives that exceed the v0.6.4 stall threshold no longer false-positive `stalled` in `cass health` / `cass status --json` / the search-side single-flight coordinator.

### Other

- The `## Unreleased` placeholder note added during v0.6.4 has been folded into this entry; the v0.6.3 entry's correction block remains in place as the historical record of the partial-fix → complete-fix transition for cass#256.

## [v0.6.4] -- 2026-05-27

**Critical fix: upstream frankensqlite BtCursor infinite-loop on multi-level B-trees (cass#259), bundled with the v0.6.3-era cass#258 stalled-status liveness work and the cass#257 quality semantic backfill telemetry that landed during the same window.**

### BtCursor forward-progress on multi-level B-trees (cass#259)

Bumped the `frankensqlite` / `fsqlite-types` pin from the published [`0.1.4`](https://crates.io/crates/fsqlite/0.1.4) release up to the newly published [`0.1.5`](https://crates.io/crates/fsqlite/0.1.5) crates.io release, switching back to the registry source (no more git rev pin in `Cargo.toml`; the `[patch.crates-io]` bridge that v0.6.3 carried as a temporary forward-progress hold for `fsqlite-types` is gone). `fsqlite` 0.1.5 contains the upstream [frankensqlite#95 BtCursor forward-progress fix](https://github.com/Dicklesworthstone/frankensqlite/issues/95): a `BtCursor` traversing a B-tree whose root page split into an interior + multiple leaf pages could re-enter the same leaf indefinitely because the cursor stack popped past the interior parent without advancing the parent's child-index cursor before re-descending. The visible symptom on cass was a `cass index` / `cass status --json` / `cass search` process pinning a single core at 100% with zero forward progress on any non-trivial archive (~100 MB+ SQLite DB, or ~50k+ conversations indexed) — the exact wedge profile @blueraz0r reported in #258 and that the v0.6.3 fsqlite 0.1.4 bump did *not* fully close. Reproduces deterministically on a v13 schema once the canonical conversations B-tree grows past its single-leaf-root size; reproducer notes are on the upstream issue. Operators who hit the v0.6.3 wedge should retest under v0.6.4 with no DB surgery required — the cursor fix is purely in the read path and does not require reindexing.

### Forward-progress liveness for wedged rebuilds (cass#258)

@blueraz0r's v0.6.2 [#258 watcher report](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/258) exposed a structural gap in cass's liveness signaling: a wedged indexer (one CPU-bound thread, all other workers parked) was reported as `status: "rebuilding", rebuild.active: true` for 4+ hours because the background `IndexRunLockHeartbeat` thread kept refreshing `index-run.lock`'s `updated_at_ms` field independently of whether the indexing thread was actually making progress. `cass health`, `cass status`, and the maintenance coordination layer all consumed `updated_at_ms` as their liveness signal and were therefore fooled. v0.6.3's fsqlite 0.1.4 bump is the strong candidate to fix the underlying spin (same upstream root cause as #254/#255 — see the v0.6.3 release notes), but the structural liveness gap is fixed here regardless so the next indexer wedge of this shape will no longer be silent.

- **`IndexRunLockGuard` now writes a separate `last_progress_at_ms` field that ONLY the indexing thread updates** — on every `write_metadata`/`set_mode` call (mode/phase transitions the indexer itself initiates are, by definition, forward progress). The background heartbeat refreshes `updated_at_ms=` only and preserves `last_progress_at_ms=` verbatim. A new regression test (`heartbeat_preserves_last_progress_at_ms_field_for_stall_detection`) pins this invariant against future drift.
- **`cass health --robot` and `cass status --json` now report `status: "stalled"`** (distinct from `"rebuilding"`) when the rebuild is nominally active but the indexing thread has been silent for longer than `CASS_REBUILD_STALL_DETECT_SECS` (default 120s, set to 0 to disable). The structured rebuild block also exposes `stalled: bool`, `last_progress_at` (RFC3339), and `last_progress_age_ms`. The `evaluate_maintenance_coordination` layer also degrades stalled snapshots to `Stale` so search-side single-flight callers route around wedged workers instead of attaching to them.
- **`IndexStallWatchdog` no longer short-circuits on `phase_code == 0`.** The previous `if phase_code == 0 || ...` gate at the top of `IndexStallWatchdog::observe` was exactly why #258's watcher emitted zero `stall_detected` events during the 4 h wedge — `phase` never advanced past the Preparing pseudo-phase, so the watchdog stayed silent. The repeat guard `stall_reported_for_phase == Some(phase_code)` still prevents log spam from a single stalled phase. Regression test: `watchdog_fires_on_phase_zero_startup_wedge`.

Tests: `tests/.../search::asset_state::tests::lexical_state_reports_stalled_when_progress_is_stale_despite_fresh_heartbeat`, `..._stays_building_when_progress_is_recent`, `..._does_not_stall_when_legacy_lock_omits_progress_field`, `..._coordination_reports_stale_when_forward_progress_is_stuck`; `indexer::tests::heartbeat_preserves_last_progress_at_ms_field_for_stall_detection`; `stall_diagnostics_tests::watchdog_fires_on_phase_zero_startup_wedge`.

### Quality semantic backfill hardening (cass#257)

Three sub-fixes from @DanielsLoud's comprehensive [cass#257](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/257) proposal landed independently so they can be reverted in isolation if needed. The SQL-shape perf optimizations and batch-watchdog env vars from the same proposal are deferred to a follow-up issue until we have telemetry-driven thresholds.

- **Progress JSONL sink for quality semantic backfill telemetry.** Setting `CASS_SEMANTIC_PROGRESS_JSONL=/abs/path/to/progress.jsonl` appends one JSON object per transition event during semantic backfill. 16 named events (`selection_{start,done}`, `packet_replay_{start,progress,done}`, `embed_batch_{start,done}`, `staging_write_{start,done}`, `checkpoint_save_{start,done}`, `publish_{start,done}`, `error`, `cancelled`, `complete`) carry a wall-clock timestamp, phase + sub-phase classification, batch/row counters, byte counts (so a stalled query is distinguishable from a stalled model), wall-time delta since the sink opened, and a cheap RSS estimate. The sink is silent when the env var is unset, so it has zero cost on the normal operator path. Best-effort writes — a failed write logs at debug and never crashes a backfill that would otherwise succeed.
- **Per-message `last_message_id` checkpoint cursor with durable resume.** The semantic checkpoint manifest now persists the highest canonical message PK embedded in the most recent batch, in addition to the existing conversation offset. Resume strictly filters out messages with `id <= last_message_id`, so an interrupted bounded backfill never re-embeds messages already staged. The manifest format version bumped 1→2; pre-#257 binaries reading a v2 manifest get a clean `UnsupportedVersion` error, and post-#257 binaries reading a v1 manifest fall back to the conversation offset gracefully with a one-shot warning that resume granularity is coarser than ideal until the next checkpoint save.
- **`cass status` quality-tier-aware reporting.** The status JSON now carries two additive fields: `semantic.quality_tier_published` (true when the quality vector index is published and matches the current DB fingerprint, independent of the fast/progressive stack) and `semantic.semantic_only_search_available` (true when at least one tier is queryable). Operators querying with `--mode semantic` against a quality-only published index no longer see the surface incorrectly reporting "building/unavailable" just because the progressive/hybrid stack hasn't been backfilled.

Tests: `tests/cass_257_semantic_progress_jsonl.rs` (sub-fix 1, end-to-end against a fixture corpus), `tests/cass_257_checkpoint_last_message_id.rs` (sub-fix 2, write-kill-restart resume + forward-compat fallback), `tests/cass_257_status_quality_tier_aware.rs` (sub-fix 3, JSON-shape assertions against a quality-only fixture).

## [v0.6.3] -- 2026-05-27

**Critical fixes: v0.6.2 startup panic / indexing-and-query stall (upstream frankensqlite regression) and Windows binary illegal-instruction on pre-AVX2 CPUs.**

- **`cass` no longer panics on startup with "range end index 27 out of range for slice of length 25" (#254).** Bumped the `frankensqlite` / `fsqlite-types` pin from the buggy git rev `b3c841b`/`68426d3e` (which was carried inside v0.6.2 to ship the #252 witness cap) up to the published [`0.1.4`](https://crates.io/crates/fsqlite) crates.io release. `fsqlite` 0.1.4 fixes the upstream [#93 `execute_join_select` panic](https://github.com/Dicklesworthstone/frankensqlite/issues/93): a virtual-table cursor over a v13 schema with an FTS5 vtable was over-counting the row width by the hidden rowid column, producing an off-by-two slice-end index in the join driver. The panic fired on `cass --verbose`, `cass status --json`, `cass search`, `cass stats`, and the `cass index --watch` startup phase for any DB that had an FTS5 virtual table on it (every v0.6.1+ install). The dependency bump landed in commit [`2566b32f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2566b32f); this release tags it and ships rebuilt binaries.
- **Full / incremental / watch rebuilds and `cass search`/`cass stats` no longer spin at ~99% CPU forever on 0/N conversations (#255).** Same root cause as #254 — the panic-then-restart loop inside the upstream frankensqlite query executor presented to operators as an apparent indexing stall: high CPU, growing RSS, zero progress on the `current_conversations` counter, `page_prep_workers: 0`, `controller_mode: pinned_steady`, and `lsof` showing only the SQLite DB plus its lock file (no Tantivy shard FDs). The witness cap (#252 fix) prevented the OOM symptom but the query plan still trapped inside the buggy `execute_join_select` path. The fsqlite 0.1.4 bump unblocks query execution end-to-end. Reproduced on Linux x86_64 (#254 reporter, #255 reporter) and macOS arm64 (#255 reporter follow-up). The 0.1.4 release also carries the FTS5 delete-all+reinsert PrimaryKeyViolation fix ([fsqlite #94](https://github.com/Dicklesworthstone/frankensqlite/issues/94)), which was the secondary failure mode that surfaced once the slice panic was bypassed via DB surgery in the field.
- **Windows binary on pre-AVX2 CPUs (#256) — PARTIAL FIX ONLY; see correction below.** The v0.6.2 `cass-windows-amd64.zip` artifact illegal-instructioned (`STATUS_ILLEGAL_INSTRUCTION` / `0xC000001D`) at process start on Sandy/Ivy Bridge hardware (e.g. Intel Core i7-3770K, 2012). The release workflow now pins the Windows build to `RUSTFLAGS=-C target-cpu=x86-64-v2` — the SSE4.2 + POPCNT microarchitecture level that matches every 64-bit Windows host shipped since ~2009. Linux and macOS jobs were already on the conservative default `x86-64`/`apple-arm64` baseline and do not need changes.

> **⚠️ Correction (2026-05-28):** The `RUSTFLAGS=-C target-cpu=x86-64-v2` constraint above is **necessary but not sufficient** for #256. Reporter @Dlows-Vibe empirically confirmed that v0.6.3 (and v0.6.4) still crash on Ivy Bridge with the same `0xC000001D` exit. Root cause: the `fastembed` feature in `Cargo.toml` enables `ort-download-binaries-rustls-tls`, which downloads **prebuilt Microsoft ONNX Runtime binaries** at build time. Those prebuilts ship with AVX/AVX2/FMA-dispatched code already compiled in — `RUSTFLAGS` only constrains `rustc`'s own codegen and cannot reach object code linked from a vendor prebuilt. The crash fires in static init before any user code runs, which is why even `cass --version` dies.
>
> **Status:** #256 has been reopened. The complete fix requires feature-gating the `fastembed`/`ort` stack so that a separate `cass-windows-amd64-baseline.zip` artifact (no embeddings, pure CPU baseline) can ship for pre-AVX2 hardware. Tracking in v0.6.5. The RUSTFLAGS constraint stays in the workflow as defense-in-depth for the Rust-codegen layer.

## [v0.6.2] -- 2026-05-24

**Critical regression fixes: multi-GB allocation on every SQL query (#252) and silent-exit on `cass mirror prune` (#253).**

- **`cass mirror prune` is no longer a silent no-op (#253).** The CLI dispatcher routed `Commands::Mirror(..)` into the wrong outer branch in `execute_cli` (`src/lib.rs`). The outer arm pattern listed `Mirror(..)` alongside `Index | Search | Pack | ...`, but the inner `match command { ... }` inside that branch had no `Commands::Mirror(..)` arm; the actual dispatch lived in the sibling `_ =>` branch and was therefore unreachable for every mirror invocation. The user-visible symptom was `cass mirror prune` (and every flag combination, including `--dry-run`, `--apply`, `--json`) exiting 0 with empty stdout and empty stderr. Same root cause for `cass import` — `Import(..)` was also wrongly listed in the early arm. Removing both from the early arm pattern lets them fall through to the `_ =>` branch where the dispatch already exists. A new `tests/cli_mirror_prune.rs` integration suite pins the contract that the success path emits a plan/summary and the no-args path errors out with the documented usage message.
- **Multi-GB RSS allocation on every SQL-touching query is gone (#252).** Bumped `frankensqlite` from `c8ce64fd` to [`b3c841ba`](https://github.com/Dicklesworthstone/frankensqlite/commit/b3c841ba), which adds an opt-in `FSQLITE_READ_WITNESS_CAP` env-var cap on the per-cursor `read_witnesses: Vec<WitnessKey>`. On the v0.5.1-bisected `cass stats --json` case, a `SELECT COUNT(*)` over a 3.3 GB index allocated ~5.5 GB RSS because the cursor's witness vec grew one entry per page touched during the B-tree descent (~42-49k `btree_descent` prefetch hints in 5 s, no responsiveness backpressure). cass's `main.rs` now sets `FSQLITE_READ_WITNESS_CAP=16384` by default at process startup (via `std::env::var_os` so any user override wins). cass is a read-mostly analytical workload that does not consume the per-cursor witness cache — the canonical SSI provenance still flows into the pager regardless of this cap, so the cap is safe and does not weaken isolation. Operators who need the historical unbounded behavior can export `FSQLITE_READ_WITNESS_CAP=0` before launching cass.

## [v0.5.2] -- 2026-05-21

**Data-loss fix: stop v0.5.1's quarantine system from permanently dropping active sessions and small JSONLs.**

Two coupled fixes for [#251](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/251), where 63% of `cass index --watch` ingest attempts on macOS were being permanently quarantined as "out of memory", including 2.4 KB files and the JSONLs Claude Code was actively writing to.

- **OOM detection is now typed, not a substring match.** `is_out_of_memory_error` (`src/storage/sqlite.rs`) and `error_is_out_of_memory` (`src/indexer/mod.rs`) walk the `anyhow::Error` chain and look for `frankensqlite::FrankenError::OutOfMemory` via `downcast_ref`, mirroring the existing `retryable_franken_anyhow` pattern. The previous heuristic — `error.to_string().to_lowercase().contains("out of memory")` — caught every error chain whose rendered text included that phrase, including frankensqlite's typed `OutOfMemory` variant emitted for non-process-OOM internal conditions (VFS buffer / VDBE register allocation) and any context layer mentioning memory. Quarantine records now also capture the full `error.chain()` so post-mortem triage shows the actual subsystem instead of the bare "out of memory" line.
- **Active-source filter now has an mtime fallback that catches macOS append-mode writes.** `ActiveSessionSourceFilter::active_writer_reason` (`src/indexer/mod.rs`) consults `metadata.modified()` *first*, before the lsof-fd and advisory-lock probes. If a session JSONL was modified inside `CASS_ACTIVE_SESSION_RECENT_WRITE_WINDOW_SECS` (default `120s`), the filter skips it. Claude Code's macOS writer holds no writable fd that `lsof` advertises and takes no advisory lock, so the previous filter never fired and mid-write JSONLs were ingested, failed mid-parse, and got quarantined.

Both fixes ship together by necessity: tightening OOM detection without the mtime fallback pushes mid-write parse errors back onto the v0.4.7 (#250) hard-error / exit-9 crash-loop path that was the original quarantine system's reason to exist.

## [v0.5.1] -- 2026-05-21

**Watch-mode reliability: no more silent crash-loops, redundant salvage re-scans, or unrecoverable rebuild loops.**

Fixes for three field-reported `cass index --watch` failures on large archives:

- **Silent code-9 exits are gone (#250).** Index failures were logged at `debug!`
  (hidden by default), so a failing watch cycle exited with code 9 and left
  nothing in the log but a `drop_close` warning. Index failures now log at
  **ERROR** with the exit code and full message, and swallowed watch-cycle
  failures log the full error chain plus a "since_ts not advanced this cycle"
  note that explains the frozen-watermark / backlog-re-scan loop.
- **Historical salvage no longer re-scans fully-imported backups (#247).** A
  bundle whose progress checkpoint already covered the backup's entire
  conversation row-id space (daemon OOM-killed before the completion ledger
  marker landed) was re-scanned O(n) on every cycle — 5-12 min per batch with
  `imported=0`. It is now detected via the checkpoint, ledgered, and skipped.
- **Sparse-index rebuilds self-heal instead of looping after OOM (#248).** When
  the live lexical index reads sparse, cass repairs it from the canonical SQLite
  (the source of truth) per the Search Asset Contract; combined with staged-shard
  memory throttling, the repair completes within the host memory budget instead
  of OOM-looping. A completed checkpoint that disagrees with a sparse live index
  now emits a diagnostic warning.

## [v0.5.0] -- 2026-05-20

**`cass index` now protects the canonical SQLite archive instead of silently replacing it.**

A `--full` rebuild that detected an unhealthy current-schema canonical database
used to back it up and start over from an empty archive. Because the cass
archive can be the only surviving copy of conversations whose original agent
logs were pruned, retired, or truncated (see *Remote Archive Safety* in the
README), a transient health blip — a connection dropped mid-transaction, an OOM,
or a lock — could trigger an automatic wipe-and-start-empty of the source of
truth, buried in a `.bak` the operator never knew was created. This release
makes that case fail loudly and route through the archive-first `cass doctor`
recovery model instead. Derived lexical (Tantivy) and semantic (vector) indexes
continue to self-heal and rebuild from SQLite exactly as before — only the
canonical source-of-truth archive is now off-limits to automatic replacement.

This is the behavior change that warrants the minor version bump: the muscle
memory of "`cass index --full --force-rebuild` fixes everything" now stops one
step earlier and hands corruption recovery to `cass doctor`.

### Changed

- **`cass index --full` no longer auto-replaces an unhealthy canonical archive.**
  When a full rebuild detects an unhealthy current-schema database, indexing now
  stops with exit code 5 (`kind: storage`, non-retryable) and a message routing
  operators to `cass doctor check --json` for a read-only diagnosis, then a
  doctor repair plan or explicit backup restore — instead of backing the archive
  up and starting empty. `--force-rebuild` is explicitly no longer a
  corruption-repair backdoor. Removes `reopen_fresh_storage_for_full_rebuild`.
- **Orphan foreign-key self-heal (cass#202) is now blocking for the run.** A
  failed orphan-FK sweep previously logged a warning and continued; it now aborts
  the index run before any further writes (exit code 5, retryable after freeing
  memory/disk), because a connection dropped mid-transaction can OOM-poison every
  subsequent run.
- Exit-code-5 guidance in the README and `docs/LIMITS.md` now points at
  `cass doctor check --json` and archive repair/restore rather than
  `cass index --full --force-rebuild`.

### Added

- **Pre-index disk-headroom check.** Indexing refuses to start when the
  filesystem holding the cass data directory has less free space than required
  (default floor 512 MB, scaled to archive size), so SQLite, WAL, and
  lexical-scratch writes cannot fail mid-commit (exit code 14, retryable; bypass
  with `CASS_INDEX_SKIP_DISK_HEADROOM_CHECK=1`).
- **TUI swarm cockpit** seeds on `SwarmEntered` and now renders explicit empty
  and evidence-gap states ([f6568f73](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f6568f73)).

### Fixed

- **index**: account for streaming-producer memory before flush; preserve ingest
  on active and OOM-affected sources; quarantine non-watch poison sessions so a
  single bad session no longer stalls a run.
- **search**: auto-cap Tantivy writer threads by available memory; stop the
  search dispatcher from forcing JSON output when `--display` is set
  ([#245](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/245)).
- **storage**: avoid fragile frankensqlite query shapes during indexing;
  paginated bulk orphan-FK deletion replaces per-row deletes.
- **cli/daemon/models**: dispatch `cass daemon` in both routing branches; wire
  reranker model install.

### Internal

- **ci**: honor governed rebuild worker counts in tests; coverage-aware perf
  tests with lower Tantivy thread bounds; hardened SSH e2e and analytics
  guardrails; install UBS via its upstream `install.sh`.
- **docs**: corrected the `cargo install` invocation (the crate is
  `coding-agent-search`); backfilled the v0.4.8 changelog entry.

## [v0.4.8] -- 2026-05-16

**Stop chained orphan-sidecar growth from frankensqlite Windows VFS lock files.**

A long-running cass install on Windows NTFS could accumulate ~789k orphan files
(195 GB observed) under the data directory. The shape was `*-lock-pending`,
`*-lock-pending-lock-pending`, `*-lock-pending-lock-pending-lock-pending`, …
growing without bound across reindex sessions. Root cause was a two-way
interaction: frankensqlite's Windows VFS leaked three advisory-lock sidecars
per transient DB file (e.g. each `VACUUM INTO` backup), and cass's
`historical_bundle_root_paths` re-enumerated those orphan sidecars as
"backup roots" and reopened them — which spawned a fresh set of sidecars on
top of the orphan path, chaining indefinitely.

This release closes the cass side. The frankensqlite side (the actual leak
fix in `Vfs::delete`) ships in frankensqlite `fsqlite-vfs` 0.1.5 / commit
[`64363595`](https://github.com/Dicklesworthstone/frankensqlite/commit/64363595);
cass continues to pin frankensqlite by git rev, so picking up the full fix
on the cass side will require a follow-up rev-bump.

### Fixed

- **storage**: `historical_bundle_root_paths` now skips frankensqlite's three
  Windows advisory-lock sidecars (`-lock-shared`, `-lock-reserved`,
  `-lock-pending`) alongside the standard `-wal`/`-shm` filter, so an orphan
  sidecar can no longer be misidentified as a backup root and reopened.
  Reported by @oysteinkrog with a real 789k-file production reproduction; closed
  via #236 with an independent reimplementation
  ([commit](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/37b42058)).
  `is_backup_root_name` is intentionally left untouched so the existing
  `cleanup_old_backups` rotation continues to reap any pre-existing orphan
  lock sidecars already on disk in the field.

### Internal

Bug-fix rollup since v0.4.7 (none of these are direct user-facing fixes but
they shipped on this tag):

- **indexer**: surface disabled-connector exclusions; preserve watermarks
  with scan exclusions; unblock large streaming source scans.
- **installer**: validate Windows zip layout before extraction; prefer
  canonical Windows binary name; install exe basename on Windows POSIX
  shells; support legacy Windows exe in POSIX installer; avoid eager zip
  entry type binding; reject exe payloads off Windows; reject non-exe
  payloads on Windows; prefer platform binary after extraction; prefer
  legacy exe on Windows POSIX shells.
- **fts**: stream-based rebuild + pass-15/16/17 doctor `cleanup_apply` work.
- **ci**: gate UBS on changed-file regressions; release workflow inspects
  all matching releases before publish.

## [v0.4.7] -- 2026-05-14

**Registry and source-release alignment for the v0.4.6 publication fix.**

The `v0.4.6` tag remains immutable, but crates.io publication required one
more dependency and build-script correction after that tag. This patch release
cuts the registry-ready source from the matching commit instead of mixing
post-tag source into the `v0.4.6` release line.

### Fixed

- **crates.io installation**: publish against `franken-agent-detection` 0.1.7
  so the enabled `chatgpt` connector feature resolves from crates.io instead of
  depending on an unpublished registry feature set.
- **registry package verification**: allow Cargo's packaged manifest rewrite for
  git dependencies with explicit registry versions while keeping local
  path/git dependency contract checks strict during normal development.
- **fresh source reproducibility**: replace wildcard dependency constraints with
  the current resolved minimums and include the required source files in the
  package manifest so `cargo install coding-agent-search --version 0.4.7
  --locked` has a stable registry surface.

## [v0.4.6] -- 2026-05-14

**Windows release-build fix for the v0.4.5 publication attempt.**

The `v0.4.5` tag remains immutable, but local fallback release builds uncovered
that CASS's direct vendored OpenSSL dependency was Unix release packaging glue,
not application logic. Keeping it active on Windows forced MSVC cross-builds
through OpenSSL's `VC-WIN64A` source build and blocked a real PE artifact.

### Fixed

- **Windows MSVC release builds**: scope the direct vendored OpenSSL dependency
  to non-Windows targets while preserving static OpenSSL linking for Unix
  release binaries.

## [v0.4.5] -- 2026-05-13

**Release-integrity fix for the v0.4.4 publication attempt.**

The `v0.4.4` tag remains immutable, but `main` received one more doctor cleanup
fix before the binary fallback build completed. This patch release keeps the
macOS CoreML link fix from v0.4.4 and publishes artifacts from the matching
post-tag commit instead of mixing untagged code into v0.4.4 assets.

### Fixed

- **Doctor cleanup journaling diagnostics**: cleanup-apply now logs structured
  warnings when `RunStarted` or `RunEnded` journal appends fail, so operators can
  see why crash recovery would otherwise classify a run as malformed or
  indefinitely in-flight.

## [v0.4.4] -- 2026-05-13

**Release-publication fix for the v0.4.3 stability work.**

The `v0.4.3` tag was already pushed before the macOS release builder exposed a
native link failure in the ONNX Runtime static archive. This patch release keeps
the v0.4.3 issue fixes intact and adds the missing macOS CoreML framework link
hint so Apple Silicon release artifacts can be built without rewriting the
already-pushed tag.

### Fixed

- **Apple Silicon release builds**: emit a macOS-only `CoreML` framework link
  hint from `build.rs` because the aarch64 ONNX Runtime static archive used by
  `ort-sys` references CoreML classes while `ort-sys` currently emits only
  Foundation.

## [v0.4.3] -- 2026-05-13

**Stability release for the v0.4.2 indexing, doctor, and connector reports.**

This release resolves the recent open GitHub issue cluster around watch indexing,
Codex/OpenCode ingest, doctor recovery, raw-mirror retention, and schema drift.

### Added

- **Raw-mirror retention tooling**: `cass mirror prune` now provides explicit
  dry-run/apply plans, `--keep-tag` pinning, a 7-day safety hold-down, audit
  logging, and doctor/stat surfaces for raw-mirror storage growth
  ([#221](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/221)).
- **Codex ingest trace mode**: `cass index --json --robot-trace-ingest` emits
  per-batch NDJSON with `batch_n`, `batch_msgs`, `wall_ms`,
  `lookups_against_global`, and detailed duplicate-lookup counters for future
  performance bisects ([#228](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/228)).
- Archive-first doctor documentation: the recovery runbook and README now
  describe the doctor v2 command suite, candidate-based repair flow,
  fingerprinted restore/cleanup/archive export workflows, source-pruning and
  sole-copy warnings, support-bundle handoff, and the rule that cass preserves
  archive evidence before attempting repair.

### Changed

- **OpenCode support**: cass now pins `franken-agent-detection` to a revision
  that understands the current Drizzle-backed `opencode.db` schema
  ([#227](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/227)).
- **Claude discovery resilience**: the pinned detector now keeps
  `$HOME/.claude/projects` as a fallback when `XDG_CONFIG_HOME` is set, so
  isolated automation profiles do not accidentally hide existing Claude Code
  histories.
- **Dependency refresh**: routine library updates include `lru 0.18`,
  `fastembed 5.13.4`, `pbkdf2 0.13`, `wide 1.4`, `assert_cmd 2.2.2`,
  `blake3 1.8.5`, `clap_complete 4.6.5`, and the latest compatible OpenSSL
  crate line.
- Doctor migration guidance now treats historical cass archives, raw-session
  mirrors, backup bundles, receipts, and source ledgers as preservation targets.
  Existing data dirs migrate additively; derived assets can be rebuilt through
  planned doctor workflows, but recovery recipes should not instruct users to
  hand-remove archive paths or provider session logs.

### Fixed

- **Watcher OOM progress**: watch ingest now processes bounded chunks, splits
  out-of-memory batches recursively, quarantines irreducible oversized records,
  and still advances the high-water mark after partial success
  ([#218](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/218)).
- **Token-column drift**: schema repair restores missing `conversations`
  token-total columns so upgraded/downgraded archives can resume ingest
  ([#222](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/222)).
- **Duplicate message/index invariants**: batched persistence refreshes partial
  pending lookups, keeps duplicate `(conversation_id, idx)` handling aligned
  with SQL uniqueness, and raises stale-low lexical shard footprints before
  rebuild planning
  ([#212](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/212),
  [#226](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/226)).
- **Post-rebuild incremental stalls**: the streaming byte limiter no longer
  loses wakeups during repeated shrink/grow controller updates
  ([#213](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/213)).
- **Doctor/search hints**: removed stale `--mode lexical` repair hints from
  status/doctor guidance where default hybrid fail-open behavior is the correct
  operator path.

### Testing

- Added regression coverage for watch OOM splitting, schema repair, duplicate
  message merging, shard-footprint planning, byte-limiter wakeups, raw-mirror
  pruning/doctor warnings, OpenCode Drizzle ingest, and Codex ingest tracing.
- Regenerated robot JSON and robot-doc goldens for the new CLI/docs contract.

## [v0.3.7] -- 2026-04-23

**Indexer stall observability + zero-writer deadlock fix.**

Cuts a release from current `main` so reporters hitting the [#196](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/196) "phase:indexing, current:0/N indefinitely" shape get the new forensic machinery and a credible root-cause candidate.

### Added

- **Stall-detection watchdog for `cass index --json`.** Emits a one-shot `stall_detected` NDJSON event when no forward progress has been observed for `CASS_INDEX_STALL_DETECT_SECS` (default 120s; `0` disables). The event carries an on-disk snapshot — lexical rebuild checkpoint (parsed when ≤64 KiB), Tantivy segment count/bytes, and the index-run lock file — plus a hint with strace/gdb/`/proc/<pid>/stack` snippets so operators hitting the hang can attach a live stack to the issue. Latched once per phase, reset on phase transitions, never cancels the run ([`ae411287`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ae411287)).

### Fixed

- **Zero-writer connection-manager deadlock.** `FrankenConnectionManager::new` now clamps `max_writers < 1` up to 1 and pre-fills the bounded writer-token channel accordingly. Previously, opening a connection manager with `max_writers: 0` left the writer-token channel empty, so the first writer acquisition blocked forever against an empty semaphore. Candidate root cause for [#196](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/196) ([`fd3196fb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fd3196fb)).
- **Indexer lexical manifest**: crash-safe rebuild manifest publish + propagate persistence failures instead of swallowing them ([`6decefa8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6decefa8)); sharded rebuild also persists the equivalence ledger and generation manifest ([`75262206`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/75262206)).
- **Semantic backfill**: warn on NULL `created_at` during semantic backfill instead of silent drift ([`ff156d29`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ff156d29)).
- **Search pre-cache**: propagate pre-cache reload failures instead of silently continuing ([`7ec6163f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7ec6163f)).
- **CLI robot output**: `--aggregate` rejects unknown fields as a usage error instead of silently dropping them ([`d3e8dc31`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d3e8dc31)); `--dry-run` robot output stays reproducible ([`e068eb83`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e068eb83)).

### Testing

- New proptest coverage for indexer memoization serde round-trips and quarantine summaries ([`a5522d71`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a5522d71)).
- Pinned WAL-compaction ordering for small-final resume publish ([`dc0dd881`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/dc0dd881)).
- Connector and query parser fuzz harnesses added ([`d698f59a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d698f59a)).

---

## [v0.3.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.3.0) -- 2026-04-12

**GitHub Release** with downloadable binaries.

This release line focuses on semantic-search concurrency safety, legacy-data correctness, new resume ergonomics, and making the release pipeline fail early instead of cutting broken or partially-updated releases.

### Search and concurrency

- **Semantic search deadlock / TOCTOU hardening**: reduce semantic-search lock scope, add context-token validation across lazy loaders, make two-tier cache availability mode-aware, and add regression coverage for stale-context and cache-poisoning races
- **Retry storm mitigation**: replace deterministic SQLite retry sleeps with shared jittered exponential backoff for `Busy`, `BusySnapshot`, and related write-conflict paths
- **Stale lock recovery**: reap dead-owner `index-run.lock` metadata on read so stale lock files stop wedging search and health flows
- **Query correctness**: NFC-normalize queries and harden empty-index health/status detection

### CLI, data quality, and indexing

- **`cass resume`**: add a CLI subcommand that resolves a session path into a ready-to-run harness resume command, then harden it with UUID validation, false-positive guards, and structured diagnostics
- **Legacy NULL-agent correctness**: fix search, UI, export, stats, context loading, salvage, and related-session paths that previously dropped or crashed on rows with `NULL agent_id`
- **Indexer / FTS rebuild reliability**: fix large-batch OOMs, zero-row batch aborts, repeated full-rebuild loops, and several frankensqlite materialization-heavy query paths

### Release engineering

- **Release workflow hardening**: require `HOMEBREW_TAP_TOKEN` before cutting a release, clone all sibling path dependencies in every release job, and avoid failing post-release on a missing Homebrew dispatch token
- **Installer fallback**: stop probing for a non-existent Intel macOS prebuilt and fall back cleanly to source builds instead
- **Crates publish readiness gate**: validate `cargo package` before attempting `cargo publish` so the workflow warns and skips instead of failing when the current dependency graph is not registry-ready

---

## [v0.2.7](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.7) -- 2026-04-05

**GitHub Release** with downloadable binaries.

Validation release focused on proving the 0.2.6 database/indexing repairs hold under end-to-end conditions and shipping the new regression coverage as part of a fully green release gate.

### Test coverage

- **Duplicate `fts_messages` migration repair, end to end**: add a full CLI regression that injects the legacy duplicate-schema corruption, proves stock SQLite clients fail, runs `cass index` to repair the database, and then verifies health, FTS readability, and post-repair incremental indexing/search behavior
- **Remote `source_id` FK safety across both persistence paths**: add detailed serial and `BEGIN CONCURRENT` regressions that prove unknown non-`local` sources are auto-registered exactly once, preserve provenance, and keep `foreign_key_check` clean
- **Incremental watch/index stability after `autocommit_retain` shutdown**: add a repeated idle `watch --watch-once` regression that verifies `autocommit_retain` is actually disabled, idle cycles stay healthy, and newly appended content is still ingested correctly

### Release engineering

- Re-run the full release gate through `rch`, including `cargo fmt --check`, full `cargo test`, `cargo check --all-targets`, and `cargo clippy --all-targets -- -D warnings`
- Harden the remote test gate by moving `TMPDIR` and `CARGO_TARGET_DIR` off `tmpfs` for the full-suite run so release validation is not derailed by worker RAM-disk exhaustion during link steps

---

## [v0.2.6](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.6) -- 2026-04-03

**GitHub Release** with downloadable binaries.

Stability release focused on hard database failures in the 0.2.5 upgrade path, incremental indexing reliability, and getting the full test suite back to green.

### Bug fixes

- **V14 FTS migration repair**: Fix duplicate `fts_messages` schema rows left behind by older upgrade paths and harden the frankensqlite-owned rebuild/recovery flow so upgraded databases remain readable instead of tripping `malformed database schema (fts_messages)` on open
- **Incremental source FK guard**: Register non-`local` `source_id` values during batched incremental persistence so watcher-driven indexing no longer crash-loops on `FOREIGN KEY constraint failed`
- **Incremental writer memory stability**: Disable `autocommit_retain` on supported frankensqlite connections and tighten writer lifecycle behavior to stop the watch/index incremental path from retaining unbounded MVCC snapshots and running out of memory
- **Readonly/maintenance-state regressions**: Scope maintenance locks to the active database, prefer heartbeat timestamps in fallback metadata, and fix several readonly/write-path regressions that were cascading through UI, export, and search tests
- **Watch/index correctness**: Harden watch-once semantics, checkpoint refresh behavior, and fixture validity so incremental indexing matches the intended runtime contract

### Test and release engineering

- Reconcile outdated integration expectations with current frankensqlite behavior, including storage migration, watch E2E, pages/search, and robot-mode coverage
- Fix doctests, clippy regressions, and non-test utility bins so `cargo test`, `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check` all pass cleanly before release

---

## [v0.2.5](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.5) -- 2026-03-28

**GitHub Release** with downloadable binaries.

Hot-fix release addressing FTS5 regression and release infrastructure issues from v0.2.4.

### Bug fixes

- **FTS5 shadow-table corruption**: Close frankensqlite handle before rusqlite FTS schema mutation to prevent shadow-table corruption ([`fb7f431`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fb7f4311))
- **FTS cleanup robustness**: Replace `writable_schema` FTS cleanup with `DROP TABLE` + add duplicate schema regression test ([`437758e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/437758e9))
- **Watch-once mtime watermark bypass**: Force `since_ts=None` in watch-once mode so old messages are found regardless of mtime watermarks ([`f66ce17`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f66ce17e))
- **Install checksum fallback**: Add `SHA256SUMS` (no `.txt` extension) as checksum fallback for installer verification ([`4aaa07e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4aaa07e4))
- **v0.2.4 Linux x86_64 binary was aarch64** (issue [#140](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/140)): Release workflow now adds a post-build architecture verification step to prevent cross-architecture packaging errors

### Refactoring

- **Unified DB engine**: Remove rusqlite FTS dual-backend; make frankensqlite sole DB engine with targeted watch-once fast path and local source scanning ([`a0aa6f6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a0aa6f63))

### Performance

- **Bulk import optimization**: Defer WAL checkpoints and Tantivy updates during bulk imports; add fast schema probe to bypass recovery path ([`8a1c0e0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8a1c0e04))

### Scripts

- **Resumable watch-once batch driver**: Add resumable watch-once batch driver for large session tree reconciliation ([`ca94cd2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ca94cd23))
- **Memory-aware autotuning**: Add memory-aware autotuning and per-root state isolation to watch-once batch driver ([`65c3fad`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/65c3fadc))

---

## [v0.2.4](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.4) -- 2026-03-27

**GitHub Release** with downloadable binaries.

### Bug fixes

- **INSERT...SELECT UPSERT/RETURNING fallback** (#134): Convert multi-row `INSERT OR IGNORE` to row-wise execution for frankensqlite compatibility ([`f4e1452`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f4e1452e))
- **Cross-database rowid watermark**: Remove invalid cross-database rowid comparison; force autoindex on message fetches ([`f4424ee`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f4424ee9))
- **Auto-repair missing analytics tables** when schema version markers lie ([`8d36a04`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8d36a04c))
- **FrankenStorage connection handling**: Explicitly close all connections instead of relying on Drop ([`7f2a589`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7f2a5899), [`92a4173`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/92a41737))
- Include `extra_json` in conversation character count ([`d744ea7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d744ea78))
- Suppress frankensqlite internal telemetry in default log filter ([`b4bde82`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b4bde82c))
- Drop and recreate FTS on full reset; batch historical imports with queryable-first sort ([`06564e6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/06564e63))

### New features

- **Historical session recovery toolkit**: Recover sessions from historical bundles ([`548d50b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/548d50b9))
- **Database health integration**: quick_check, FTS consistency repair, historical bundle watermark probing ([`4c91ad3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4c91ad30))
- **Crush connector**: Integrate Crush connector from franken_agent_detection ([`dfe9cff`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/dfe9cffa))
- **Resumable lexical rebuild**: Durable checkpoints for lexical rebuild and historical salvage ([`d192703`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d192703f))
- **Seed canonical DB** from best historical bundle via VACUUM INTO ([`d4e7126`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d4e7126c))

### Performance

- Replace `COUNT(*)` rebuild fingerprint with fs stat; lightweight conversation projection ([`cec08ac`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cec08ac4))
- Batch message fetching and multi-threshold commit triggers for lexical rebuild ([`bc48c67`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bc48c670))
- Restructure daily stats rebuild to co-locate message scanning with conversation batches ([`7959d04`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7959d04b))

---

## [v0.2.3](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.3) -- 2026-03-24

**GitHub Release** with downloadable binaries.

Incremental reliability release covering streaming, indexing, and UI fixes since v0.2.2.

### Search and indexing

- **FTS5 contentless mode (schema V14)**: Full-text search tables migrated to contentless mode, reducing DB size while preserving query performance ([`5a30465`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5a304657))
- **LRU embedding cache**: Progressive search caches ONNX embeddings in an LRU to avoid redundant inference ([`a8f7a52`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a8f7a522))
- **Expanded query pipeline**: Major search query expansion with improved progressive search integration, phase coordination, and daemon worker simplification ([`d937265`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d9372655), [`c590ccd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c590ccd8), [`bd9ab48`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bd9ab484))
- **NaN-safe score normalization**: Prevent NaN from propagating through blended scoring paths ([`1eb68a9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1eb68aa9))
- **Penalize unrefined documents**: Two-tier blended scoring now down-ranks documents that were never refined ([`b0c612c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b0c612cd))
- **Parallel indexing**: Indexer processes multiple connector sources concurrently ([`40627d2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/40627d25))

### TUI and user interface

- **HTML/PDF export pipeline rewrite**: Complete overhaul of export rendering with improved layout and PDF support ([`98757e6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/98757e67))
- **TUI search overhaul**: Redesigned search interaction with improved result rendering ([`40627d2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/40627d25))
- **Analytics dashboard expansion**: Additional chart types, structured error tracking, and improved layout ([`b393593`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b3935935), [`f073b99`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f073b994))
- **Click-to-position cursor**: Click anywhere in the search bar to place the cursor, with pane-aware hover tracking ([`69d2518`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/69d25182))
- **UltraWide breakpoint**: New layout breakpoint for ultra-wide terminals with style system refactoring ([`baf3310`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/baf33104))
- **Sparkline bar chart in empty-state dashboard** ([`3fb1c44`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3fb1c447))
- **Footer HUD lanes**: Conditional footer HUD with compact formatting and refined empty-state display ([`bf314fb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bf314fba))
- **Search-as-you-type supersedes in-flight**: New queries cancel stale in-flight requests ([`e163926`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e163926c))
- **Alt+? help toggle** and consistent dot-separator detail metadata ([`a293bce`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a293bce4))

### Health and storage

- **WAL corruption detection**: Degraded health state reported when WAL corruption is detected ([`a738a9b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a738a9b0))
- **Pages subsystem expansion**: Config input, encryption, and export improvements ([`426d6fe`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/426d6fe5))

### Export

- **Skill injection stripping**: Proprietary skill content is stripped from HTML, Markdown, text, and JSON exports ([`dd568dc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/dd568dc8), [`e1886a0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e1886a0e))
- **Accurate message-type breakdown** in HTML export metadata ([`8b81ed7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8b81ed77))
- **Legible code blocks without CDN dependencies** ([`3f690e9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3f690e91))

### Dependency migration

- **Rusqlite to frankensqlite**: Complete migration of remaining `src/` and test files ([`e372307`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e3723076), [`232bdd1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/232bdd16))
- **Reqwest removal**: HTTP calls migrated to asupersync; reqwest eliminated from the dependency tree ([`80d9885`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/80d98854), [`dc90e9f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/dc90e9f7))

### Bug fixes

- **Watch mode**: Replace `thread::sleep` throttle with `recv_timeout` cooldown to prevent event loss ([`89c78cf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/89c78cf0))
- **Watch mode**: Add `--watch-interval` throttle to prevent CPU burn ([`40f35f8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/40f35f8f))
- **Backup cleanup**: Skip directories and WAL/SHM sidecars; tighten retention assertion ([`a5c9e75`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a5c9e756), [`2ad0bf6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2ad0bf66))
- **Windows**: Safe atomic file replacement for config and sync state ([`9353938`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/93539383))
- **XSS prevention** in simple HTML export and defensive string slicing ([`4fcc026`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4fcc026e))
- **UTF-8 panic** in `smart_truncate` and silent rowid failures fixed ([`c874303`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c8743037))
- **Display-width correctness**: `shorten_label` and dashboard truncation use `display_width` instead of `chars().count()` ([`7d89643`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7d896438), [`76d8671`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/76d86714))
- Zero compiler warnings achieved ([`3c83c68`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3c83c680))

---

## [v0.2.2](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.2) -- 2026-03-15

**GitHub Release** with downloadable binaries.

### Security

- **Secret redaction**: Secrets detected in tool-result content are redacted before DB insert ([`eb9444d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/eb9444d0))

### Storage and database

- **FTS5 on FrankenSQLite**: Register FTS5 virtual table on frankensqlite search connections; fix doctor diagnostics ([`f3acfec`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f3acfecb), [`0773593`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/0773593c))
- **Doctor improvements**: Chunked FTS rebuild to prevent OOM; ROLLBACK on failed rebuild; correct SQL ([`3e736ab`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3e736ab4), [`afad4e9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/afad4e9a), [`75e2008`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/75e20085))
- Replace `sqlite_master` queries with direct table probes ([`892d1bd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/892d1bd0))

### Safety and reliability

- Replace unwrap calls with safe error handling across search, export, timeline, and tests ([`300caa4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/300caa4b), [`900abdf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/900abdfa))
- Null-safety guards in router, service worker, and perf tests ([`c5f64c3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c5f64c35))

### UI

- **Colorblind theme redesign**: Palette redesigned for deuteranopia/protanopia; fix preset cycling ([`6807be3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6807be3f))
- Missing-subcommand hints for the CLI ([`c0cf17a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c0cf17a3))

### Export

- Load sessions from DB instead of JSONL; optimize rendering ([`3338ac3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3338ac38))

### Bug fixes

- Correct stale detection grace period and redact JSON keys ([`cf5fc17`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cf5fc17c))
- Eliminate daemon connection cloning; handle requests concurrently ([`87e8b3d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/87e8b3df))
- Fix hash encoding, memory tracking, score fallback, and SSH keepalive ([`bab8953`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bab89538))
- Harden pages decrypt, preview server, and exclusion API ([`827ece2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/827ece29))

---

## [v0.2.1](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.1) -- 2026-03-09

**GitHub Release** with downloadable binaries.

### Connectors

- **Kimi Code and Qwen Code** re-export stubs added ([`886af59`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/886af59e))
- **Copilot CLI** connector module ([`e87d6f1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e87d6f18))

### Semantic search

- **Incremental embedding in watch mode**: Semantic index updates as new sessions arrive ([`d746f99`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d746f993))

### Accessibility

- **Colorblind theme preset** for deuteranopia/protanopia ([`0133256`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/01332563))

### Release infrastructure

- Statically link OpenSSL to eliminate `libssl.so.3` runtime dependency ([`efe5d32`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/efe5d321))
- Lower ARM64 glibc floor to 2.35 ([`074a678`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/074a6781))
- Use ubuntu-24.04 runners for Linux release builds ([`050db98`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/050db985))

### Bug fixes

- Make TUI resize evidence logging opt-in to prevent disk exhaustion ([`c343ac9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c343ac92))
- Consume Enter and navigation keys in export modal ([`fc2b3d6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fc2b3d67))
- Include "tool" role messages in all export formats ([`e32ee69`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e32ee693))
- `health --json` now reports real DB stats; expand skips non-message records ([`6ce238b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6ce238b9))
- Fix Scoop manifest URL and PowerShell checksum verification ([`7bd3a02`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7bd3a028))
- Fix installer temp path for Windows provider-neutrality ([`d4b5b5e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d4b5b5eb))

---

## [v0.2.0](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.2.0) -- 2026-03-02

**GitHub Release** with downloadable binaries. Major milestone: complete migration from `rusqlite` to `frankensqlite`.

### FrankenSQLite migration (headline change)

- Full replacement of rusqlite with frankensqlite across all modules: storage, pages, analytics, bookmarks, secret scan, summary, wizard, and lib.rs ([`e5789a7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e5789a7f), [`39d3bb0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/39d3bb01), [`6657c98`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6657c980), [`89c1a0f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/89c1a0fb))
- `FrankenStorage` type alias replaces `SqliteStorage`; `fparams!` macro replaces `params!`; `BEGIN CONCURRENT` transaction support ([`e5789a7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e5789a7f), [`51cf9d5`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/51cf9d54))
- Full V13 schema, transaction support, and compatibility gates ([`e5789a7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e5789a7f))
- Path dependencies converted to git dependencies for release ([`81f2560`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/81f25604))

### Search

- **Two-tier progressive search**: Combines fast lexical search with semantic refinement ([`653836f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/653836fb))
- Robust empty-index handling and dynamic SSH probe paths for `TwoTierIndex` ([`2b6d8a6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2b6d8a67))
- Normalize embedding scores in two-tier search refinement ([`ee3b1ce`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ee3b1ce5))
- Bypass BM25 for empty queries; show date-sorted results instead ([`d1c4627`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d1c46277))

### Connectors

- **Pi-Agent**: Recursively index nested Pi-Agent session subdirectories ([`4990fdf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4990fdfc))

### Export

- **Export tab**: HTML/Markdown export keybindings added to TUI ([`98863d3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/98863d39))
- Load conversations from indexed database with illustration ([`1502b29`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1502b295))
- Prevent silent file overwrites with no-clobber retry (up to 1024 collisions) ([`c4dfde7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c4dfde78))
- Eliminate export path/status race in detail modal ([`1579a08`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1579a08a))

### TUI

- **Workspace filtering**, WCAG theme fixes, and daemon hardening ([`690506f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/690506f0))
- Real-time indexer progress bar, help popup scrollbar ([`71d779b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/71d779be))
- Word-jump navigation, richer empty states, Unicode display fixes ([`e37b817`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e37b8176))
- Download progress clamped to 100% ([`5180a5d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5180a5dd))

### Bug fixes

- Runtime AVX CPU check with clear error message ([`e0dfc91`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e0dfc918))
- Handle `limit=0` (no limit) in cursor pagination ([`2232ec0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2232ec00))
- Case-insensitive comparison for agent detection from paths ([`c1a18b3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c1a18b3e))
- Handle nullable workspace field in SQLite search results ([`e720b3b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e720b3bd))
- Replace `softprops/action-gh-release` with `gh` CLI to fix missing releases ([`ff74417`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ff74417a))
- Fallback to message timestamps when conversation start time is missing ([`e0d1232`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e0d12325))
- Prevent stale raw event replay in TUI ([`044bda5`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/044bda50))

---

## [v0.1.64](https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.1.64) -- 2026-02-01

**GitHub Release** with downloadable binaries (re-created after the `softprops/action-gh-release` draft bug).

### Connectors

- **ClawdBot** connector for ClawdBot coding-agent sessions ([`4744ff5`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4744ff51))
- **Vibe** connector for Vibe coding sessions ([`38d44bb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/38d44bb9))
- **ChatGPT web export** import command ([`002f12c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/002f12c8))

### HTML export redesign

- Message grouping with tool badge overflow rendering ([`aee1701`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/aee17014))
- Tool badge popover JavaScript for inline tool-call inspection ([`e9e8ad6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e9e8ad6f))
- Search-hit message glow highlighting ([`86966bb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/86966bb4))
- Upgraded typography, popover positioning, CSS fallbacks ([`ace08db`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ace08db1))

### Deployment

- **Cloudflare Pages**: Direct API upload with CLI flags for deployment configuration ([`7776fe8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7776fe86), [`48e02db`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/48e02db9))

### Search

- **Two-tier progressive search** introduced ([`653836f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/653836fb))
- Reranker registry with bake-off eligible models ([`34a3545`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/34a3545c), [`4ea6110`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4ea6110a))
- Embedder registry for model bake-off ([`809ba65`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/809ba658))

### Infrastructure

- **LazyDb**: Deferred SQLite connection for faster TUI startup ([`03e17b4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/03e17b49))
- **Stale detection system** for watch daemon ([`320b8bd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/320b8bdf))
- Daemon module gated behind `#[cfg(unix)]` for Windows compatibility ([`3f51c76`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3f51c764))
- Doctor: detect and recreate missing FTS search table ([`6b1541f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6b1541fe))
- Switched from Rust nightly to stable toolchain ([`5983515`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/59835155))
- Bake-off evaluation framework with `EMBEDDER` env var for semantic index ([`260da55`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/260da553), [`125a8b6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/125a8b62))

### Bug fixes

- Deterministic sort order with `total_cmp` and index tie-breaking ([`7d92b53`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7d92b53f))
- Harden arithmetic operations and sanitize socket path ([`81a055b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/81a055ba))
- Safe integer casts with `try_from` and hardened SQL LIKE escaping ([`743702a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/743702ac), [`32e0e70`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/32e0e704))
- Harden JS initialization and search/popover behavior in HTML export ([`5a24996`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5a249963))
- Bakeoff division-by-zero in latency calculation ([`df836fe`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/df836fed))

---

## v0.1.50 -- 2026-01-04 (tag only)

### Connectors

- **Factory (Droid)** connector and **Cursor v0.40+** support ([`85dd4cb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/85dd4cb1))

### Performance

- Batched transaction support with debug logging ([`97e1926`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/97e1926d))
- Centralized connector instantiation ([`9f264ad`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9f264ade))

### Bug fixes

- Windows double-keystroke, Codex export, and Amp connector issues ([`cc9250d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cc9250d1))
- Make Cursor `source_path` unique per conversation ([`0448767`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/04487672))

---

## v0.1.36 -- v0.1.48 (2025-12-17 to 2025-12-30, tags only)

Rapid-fire release cycle focused on CI/CD and cross-platform builds. Most tags in this range are single-commit CI fixes.

### Semantic search (v0.1.36)

- **Semantic search infrastructure**: Embedder trait, hash embedder, canonicalization, and HNSW index foundation ([`e75f20b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e75f20b0), [`e28c883`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e28c8832))
- **WSL Cursor support** and chained search filtering ([`322ffa4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/322ffa4c))
- **Roo Cline** and Cursor editor connector support ([`bf27e5d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/bf27e5d3))

### Remote indexing (v0.1.36)

- Support for remote sources with improved scanning architecture ([`43ba1c1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/43ba1c18))
- Dynamic watch-path detection via `root_paths` in `DetectionResult` ([`605441f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/605441fe))

### Security (v0.1.36)

- Path traversal prevention in sources ([`25ce09d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/25ce09da))
- Markdown injection prevention in exported results ([`8832e92`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8832e926))

### CI/CD (v0.1.37 -- v0.1.48)

- ARM64 Linux builds via cross-compilation, then native ARM64 runner ([`812bdc3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/812bdc35), [`4ac30fe`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4ac30fee))
- Vendored OpenSSL for ARM64 ([`de83181`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/de83181099dd72f202bd9052691bebdcd6588015))
- Version-agnostic golden contract tests ([`27dca3d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/27dca3db))
- Base64 updated to 0.22 for API compatibility ([`3ccd419`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/3ccd4196))

### Bug fixes

- Correct duration calculation for millisecond timestamps in timeline ([`322ffa4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/322ffa4c))
- DST ambiguity and gap handling in date parsing ([`cf3a8f2`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cf3a8f2e))
- Proper shell quoting for SSH and auto-index after sync ([`e0a0f1f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e0a0f1fb))
- Phrase query semantics and tokenization improvements ([`c105489`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c1054891))
- TUI EDITOR parsing with arguments ([`c91207f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c91207f2))

---

## v0.1.35 -- 2025-12-02 (tag only)

### Connectors

- **Pi-Agent** connector for the pi-mono coding agent, with model tracking in the author field ([`b333597`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b3335970), [`a3cee41`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a3cee41a))

---

## v0.1.34 -- 2025-12-02 (tag only)

### CI/CD

- **Multi-platform release pipeline** with self-update installer support ([`23714de`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/23714de5))

### CLI

- `export`, `expand`, and `timeline` commands with syntax highlighting ([`9a70d22`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9a70d221))
- Parallel connector scanning with agent discovery feedback ([`1120ab1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/1120ab19))

### Bug fixes

- UTF-8 safety improvements and UX refinements in TUI ([`6fe0b2f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6fe0b2fd))
- Tantivy index resilience and correctness improvements ([`b5a9ee3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b5a9ee3d))
- File-level filtering restricted to incremental indexing only ([`c55a299`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c55a299b))

---

## v0.1.32 -- 2025-12-02 (tag only)

### Connectors

- **Cursor IDE** and **ChatGPT desktop** connectors ([`546c054`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/546c054b))
- **Aider** connector support in watch mode ([`8b6dd69`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8b6dd69f))
- Improved Aider chat file discovery ([`9c10901`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9c109011))

### CLI

- Search timeout, dry-run mode, and `context` command ([`634c656`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/634c656f))
- Agent-first CLI improvements for robot mode ([`b4965d3`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b4965d3b))
- Fuzzy command recovery for mistyped subcommands ([`7fd1682`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7fd16824))

### TUI

- Sparkline visualization for indexing progress ([`9f4b69c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9f4b69c4))
- Larger snippets, better density, persistent per-agent colors ([`7819a49`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7819a49c))
- Ctrl+Enter queue and Ctrl+O open-all shortcuts ([`4b6d910`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4b6d9101))

### Performance

- Batch SQLite inserts in indexer ([`47eba1f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/47eba1f0))
- Replace blocking IO with `tokio::fs` in async update checker ([`37ad11f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/37ad11fd))

### Security

- Harden `open_in_browser` with URL validation ([`be7560b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/be7560bb))
- Replace dangerous unwrap calls in indexer with proper error handling ([`8215b23`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8215b23e))

### Bug fixes

- WCAG hint text contrast boost ([`ab52ec8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ab52ec82))
- Transaction wrapping and NULL handling for data integrity ([`9b20566`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9b20566e))
- Populate `line_number` from `msg_idx` in search results ([`8351f18`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8351f189))
- Versioned index path in status/diag commands ([`49c64c6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/49c64c68))
- Critical Aider `detect()` performance fix and Codex indexing fix ([`50568da`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/50568da0))

---

## v0.1.28 -- v0.1.31 (2025-11-30 to 2025-12-02, tags only)

### Search

- **Wildcard and fuzzy matching** in the query engine ([`f85f2a0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f85f2a0e))
- Implicit wildcard fallback for sparse results ([`ab83f03`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ab83f038))
- Explicit wildcard search support ([`c8e9c09`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c8e9c094))
- CLI introspection and refreshed search/index plumbing ([`9e63ba1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9e63ba1b))

### TUI

- **Detail pane and inline search** in a major TUI expansion ([`b0ffa28`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b0ffa28c))
- **Modular UI components** for enhanced TUI experience ([`e7d4875`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e7d4875e))
- **WCAG-compliant theme system** with accessibility support ([`42bf621`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/42bf6218))
- Centralized keyboard shortcuts in `shortcuts.rs` ([`ca0612b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ca0612bd))
- Breadcrumbs component and extracted time_parser module ([`9a5bce7`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9a5bce79))

### Connectors

- **Aider** chat history connector ([`7c89f6d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7c89f6d5))

### CLI

- Pagination, token budget, and new robot commands ([`4427192`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4427192b))
- Alt modifier required for vim-style navigation shortcuts (no letter swallowing) ([`78639c6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/78639c6b))

### Export

- **Bookmarks and export functionality** with expanded public API ([`57127ac`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/57127aca))

---

## v0.1.22 -- v0.1.27 (2025-11-26 to 2025-11-28, tags only)

### Search

- **Schema v4**: Edge n-gram prefix fields and preview for instant prefix search ([`f77fc0e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f77fc0e4))
- **LRU prefix cache, bloom filter, warm worker**, and manual query builder ([`4d36852`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4d368525))
- Schema v2 with `created_at` field; deduplicate noisy hits; sanitize queries ([`5206b66`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5206b662))
- Search pagination offset and quiet flag for robot runs ([`96e2b25`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/96e2b259))

### TUI

- **Premium theme system overhaul** with Stripe-level aesthetics ([`4e6058e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4e6058e5))
- Progress display, markdown rendering, adaptive footer, Unicode safety ([`2983c1d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2983c1d))
- Atomic progress tracking for TUI integration ([`5fc77ee`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5fc77ee1))
- Richer detail modal parsing and updated hotkey/help coverage ([`448603a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/448603a5))
- Indexing status visibility improvements ([`f91ec31`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f91ec314))

### Connectors

- Fix message index assignment consistency across claude_code, codex, gemini ([`04ed880`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/04ed8809))
- Proper `since_ts` incremental filtering for all connectors ([`27e0ef8`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/27e0ef88))
- Immediate Tantivy commit after each connector batch in watch mode ([`47f5a0f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/47f5a0f3))

### Bug fixes

- Fix snippet truncation for multibyte UTF-8 characters ([`cf26dcc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cf26dccd))
- Fix query history debouncing ([`290baac`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/290baaca))
- Read-only database access for TUI detail view ([`7e9118b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7e9118b2))
- Disable text wrapping in search bar for cursor visibility ([`ff80172`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/ff801727))

---

## v0.1.19 -- v0.1.21 (2025-11-25, tags only)

### Connectors

- **Rewrite all connectors** to properly parse real agent data formats ([`e492d1b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e492d1b6))

### TUI

- **Major UX polish** (Sprint 5): Comprehensive UI improvements ([`b5242f0`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b5242f0f))

### CLI

- Force rebuild handling for the indexer ([`816e863`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/816e863302ea3f80d3b467b9f86e860f820044c8))

### Infrastructure

- Fix update loop by version bumps (v0.1.12, v0.1.19) ([`2d494c4`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2d494c4b), [`35fecaf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/35fecafe))
- Fix binary name: configure `cass` in Cargo.toml ([`2aa5edf`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2aa5edf1))

---

## v0.1.5 -- v0.1.13 (2025-11-24, tags only)

Rapid iteration on TUI UX and binary packaging.

### TUI

- **Chips bar, ranking presets, pane density, peek badge**, and persistent controls ([`8944d30`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8944d301))
- Visual feedback for modes and zero-hit suggestions ([`abdb82b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/abdb82b7))
- Global Ctrl-C handling and updated TUI keymap ([`98393aa`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/98393aaa))

### CLI

- **Binary renamed to `cass`**; default to TUI with background indexing; logs moved to file ([`196945e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/196945e8))

### Bug fixes

- UI artifacts in help overlay and F11 key conflict ([`a202ced`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a202ced8))
- Clippy lint fixes and formatting ([`b8a6ceb`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b8a6ceb8))

---

## v0.1.0 -- v0.1.4 (2025-11-21 to 2025-11-24, tags only)

Initial public release and early iteration.

### Core architecture (v0.1.0)

- **Normalized data model** for multi-agent conversation unification ([`071cb0b`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/071cb0b0))
- **SQLite storage layer** with schema v1 and migrations ([`03a3b06`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/03a3b063))
- **Tantivy full-text search index** with query execution and filter support ([`2cbd6a1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2cbd6a18))
- **SQLite FTS5** virtual table for dual-backend search ([`7174c33`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7174c336), [`4046a53`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/4046a53e))
- **Connector framework** for agent log parsing ([`2c66016`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2c66016a))

### Connectors (v0.1.0)

- **Claude Code** connector with JSON format support ([`b755ca1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/b755ca18))
- **Codex CLI** connector with JSONL rollout parsing ([`985f2ff`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/985f2ffb))
- **Cline** VS Code extension connector ([`cd5feaa`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cd5feaa8))
- **Gemini CLI** connector with checkpoint and chat log parsing ([`e49ce2d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/e49ce2d6))
- **Amp** and **OpenCode** connector implementations ([`6e05e84`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6e05e84b))

### TUI (v0.1.0)

- **Three-pane TUI** with multi-mode filtering and pagination ([`8bd30b6`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/8bd30b68))
- Theme system, help overlay, focus states, timestamp formatting ([`410e02c`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/410e02c1), [`7ec3b7a`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7ec3b7a6), [`c7bce09`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/c7bce092))
- Editor integration, granular filter controls, and detail views ([`6149d6d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/6149d6d1))
- Contextual hotkey hints in search bar ([`fedda28`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fedda28a))

### Indexer (v0.1.0)

- Watch-mode incremental indexing with mtime high-water marks ([`cd6b2dc`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cd6b2dcb))
- Persistent watch state to survive indexer restarts ([`afc1775`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/afc17756))
- Robust debounce logic for file watcher ([`7ebc48e`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/7ebc48e3))

### Installation (v0.1.0 -- v0.1.4)

- **Cross-platform installers**: `install.sh` (Linux/macOS) and `install.ps1` (Windows) ([`cae7d56`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cae7d56d))
- Easy mode, checksum verification, quickstart, and rustup bootstrap ([`cfac576`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/cfac5764))
- Build-from-source fallback with `--from-source` flag ([`88fb89d`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/88fb89d2))
- **Homebrew formula** and **Scoop manifest** ([`a49c62f`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a49c62f9))
- Automated SHA256 checksum generation in release workflow ([`5cb2f92`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/5cb2f92b))

### CI/CD (v0.1.0 -- v0.1.4)

- GitHub Actions workflows for CI and automated releases ([`a2bdbf1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a2bdbf1a))
- Comprehensive CI/CD pipeline with automated GitHub releases ([`f5ffbce`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/f5ffbceb))
- Runtime performance benchmarks for indexing and search ([`19821ca`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/19821ca7))

### Testing (v0.1.0 -- v0.1.4)

- Comprehensive test infrastructure: connector fixtures, SqliteStorage unit tests, Ratatui snapshots, search/tracing tests, E2E index-to-TUI workflow, and installer tests ([`01cfba9`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/01cfba90), [`652c5ba`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/652c5ba6), [`fa0b471`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/fa0b471b), [`9c42147`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/9c421472))

### Bug fixes (v0.1.0 -- v0.1.4)

- Fix snippet extraction with Tantivy `SnippetGenerator` and SQLite `snippet()` ([`a9b0241`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/a9b02411))
- Critical FTS rebuild performance issue ([`d4fd6ab`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/d4fd6abb))
- Gemini connector message indexing collision and deterministic file order ([`349d0bd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/349d0bd6))
- Tantivy workspace field type for exact-match filtering ([`016b1dd`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/016b1dd6))

---

## Pre-v0.1.0 (2025-11-20 to 2025-11-23)

Initial development. Project scaffolding, architecture design, and first implementations of the connector framework, SQLite storage, Tantivy search, and Ratatui TUI. First commit: [`2cf22a1`](https://github.com/Dicklesworthstone/coding_agent_session_search/commit/2cf22a19).

---

[Unreleased]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.7.1...main
[v0.8.0]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.7.1...main
[v0.7.1]: https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.7.1
[v0.7.0]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.6.26...1f6cdcf9
[v0.6.25]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.6.24...v0.6.25
[v0.6.24]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.6.23...v0.6.24
[v0.2.2]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.2.1...v0.2.2
[v0.2.1]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.2.0...v0.2.1
[v0.2.0]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.1.64...v0.2.0
[v0.1.64]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.1.50...v0.1.64
[v0.1.50]: https://github.com/Dicklesworthstone/coding_agent_session_search/compare/v0.1.36...v0.1.50
[v0.1.0]: https://github.com/Dicklesworthstone/coding_agent_session_search/releases/tag/v0.1.0
