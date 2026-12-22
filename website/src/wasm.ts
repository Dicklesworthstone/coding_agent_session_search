/**
 * `bun run wasm`: builds website/wasm (cass's own redaction, canonicalization, hash-embedder and ranking
 * sources plus the dependencies pinned in the website's lockfile) for wasm32-wasip1,
 * shrinks it with `wasm-opt -Oz` and writes website/wasm/pkg/engine.wasm, which src/build.ts fingerprints
 * into out/assets/. website/wasm/src/lib.rs says what the module contains and why it targets WASI.
 *
 * Run through DSR from the website directory. RCH syncs the repository root so the remote build
 * sees the native modules as well as the bridge. Only the declared result directory returns.
 *
 *   bun run wasm            build, optimise, write pkg/engine.wasm
 *   bun run wasm --no-opt   skip wasm-opt (copies the raw module)
 */
import { createHash, randomUUID } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { brotliCompressSync, constants } from "node:zlib";
import { loadEngineSync } from "../wasm/engine";

const web = resolve(import.meta.dir, "..");
const repo = resolve(web, "..");
const crate = join(web, "wasm");
const pkg = join(crate, "pkg");
const out = join(pkg, "engine.wasm");
const targetDir = process.env.CASS_WASM_TARGET_DIR || "/data/tmp/cass-web-wasm";
const staging = mkdtempSync(join(tmpdir(), "cass-web-engine-"));
const result = "cass-wasi-" + randomUUID();
const built = join(staging, result, "engine.wasm");
const optimized = join(staging, "optimized.wasm");

/** The cass sources the bridge compiles in place (lib.rs `#[path]` modules), for the freshness check. */
const cassSources = [
  "src/indexer/redact_secrets.rs",
  "src/indexer/redact_secrets/unparsed_json.rs",
  "src/indexer/memoization.rs",
  "src/search/canonicalize.rs",
  "src/search/embedder.rs",
  "src/search/hash_embedder.rs",
  "src/search/hash_embedder/identity.rs",
  "src/ui/ranking.rs",
];

const which = (name: string) => Bun.which(name);
const wasmOpt = ["/opt/homebrew/bin/wasm-opt", which("wasm-opt")].find((p): p is string => !!p && existsSync(p));

async function sh(cmd: string[]) {
  console.log("$ " + cmd.join(" "));
  const p = Bun.spawn(cmd, { cwd: repo, stdout: "inherit", stderr: "inherit" });
  const code = await p.exited;
  if (code !== 0) throw Error(`${cmd[0]} exited with ${code}`);
}
const kb = (bytes: number) => (bytes / 1024).toFixed(1) + " KB";

