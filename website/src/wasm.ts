/**
 * `bun run wasm`: builds website/wasm (cass's own redaction, canonicalization, hash-embedder and ranking
 * sources plus the frankensearch and franken-agent-detection revisions cass pins) for wasm32-wasip1,
 * shrinks it with `wasm-opt -Oz` and writes website/wasm/pkg/engine.wasm, which src/build.ts fingerprints
 * into out/assets/. website/wasm/src/lib.rs says what the module contains and why it targets WASI.
 *
 * The cargo build goes through RCH (AGENTS.md: builds go through rch), with offload turned off for this
 * one command through RCH's own environment layer (`RCH_ENABLED=false` in rch's process environment): the
 * fleet's workers carry no wasm32-wasip1 standard library, and the bridge compiles files from cass's src/,
 * outside the crate RCH would sync. The target directory is $CASS_WASM_TARGET_DIR, else
 * ${RCH_TARGET_BASE:-${TMPDIR:-/tmp}}/cass-web-wasm.
 *
 * ring (cass's canonicalize.rs hashes with it) compiles a little C for the target, which needs an LLVM
 * clang with the WebAssembly backend; Homebrew's llvm is used when CC_wasm32_wasip1 is not set.
 *
 *   bun run wasm            build, optimise, write pkg/engine.wasm
 *   bun run wasm --no-opt   skip wasm-opt (copies the raw module)
 */
import { existsSync, mkdirSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { brotliCompressSync, constants } from "node:zlib";

const web = resolve(import.meta.dir, "..");
const repo = resolve(web, "..");
const crate = join(web, "wasm");
const pkg = join(crate, "pkg");
const out = join(pkg, "engine.wasm");
const targetDir =
  process.env.CASS_WASM_TARGET_DIR || join(process.env.RCH_TARGET_BASE || process.env.TMPDIR || tmpdir(), "cass-web-wasm");
const built = join(targetDir, "wasm32-wasip1", "release", "cass_web_engine.wasm");

/** The cass sources the bridge compiles in place (lib.rs `#[path]` modules), for the freshness check. */
const cassSources = [
  "src/indexer/redact_secrets.rs",
  "src/indexer/memoization.rs",
  "src/search/canonicalize.rs",
  "src/search/embedder.rs",
  "src/search/hash_embedder.rs",
  "src/search/hash_embedder/identity.rs",
  "src/ui/ranking.rs",
].map((f) => join(repo, f));

const which = (name: string) => Bun.which(name);
const wasmOpt = ["/opt/homebrew/bin/wasm-opt", which("wasm-opt")].find((p): p is string => !!p && existsSync(p));
const llvm = "/opt/homebrew/opt/llvm/bin";

async function sh(cmd: string[], env: Record<string, string> = {}) {
  console.log("$ " + cmd.join(" "));
  const p = Bun.spawn(cmd, { cwd: crate, env: { ...process.env, ...env }, stdout: "inherit", stderr: "inherit" });
  const code = await p.exited;
  if (code !== 0) throw Error(`${cmd[0]} exited with ${code}`);
}
const kb = (bytes: number) => (bytes / 1024).toFixed(1) + " KB";

const env: Record<string, string> = {};
if (!process.env.CC_wasm32_wasip1 && existsSync(join(llvm, "clang"))) {
  env.CC_wasm32_wasip1 = join(llvm, "clang");
  env.AR_wasm32_wasip1 = join(llvm, "llvm-ar");
}

const started = Date.now();
const cargo = ["cargo", "build", "-j", "6", "--release", "--target", "wasm32-wasip1"];
if (which("rch")) await sh(["rch", "exec", "--", "env", `CARGO_TARGET_DIR=${targetDir}`, ...cargo], { ...env, RCH_ENABLED: "false" });
else await sh(cargo, { ...env, CARGO_TARGET_DIR: targetDir });
if (!existsSync(built)) throw Error(`the build reported success but ${built} is missing`);
if (statSync(built).mtimeMs < started - 1000) {
  const sources = [...new Bun.Glob("src/**/*.rs").scanSync({ cwd: crate, absolute: true }), join(crate, "Cargo.toml"), join(crate, "Cargo.lock"), ...cassSources];
  const newest = Math.max(...sources.map((f) => statSync(f).mtimeMs));
  if (newest > statSync(built).mtimeMs) throw Error(`${built} is older than its sources; the build did not refresh it`);
  console.log("(cargo had nothing to rebuild)");
}

mkdirSync(pkg, { recursive: true });
const raw = statSync(built).size;
// rustc's wasm32 defaults, every one in all current browsers. Named one by one rather than --all-features,
// so wasm-opt cannot introduce an instruction the input did not already need.
const features = [
  "--enable-bulk-memory",
  "--enable-bulk-memory-opt",
  "--enable-multivalue",
  "--enable-mutable-globals",
  "--enable-nontrapping-float-to-int",
  "--enable-reference-types",
  "--enable-sign-ext",
];
if (wasmOpt && !process.argv.includes("--no-opt")) {
  await sh([wasmOpt, "-Oz", ...features, "--strip-debug", "--strip-producers", built, "-o", out]);
} else {
  if (!process.argv.includes("--no-opt")) console.warn("wasm-opt not found; writing the unoptimised module");
  await Bun.write(out, Bun.file(built));
}
const bytes = new Uint8Array(await Bun.file(out).arrayBuffer());
const imports = WebAssembly.Module.imports(new WebAssembly.Module(bytes));
const foreign = imports.filter((i) => i.module !== "wasi_snapshot_preview1");
if (foreign.length) throw Error("the engine may import only WASI, but imports " + JSON.stringify(foreign));
const gz = Bun.gzipSync(bytes).length;
const br = brotliCompressSync(bytes, { params: { [constants.BROTLI_PARAM_QUALITY]: 11 } }).length;
console.log(`engine.wasm: ${kb(raw)} raw, ${kb(bytes.byteLength)} after wasm-opt, ${kb(gz)} gzip, ${kb(br)} brotli -> ${out}`);
