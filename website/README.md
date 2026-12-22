# cass-tool.com

The website for cass: a home page that explains what cass does with working demos, and the repository README split into searchable documentation pages. It is a static site built with Bun and served by a Cloudflare Worker.

## Build and preview

Run these in `website/` with Bun installed.

```sh
bun install --frozen-lockfile
bun run preview        # build, then serve out/ at http://localhost:4173
```

`bun run build` writes the pages to `out/`, indexes them with Pagefind and then checks that every internal link, fragment and asset resolves. Pages work without JavaScript: each figure renders its first state at build time, and the scripts only make it respond.

`bun run test` type-checks and runs the unit tests for the figures' logic.

## Screenshots and terminal output are real

Every screenshot of cass and every block of cass output on the site comes from the real binary. Nothing is drawn or typed to look like cass. `bun run capture` produces all of it:

1. `capture/sample-home.ts` writes a sample home directory with 54 sessions and 270 messages from ten agents, in the formats Claude Code, Codex, Gemini CLI, Cline, OpenCode, Copilot CLI, Amp, Pi-Agent, Factory and Aider really write. They span two months of work on seven invented projects; several agents meet the same problems in different words, and six sessions contain pasted credentials that cass must redact. Every value is invented, token counts and credentials included; the credentials are assembled at run time, so none sits in the repository.
2. `capture/capture.ts` puts that home in the system temp directory, never under your own home: the TUI prints some workspaces as full paths. It runs cass against the home with nothing from your environment but a minimal `PATH`, so no real session, path or setting can leak in: `cass index --full`, then `cass analytics rebuild`, then `cass models install` and `cass index --semantic`, so everything is captured with hybrid search ready, as it runs once you install the model. It checks that cass found exactly the sample sessions, agent by agent, that triage reports the archive healthy and that searches run hybrid. It then runs each command the site shows and saves the command, its output and its exit code to `src/captured.json`, with the sample home shown as `~`. The two outputs that show what cass does before the model is installed come from a second copy of the archive indexed without it.
3. The same script exports the archive with `cass archive export` and writes `src/demo-corpus.json`: every conversation as cass stored it (agent, workspace, title, start time, and each message's role, text and time, credentials already redacted), in the shape `index()` in `wasm/engine.ts` takes. It stops if a planted credential or the temp directory appears in either JSON file.
4. [vhs](https://github.com/charmbracelet/vhs) plays `capture/tui.tape` against the same home: the Quick Start a new archive opens on, a search for `lock`, one conversation, a search for `token refresh` and the analytics dashboard. They become `media/tui-*.webp`; the Quick Start is cropped to its dialog. The tape runs one search before the first screenshot, since the first query of a session loads the model.
5. `bun src/stills.ts` redraws the share cards, which show the version in `Cargo.toml`.

It needs `cass`, `jq`, `vhs` and `magick` on `PATH` (`CASS_BIN` picks another cass, such as a build of the current `main`). The model comes from `CASS_MODEL_DIR`, a directory holding MiniLM's five files (`model.safetensors`, `tokenizer.json`, `config.json`, `special_tokens_map.json`, `tokenizer_config.json`), or from a model cass already installed in your own data directory; otherwise cass downloads it, about 90 MB. Only those five files are copied, and `cass models install --from-file` checks each against the checksums cass pins. Commit `src/captured.json`, `src/demo-corpus.json` and `media/` afterwards. The build warns when the captures come from a different cass version than `Cargo.toml`.

Figures that run cass's engine in the page (the hero search, the query figure, rank fusion, connectors, redaction, ranking) carry a "Runs cass's Rust in your browser" badge that lists what runs. Figures that replay captured output are badged "Real output"; the path-mapping and pack-planner figures are "Interactive".

## Where the facts come from

The site reads the repository while it builds, so the numbers on the page follow the code:

| On the page | Read from |
| --- | --- |
| Version and release date | `Cargo.toml`, `CHANGELOG.md` |
| Commits, golden files, test files | `git` in the repository root |
| Fuzz targets | `fuzz/fuzz_targets/` |
| Error kinds | `tests/golden/robot/error_envelope_kinds.json.golden` |
| Theme count | `ALL: [Self; N]` in `src/ui/components/theme.rs` |
| Schema migrations | `MIGRATION_NAMES` in `src/storage/sqlite.rs` |
| Secret patterns | `SECRET_PATTERNS` in `src/indexer/redact_secrets.rs` |
| AGENTS.md snippet, `sources.toml` example and docs | `README.md` |

The build stops if one of these can no longer be read, rather than printing a stale number.

The path-mapping figure ports `PathMapping::apply` to TypeScript, and `src/figures/redact-logic.ts` keeps a TypeScript copy of the sixteen redaction patterns that `src/engine.test.ts` holds to the engine's output. `src/figures.test.ts` checks both against the cases the Rust code and README describe, and checks that the captured output contains no real home directory. If you change one of those behaviors in cass, update its port and test here.

## The live engine (WebAssembly)

The demos run cass itself. `wasm/` compiles cass's own source files, the search engine it links and its session connectors into one WebAssembly module, `wasm/pkg/engine.wasm`. The hero search, the query, fusion, connectors, redaction and ranking figures call it through one Web Worker (`src/client/worker.ts`, started by `src/client/runtime.ts`) over the sample archive in `src/demo-corpus.json`. At build time the same module runs under Bun (`src/figures/live-prerender.ts`, `redact-prerender.ts`, `ranking-prerender.ts`), so each figure's first answer is in the page before any script loads, and tests check that the page holds exactly what the engine returns.

| Call | Runs |
| --- | --- |
| `parse(files)` | franken-agent-detection's file-based connectors, at cass's pinned revision, over an in-memory home directory |
| `index(conversations)` | cass's `redact_content`, `is_hard_message_noise`, `embedding_passages`, `canonicalize_for_embedding` and `HashEmbedder`; Quill bound to cass's schema; frankensearch's f16 vector index |
| `search({q, mode, limit, agents, k, legs})` | Lexical (Quill BM25 with cass's query parser and its `*term*` retry for sparse results), semantic (hash embeddings), or hybrid (frankensearch's `rrf_fuse`, `k` defaulting to cass's 60; `legs: N` also returns each list's own top N) |
| `redact(text)` | cass's redaction, with each span and the patterns that matched it |
| `rank({mode, hits})` | the TUI ranking modes from `src/ui/ranking.rs` |

The worker fetches the fingerprinted module and sample corpus at startup. It runs queries and edits locally in memory. The redaction figure keeps the visitor's original text on the input side. Its output uses a fixed mask even while animating. Both the build and browser loaders check that the module masks a multiline YAML password and preserves the next public field before accepting input.

The demo has a narrower scope than the CLI.

- `parse` accepts files supplied to the in-memory home. The browser build omits SQLite stores, including the OpenCode connector. The Codex rollout reader needs a file-handle operation that WASI preview 1 lacks. The prepared sample corpus can include both agents.
- The index lives in the worker and each `index` call replaces it. It has no durable archive, file watcher or background refresh. The redaction editor accepts 8,000 UTF-16 code units. Search returns at most 200 hits per request and 200 per leg. Automatic wildcard retry stops above 10,000 indexed documents. These limits do not establish a safe archive size for a particular device.
- Semantic search uses 384-dimensional hash embeddings. The module contains no MiniLM weights or neural reranker. Browser Quill uses frankensearch `edccc678` because the CLI pin `bc28e5e2` assumes a 64-bit layout. Parser, snippet, vector and fusion differences are listed in `wasm/Cargo.toml`.

Run `bun run wasm` in the website directory as a DSR build step. RCH sends the repository root to a Linux worker so the locked build can compile cass's `#[path]` modules. The worker needs clang with WebAssembly support and llvm-ar. If the pinned toolchain lacks the WASI target, the build verifies the pinned standard library archive and uses it in job scratch space. `CASS_WASM_TARGET_DIR` selects the remote target directory. The driver retrieves the module, runs `wasm-opt -Oz` when installed, and checks the imports and redaction behavior before writing `wasm/pkg/engine.wasm`. Commit that artifact with its inputs. The site build serves it at `out/assets/engine-<hash>.wasm`.

`src/engine.test.ts` parses the sample home from `capture/sample-home.ts` with the module's connectors, indexes it, searches in every mode, and checks redaction, including against the redaction figure's TypeScript port.

## Layout

| Path | Holds |
| --- | --- |
| `src/facts.ts` | Numbers read from the repository |
| `src/captured.json`, `src/captured.ts` | Real cass output from `bun run capture` |
| `src/agents.ts` | The 37 connectors with their locations, formats, colors and glyphs |
| `src/home.ts`, `src/chapters/` | The home page |
| `src/figures/` | Each figure's data and view, plus the script that drives it |
| `src/docs.ts` | The README split into pages, with links rewritten |
| `src/client/home.ts` | Loads a figure's script when it nears the screen |
| `src/stills.ts` | The link-preview cards in `media/share/` |
| `wasm/`, `src/wasm.ts` | The live engine: cass's code compiled to WebAssembly, and its build |
| `src/client/worker.ts`, `src/client/runtime.ts` | The Web Worker that runs the engine, and the page's side of it |
| `src/figures/live-prerender.ts`, `src/demo-corpus.json` | The live demos' first answers, rendered at build time, and the archive they search |
| `capture/` | The sample archive, the capture script and the vhs tape |
| `static/` | Stylesheets (the build strips their comments and indentation), the shared script and the icon. Pages link the stylesheets and script at `out/<name>-<hash>.<ext>`, named by a hash of the bytes served, which `_headers` lists by exact name so browsers keep them for a year |

## Share cards

`media/share/` holds 1200 × 630 cards for Open Graph and 1200 × 600 versions for X (`<name>-wide.jpg`):

- `home`: the hero's headline beside the hero's search, answered by cass's engine.
- `docs`: the documentation's groups and how many pages each has.
- `docs/<slug>`: one per docs page, in its group's color, with the page's section titles and the other pages of its group.

The home card's results are real. `src/stills.ts` loads `wasm/pkg/engine.wasm`, indexes `src/demo-corpus.json` and runs the hero's first search (`HERO` in `src/figures/live-data.ts`, at the hero's own limit). The card lists the first four hits, which is all it has room for, and prints the hero's line under them (`readoutHtml`), so its counts are the page's. The timing is the median of 21 searches after five warm-up runs, as the engine measured them. The script stops if those four rows no longer come from at least three agents.

Chrome draws the cards from HTML, using the site's own fonts, with one page per size that is never resized. Before writing a card, the script checks that the viewport and the document both measure exactly the card's size. It also checks that the captured image does not repeat its top band lower down; a resized page once let Chrome capture doubled renders. Either check failing stops the run. The same script writes `media/share/alt.json`, which describes each card; the build uses it for `og:image:alt` and `twitter:image:alt`. `bun run capture` redraws them. After changing the hero copy or query, the engine, the sample archive or the docs, run:

```sh
bun run stills                     # every card
bun src/stills.ts home docs/quickstart   # only these
```

The build links each page to its card with a hash of the file in the URL, so a redrawn card is fetched again by sites that cache previews.

## Publish

```sh
bun run deploy
```

This rebuilds the site and publishes it to the Cloudflare Worker in `wrangler.jsonc`, which serves cass-tool.com and redirects www to it. `_headers` caches `/assets/*` and `/fonts/*` for a year, and Cloudflare applies it to 404s too, so `worker.js` sends errors on those paths with `no-store`: a file requested while a deploy is still rolling out loads on the next visit.