// Transferring a cached artifact gives it a new local mtime. Bind it to the exact build inputs instead.
const buildInputs = () => [
  ...new Bun.Glob("website/wasm/src/**/*.rs").scanSync({ cwd: repo }),
  "website/wasm/Cargo.toml", "website/wasm/Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml", ...cassSources,
].sort();
function manifest(sources: string[]) {
  if (sources.some((name) => !/^[a-zA-Z0-9_./-]+$/.test(name))) throw Error("Unexpected build input path");
  return sources.map((name) => createHash("sha256").update(readFileSync(join(repo, name))).digest("hex") + "  " + name).join("\n");
}
const sources = buildInputs();
const expected = manifest(sources);
const build = `
set -euo pipefail
mkdir "${result}"
verify() { sha256sum --quiet --check - <<'SOURCES'
${expected}
SOURCES
}
verify
# As in scripts/gate.sh, synced mtimes may predate a warm Cargo fingerprint.
# Refresh only the verified worker inputs before asking Cargo to build.
touch -c -- ${sources.join(" ")}
export CC_wasm32_wasip1=clang
export AR_wasm32_wasip1=$(command -v llvm-ar || find /usr/bin -name 'llvm-ar-[0-9]*' | sort -V | tail -1)
test -x "$AR_wasm32_wasip1"
if ! rustup target list --installed | grep -qx wasm32-wasip1; then
  # Install the pinned target in job scratch space without changing the shared toolchain.
  work=$(mktemp -d)
  curl -fsSL --max-time 95 -o "$work/std.tar.xz" https://static.rust-lang.org/dist/2026-08-31/rust-std-nightly-wasm32-wasip1.tar.xz
  echo "ffa924eed2f6419cc8d5a3f469b62ed2d11311a1ffe649e2fdf8ef2ba1b89642  $work/std.tar.xz" | sha256sum --check -
  tar -xkJf "$work/std.tar.xz" -C "$work"
  export CARGO_TARGET_WASM32_WASIP1_LINKER="$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
  export CARGO_TARGET_WASM32_WASIP1_RUSTFLAGS="--sysroot=$work/rust-std-nightly-wasm32-wasip1/rust-std-wasm32-wasip1"
fi
cargo build -j 2 --locked --manifest-path website/wasm/Cargo.toml --release --target wasm32-wasip1
verify
cp "$CARGO_TARGET_DIR/wasm32-wasip1/release/cass_web_engine.wasm" "${result}/engine.wasm"
`;
await sh(["rch", "exec", "--job", "--require-remote", "--result-dir", result, "--result-dest", staging,
  "--", "env", `CARGO_TARGET_DIR=${targetDir}`, "bash", "-ec", build]);
if (manifest(buildInputs()) !== expected) throw Error("The sources changed during the WebAssembly build");

mkdirSync(pkg, { recursive: true });
const raw = statSync(built).size;
// rustc's wasm32 defaults, every one in all current browsers. Named one by one rather than --all-features,
// so wasm-opt cannot introduce an instruction the input did not already need.
const features = [
  "--enable-bulk-memory",
  "--enable-multivalue",
  "--enable-mutable-globals",
  "--enable-nontrapping-float-to-int",
  "--enable-reference-types",
  "--enable-sign-ext",
];
if (wasmOpt && !process.argv.includes("--no-opt")) {
  // Older Binaryen versions group memory.copy and memory.fill under bulk memory.
  const help = Bun.spawnSync([wasmOpt, "--help"]);
  if (help.exitCode !== 0) throw Error("Could not query wasm-opt features");
  if (help.stdout.toString().includes("--enable-bulk-memory-opt")) features.push("--enable-bulk-memory-opt");
  await sh([wasmOpt, "-Oz", ...features, "--strip-debug", "--strip-producers", built, "-o", optimized]);
} else {
  if (!process.argv.includes("--no-opt")) console.warn("wasm-opt not found; writing the unoptimised module");
}
const bytes = new Uint8Array(await Bun.file(existsSync(optimized) ? optimized : built).arrayBuffer());
const module = new WebAssembly.Module(bytes);
const imports = WebAssembly.Module.imports(module);
const foreign = imports.filter((i) => i.module !== "wasi_snapshot_preview1");
if (foreign.length) throw Error("the engine may import only WASI, but imports " + JSON.stringify(foreign));
loadEngineSync(module);
// A disk-full or interrupted write must leave the last working package intact.
// Publish from the same directory so the rename cannot cross a filesystem.
const pending = join(pkg, `.${result}.wasm`);
writeFileSync(pending, bytes, { flag: "wx" });
if (manifest(buildInputs()) !== expected) throw Error("The sources changed during WebAssembly packaging");
renameSync(pending, out);
const gz = Bun.gzipSync(bytes).length;
const br = brotliCompressSync(bytes, { params: { [constants.BROTLI_PARAM_QUALITY]: 11 } }).length;
console.log(`engine.wasm: ${kb(raw)} raw, ${kb(bytes.byteLength)} after wasm-opt, ${kb(gz)} gzip, ${kb(br)} brotli -> ${out}`);
