/**
 * The live demos' worker: cass's engine (website/wasm, compiled to wasm32-wasip1) behind a message channel,
 * so compiling the module, indexing the sample archive and every search stay off the page's main thread.
 * The page talks to it through src/client/runtime.ts; build.ts bundles it on its own.
 *
 * Messages: `{id, op: "boot", wasm, corpus}` first, then `{id, op, args}` for any call of the Engine
 * interface. Calls that arrive while the engine boots wait for it, in order. Each reply is
 * `{id, ok, result}` or `{id, ok: false, error}`.
 */
import { loadEngine, type ConversationIn, type Engine, type IndexReport } from "../../wasm/engine";

/** What the page learns when the engine is up: the index report and how long each step took here. */
export interface Booted {
  index: IndexReport;
  ms: { load: number; index: number; total: number };
}
export type Request = { op: "boot"; wasm: string; corpus: string } | { [K in keyof Engine]: { op: K; args: Parameters<Engine[K]> } }[keyof Engine];

const scope = self as unknown as { postMessage(message: unknown): void; addEventListener(type: "message", fn: (e: MessageEvent) => void): void };
let booted: Promise<{ engine: Engine; report: Booted }> | undefined;

async function boot(wasm: string, corpus: string) {
  const started = performance.now();
  // The module streams in and compiles while the archive downloads.
  const [engine, conversations] = await Promise.all([
    loadEngine(fetch(wasm)),
    fetch(corpus).then((r) => {
      if (!r.ok) throw new Error(`${corpus}: HTTP ${r.status}`);
      return r.json() as Promise<ConversationIn[]>;
    }),
  ]);
  const loaded = performance.now();
  const index = engine.index(conversations);
  const done = performance.now();
  // One search per mode before the first real one: the browser compiles hot WebAssembly a second time,
  // optimised, after its first runs, and the reader's first timing should be the engine's, not the compiler's.
  for (const mode of ["lexical", "semantic", "hybrid"] as const) engine.search({ q: "warm up the engine", mode, limit: 5 });
  return { engine, report: { index, ms: { load: loaded - started, index: done - loaded, total: done - started } } };
}

scope.addEventListener("message", async (event: MessageEvent<{ id: number; request: Request }>) => {
  const { id, request } = event.data;
  try {
    let result: unknown;
    if (request.op === "boot") {
      booted ??= boot(request.wasm, request.corpus);
      result = (await booted).report;
    } else {
      if (!booted) throw new Error("the engine has not been started");
      const { engine } = await booted;
      result = (engine[request.op] as (...args: unknown[]) => unknown)(...request.args);
    }
    scope.postMessage({ id, ok: true, result });
  } catch (error) {
    scope.postMessage({ id, ok: false, error: error instanceof Error ? error.message : String(error) });
  }
});
