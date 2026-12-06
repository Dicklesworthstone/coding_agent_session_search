/**
 * The page's side of the live engine: one Web Worker (client/worker.ts), shared by every demo on the page and
 * started on demand, and one promise per call. A call made while the engine starts waits for it.
 *
 * When it starts: on the first sign of interest in a demo (the pointer over it, a tap, focus), or else once
 * the page has loaded and the browser has gone idle. Never during the first paint: the module is the size of
 * a large photo, and the demos already show the engine's first answers, rendered into the page at build time.
 * A reader who asked to save data gets the engine only by reaching for a demo.
 */
import type { Engine } from "../../wasm/engine";
import type { Booted, Request } from "./worker";

/** Replaced by src/build.ts (Bun.build `define`) with the fingerprinted addresses. */
declare const CASS_ENGINE_WORKER: string | undefined;
declare const CASS_ENGINE_WASM: string | undefined;
declare const CASS_DEMO_CORPUS: string | undefined;
const WORKER = typeof CASS_ENGINE_WORKER === "string" ? CASS_ENGINE_WORKER : "";
const WASM = typeof CASS_ENGINE_WASM === "string" ? CASS_ENGINE_WASM : "";
const CORPUS = typeof CASS_DEMO_CORPUS === "string" ? CASS_DEMO_CORPUS : "";

/** How long after the load event an idle page starts the engine (see the report on loading). */
const IDLE_DELAY = 1200;
const INTEREST = ["pointerenter", "pointerdown", "touchstart", "focusin"] as const;

export type State = "idle" | "loading" | "live" | "failed";
export type { Booted };

export const supported = !!(WORKER && WASM && CORPUS) && typeof Worker === "function" && typeof WebAssembly === "object";

let state: State = "idle";
let report: Booted | undefined;
const watchers = new Set<(state: State, booted?: Booted) => void>();
const set = (s: State) => {
  state = s;
  for (const fn of watchers) fn(s, report);
};

let worker: Worker | undefined;
let boot: Promise<Booted> | undefined;
let next = 0;
const waiting = new Map<number, { resolve: (v: never) => void; reject: (e: Error) => void }>();

function send<T>(request: Request) {
  return new Promise<T>((resolve, reject) => {
    const id = next++;
    waiting.set(id, { resolve: resolve as (v: never) => void, reject });
    worker!.postMessage({ id, request });
  });
}

/** Starts the engine (once) and resolves when it has indexed the sample archive. */
export function start(): Promise<Booted> {
  if (boot) return boot;
  if (!supported) {
    boot = Promise.reject(new Error("this browser cannot run the engine"));
  } else {
    set("loading");
    worker = new Worker(WORKER, { type: "module", name: "cass-engine" });
    worker.addEventListener("message", (e: MessageEvent<{ id: number; ok: boolean; result: never; error?: string }>) => {
      const w = waiting.get(e.data.id);
      if (!w) return;
      waiting.delete(e.data.id);
      if (e.data.ok) w.resolve(e.data.result);
      else w.reject(new Error(e.data.error));
    });
    // A worker script that fails to load reports here, not through a reply.
    worker.addEventListener("error", (e) => {
      e.preventDefault();
      for (const w of waiting.values()) w.reject(new Error(e.message || "the engine's worker did not start"));
      waiting.clear();
    });
    boot = send<Booted>({ op: "boot", wasm: WASM, corpus: CORPUS });
  }
  boot.then(
    (b) => {
      report = b;
      set("live");
    },
    (error) => {
      console.warn("cass's engine did not start:", error);
      set("failed");
    },
  );
  return boot;
}

/** One engine call, made once the engine is ready. */
export function call<K extends keyof Engine>(op: K, ...args: Parameters<Engine[K]>): Promise<ReturnType<Engine[K]>> {
  return start().then(() => send<ReturnType<Engine[K]>>({ op, args } as Request));
}

/** Calls `fn` now and on every change of the engine's state. */
export function watch(fn: (state: State, booted?: Booted) => void) {
  watchers.add(fn);
  fn(state, report);
}

const quietly = () => void start().catch(() => {});

/** Starts the engine on the first sign of interest in `el`. */
export function warmOn(el: Element) {
  const go = () => {
    for (const type of INTEREST) el.removeEventListener(type, go);
    quietly();
  };
  for (const type of INTEREST) el.addEventListener(type, go, { passive: true });
}

let armed = false;
/** Starts the engine when the loaded page goes idle, unless the reader asked to save data. */
export function warmWhenIdle() {
  if (armed) return;
  armed = true;
  const connection = (navigator as Navigator & { connection?: { saveData?: boolean; effectiveType?: string } }).connection;
  if (connection?.saveData || /2g$/.test(connection?.effectiveType ?? "")) return;
  const later = () =>
    setTimeout(() => {
      if (typeof requestIdleCallback === "function") requestIdleCallback(quietly, { timeout: 3000 });
      else quietly();
    }, IDLE_DELAY);
  if (document.readyState === "complete") later();
  else addEventListener("load", later, { once: true });
}
