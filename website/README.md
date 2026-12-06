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

Where a figure models behavior instead of showing it (ranking, fusion, path mappings, the pack planner, redaction, the query demo), it is labeled "Worked example" or "Interactive" and its note says what is illustrative.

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

## The live engine (WebAssembly)

`wasm/` compiles cass's own code to WebAssembly for live demos in the browser. `bun run wasm` builds it for `wasm32-wasip1`, shrinks it with `wasm-opt -Oz` and writes `wasm/pkg/engine.wasm`, which is committed. `bun run build` copies that file to `out/assets/engine-<hash>.wasm`, and client code gets the address as `engineUrl` from `wasm/engine.ts`, which also loads the module and types its calls.

| Call | Runs |
| --- | --- |
| `parse(files)` | franken-agent-detection's connectors (cass's pinned revision) over files written to an in-memory home directory |
| `index(conversations)` | cass's `redact_content`, `is_hard_message_noise`, `embedding_passages`, `canonicalize_for_embedding` and `HashEmbedder`, compiled from `src/`; Quill bound to cass's schema; frankensearch's f16 vector index |
| `search({q, mode, limit, agents})` | Lexical (Quill BM25 with cass's query parser, the `*term*` retry when results are sparse), semantic (hash embeddings), or hybrid (reciprocal rank fusion, k = 60) |
| `redact(text)` | cass's redaction, with each span and the patterns that matched it |
| `rank({mode, hits})` | the TUI ranking modes, `src/ui/ranking.rs` |

The cass files are compiled in place through `#[path]` modules; nothing is copied. Where the bridge restates a rule from `src/search/query.rs` (candidate budgets, the wildcard retry, snippets), the comment cites the line it follows.

Three limits, all from the WebAssembly target:

- **frankensearch is not cass's pinned revision.** At cass's pin, Quill asserts a 64-bit memory layout at compile time, so it cannot build for wasm32. The module uses `edccc678`, the first frankensearch commit that builds for 32-bit targets. `wasm/Cargo.toml` lists what differs between the two.
- **Codex sessions do not parse.** The Codex reader duplicates its file handle, which WASI preview 1 does not support.
- **The cargo build runs locally.** It goes through `rch exec` with `RCH_ENABLED=false`: the workers have no `wasm32-wasip1` standard library, and the bridge reads `../../src`, outside the crate RCH would sync. Set `CASS_WASM_TARGET_DIR` to choose the target directory. If `CC_wasm32_wasip1` is unset, ring's C code is compiled with Homebrew's LLVM clang.

`src/engine.test.ts` loads the module, parses and indexes the sample home from `capture/sample-home.ts`, searches in each mode, and checks redaction, including against the redaction figure's TypeScript port.

The figures port small pieces of cass to the browser: the TUI ranking formulas (`src/ui/ranking.rs`), path mappings (`PathMapping::apply`), the sixteen redaction patterns and reciprocal rank fusion. The query demo is a small BM25 index over invented sessions that follows cass's query grammar; it is not the Quill engine. `src/figures.test.ts` checks the ports against the cases the Rust code and README describe, and checks that the captured output contains no real home directory. If you change one of those behaviors in cass, update its port and test here.

## Layout

| Path | Holds |
| --- | --- |
| `src/facts.ts` | Numbers read from the repository |
| `src/captured.json`, `src/captured.ts` | Real cass output from `bun run capture` |
| `src/agents.ts` | The 35 connectors with their locations, formats, colors and glyphs |
| `src/home.ts`, `src/chapters/` | The home page |
| `src/figures/` | Each figure's data and view, plus the script that drives it |
| `src/docs.ts` | The README split into pages, with links rewritten |
| `src/client/home.ts` | Loads a figure's script when it nears the screen |
| `src/stills.ts` | The link-preview cards in `media/share/` |
| `wasm/`, `src/wasm.ts` | The live engine: cass's code compiled to WebAssembly, and its build |
| `capture/` | The sample archive, the capture script and the vhs tape |
| `static/` | Stylesheets, the shared script and the icon |

## Share cards

`media/share/` holds 1200 × 630 cards for Open Graph and 1200 × 600 versions for X (`<name>-wide.jpg`):

- `home`: the headline beside the hero's diagram of agents flowing into one index.
- `docs`: the documentation's groups and how many pages each has.
- `docs/<slug>`: one per docs page, in its group's color, with the page's section titles and the other pages of its group.

Chrome draws them from HTML, using the site's own fonts. `bun run capture` redraws them; after changing the hero copy, the diagram or the docs, run:

```sh
bun run stills                     # every card
bun src/stills.ts home docs/quickstart   # only these
```

The build links each page to its card with a hash of the file in the URL, so a redrawn card is fetched again by sites that cache previews.

## Publish

```sh
bun run deploy
```

This rebuilds the site and publishes it to the Cloudflare Worker in `wrangler.jsonc`, which serves cass-tool.com and redirects www to it.
