/** Run: node --experimental-vm-modules --test tests/pages/clipboard-lifecycle.test.mjs
 * Executes shipped share.js and auth.js with controlled browser boundaries.
 * This exercises lock/expiry cancellation, not browser permissions, cameras or SQLite-WASM.
 */
import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(process.env.CASS_SHARE_SOURCE ||
  new URL("../../src/pages_assets/share.js", import.meta.url), "utf8");

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

async function fixture({ native, focus, select, copy } = {}) {
  const listeners = new Set();
  const nodes = [];
  const calls = [];
  const window = {
    location: { href: "https://example.invalid/archive/" },
    addEventListener(type, handler) { assert.equal(type, "cass:lock"); listeners.add(handler); },
    removeEventListener(type, handler) { assert.equal(type, "cass:lock"); listeners.delete(handler); },
  };
  const lock = () => { for (const handler of [...listeners]) handler(); };
  const document = {
    body: {
      appendChild(node) { calls.push("append"); node.parentNode = this; },
      removeChild(node) { calls.push("remove"); node.parentNode = null; },
    },
    createElement(tag) {
      assert.equal(tag, "textarea"); calls.push("create");
      const node = { value: "", style: {}, setAttribute() {},
        focus() { calls.push("focus"); focus?.(lock); },
        select() { calls.push("select"); select?.(lock); },
      };
      nodes.push(node); return node;
    },
    execCommand(command) {
      assert.equal(command, "copy"); calls.push("copy");
      return copy ? copy(lock) : true;
    },
  };
  const context = vm.createContext({ window, document,
    navigator: native ? { clipboard: { writeText(text) { calls.push(["native", text]); return native(); } } } : {},
    console: { error() {}, debug() {} }, URL, URLSearchParams,
  });
  const router = new vm.SyntheticModule([
    "buildConversationPath", "buildSearchPath", "parseConversationRouteParts", "splitRouteQuery",
  ], function () {
    this.setExport("buildConversationPath", id => `/c/${id}`);
    this.setExport("buildSearchPath", () => "/search");
    this.setExport("parseConversationRouteParts", () => null);
    this.setExport("splitRouteQuery", value => value.split("?"));
  }, { context });
  const module = new vm.SourceTextModule(source, { context });
  await module.link(name => { assert.equal(name, "./router.js"); return router; });
  await module.evaluate();
  return { api: module.namespace, lock, calls, nodes, listeners };
}

for (const boundary of ["lock", "abort", "navigation"]) {
  test(`pending native rejection cannot start fallback after ${boundary}`, async () => {
    const pending = deferred();
    const f = await fixture({ native: () => pending.promise });
    const controller = new AbortController();
    let current = true;
    const result = f.api.copyTextToClipboard("private transcript", {
      signal: controller.signal, isCurrent: () => current,
    });
    assert.equal(f.calls.length, 1);
    if (boundary === "lock") f.lock();
    if (boundary === "abort") controller.abort();
    if (boundary === "navigation") current = false;
    pending.reject(new Error("permission denied"));
    assert.equal(await result, false);
    assert.equal(f.nodes.length, 0, "cancelled plaintext must not enter the DOM");
    assert.equal(f.listeners.size, 0);
  });
}

test("native success after lock is not reported as a current successful copy", async () => {
  const pending = deferred();
  const f = await fixture({ native: () => pending.promise });
  const result = f.api.copyTextToClipboard("sent to browser");
  f.lock(); pending.resolve();
  assert.equal(await result, false);
  assert.equal(f.calls.length, 1, "already-issued native write cannot be retracted or retried");
  assert.equal(f.nodes.length, 0);
  assert.equal(f.listeners.size, 0);
});

test("already aborted or obsolete requests do not attempt any clipboard work", async () => {
  const f = await fixture({ native: () => Promise.resolve() });
  const controller = new AbortController(); controller.abort();
  assert.equal(await f.api.copyTextToClipboard("secret", { signal: controller.signal }), false);
  assert.equal(await f.api.copyTextToClipboard("secret", { isCurrent: () => false }), false);
  assert.deepEqual(f.calls, []);
  assert.equal(f.listeners.size, 0);
});

for (const trigger of ["focus", "select"]) {
  test(`synchronous lock during fallback ${trigger} clears plaintext before copy`, async () => {
    const f = await fixture({ [trigger]: lock => lock() });
    assert.equal(await f.api.copyTextToClipboard("private transcript"), false);
    assert.ok(!f.calls.includes("copy"));
    assert.equal(f.nodes.length, 1);
    assert.equal(f.nodes[0].value, "");
    assert.equal(f.nodes[0].parentNode, null);
    assert.equal(f.listeners.size, 0);
  });
}

test("current native success needs no fallback and releases the lock listener", async () => {
  const f = await fixture({ native: () => Promise.resolve() });
  assert.equal(await f.api.copyTextToClipboard("ordinary copy"), true);
  assert.deepEqual(f.calls, [["native", "ordinary copy"]]);
  assert.equal(f.listeners.size, 0);
});

for (const native of [undefined, () => Promise.reject(new Error("unavailable"))]) {
  test(`current ${native ? "denied" : "unavailable"} native clipboard still uses fallback`, async () => {
    const f = await fixture({ native });
    assert.equal(await f.api.copyTextToClipboard("ordinary copy"), true);
    assert.ok(f.calls.includes("copy"));
    assert.equal(f.nodes[0].value, "");
    assert.equal(f.nodes[0].parentNode, null);
    assert.equal(f.listeners.size, 0);
  });
}

test("fallback exceptions clear the temporary value and detach its DOM node", async () => {
  const f = await fixture({ copy: () => { throw new Error("copy failed"); } });
  assert.equal(await f.api.copyTextToClipboard("secret"), false);
  assert.equal(f.nodes[0].value, "");
  assert.equal(f.nodes[0].parentNode, null);
  assert.equal(f.listeners.size, 0);
});

test("invalid inputs reject before side effects and throwing currency checks fail closed", async () => {
  const f = await fixture({ native: () => Promise.resolve() });
  await assert.rejects(f.api.copyTextToClipboard(null), { name: "TypeError" });
  await assert.rejects(f.api.copyTextToClipboard("text", { isCurrent: true }), { name: "TypeError" });
  assert.equal(await f.api.copyTextToClipboard("text", { isCurrent: () => { throw Error("stale"); } }), false);
  assert.deepEqual(f.calls, []);
  assert.equal(f.listeners.size, 0);
});

test("existing link-copy entry points keep the ordinary successful result contract", async () => {
  const f = await fixture({ native: () => Promise.resolve() });
  const result = await f.api.copyConversationLink(17);
  assert.equal(result.success, true);
  assert.equal(result.link, "https://example.invalid/archive/#/c/17");
  assert.equal(f.listeners.size, 0);
});

// Evaluate the complete authentication module. The appended exports only expose
// private entry points and fixture state; no production function is replaced.
const authSource = readFileSync(process.env.CASS_AUTH_SOURCE ||
  new URL("../../src/pages_assets/auth.js", import.meta.url), "utf8");
const sessionSource = readFileSync(
  new URL("../../src/pages_assets/session.js", import.meta.url), "utf8");
const databaseSource = readFileSync(
  new URL("../../src/pages_assets/database.js", import.meta.url), "utf8");
const storageSource = readFileSync(
  new URL("../../src/pages_assets/storage.js", import.meta.url), "utf8");
const AUTH_DEK = Buffer.alloc(32, 23).toString("base64");

async function authFixture(options = {}) {
  let now = 1_700_000_000_000;
  let nextTimer = 1;
  const timers = new Map(), nodes = new Map(), listeners = new Map();
  const events = [], workers = [], dbCalls = [], imports = [];
  const node = id => {
    if (!nodes.has(id)) {
      const classes = new Set();
      nodes.set(id, {
        value: "", textContent: "", disabled: false, style: {},
        classList: {
          add(name) { classes.add(name); }, remove(name) { classes.delete(name); },
          contains(name) { return classes.has(name); },
        },
        querySelector(selector) { return node(`${id}:${selector}`); },
        closest() { return null; }, replaceChildren() {}, appendChild() {}, addEventListener() {}, focus() {},
      });
    }
    return nodes.get(id);
  };
  const makeStorage = () => {
    const values = new Map();
    return { values, get length() { return values.size; }, key(index) { return [...values.keys()][index] ?? null; },
      getItem(key) { return values.get(key) ?? null; },
      setItem(key, value) { values.set(key, String(value)); },
      removeItem(key) { values.delete(key); } };
  };
  const sessionStorage = makeStorage(), localStorage = makeStorage();
  const window = {
    cassSession: null,
    setTimeout(callback, delay) {
      if (options.timerFailure) throw new Error("timer unavailable");
      const id = nextTimer++; timers.set(id, { callback, delay }); return id;
    },
    addEventListener(type, handler) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(handler);
    },
    dispatchEvent(event) {
      events.push(event);
      for (const handler of listeners.get(event.type) || []) handler(event);
    },
  };
  const document = { readyState: "loading", hidden: false,
    getElementById: node, addEventListener() {}, querySelector() { return null; },
    createElement: () => ({ className: "", appendChild() {} }) };
  const context = vm.createContext({ window, document, localStorage, sessionStorage,
    URL, Uint8Array, ArrayBuffer, atob, btoa, AbortController, TextEncoder, TextDecoder, crypto: webcrypto,
    navigator: options.navigator || {}, confirm: () => true,
    Date: class extends Date { static now() { return now; } },
    clearTimeout(id) { timers.delete(id); },
    console: { error() {}, warn() {}, debug() {}, log() {} },
    CustomEvent: class { constructor(type, options = {}) { this.type = type; this.detail = options.detail; } },
    Worker: class {
      constructor() { this.messages = []; this.terminated = false; workers.push(this); }
      postMessage(message) { this.messages.push(message); }
      terminate() { this.terminated = true; }
    },
    fetch: options.fetch,
  });
  const synthetic = entries => new vm.SyntheticModule(Object.keys(entries), function () {
    for (const [key, value] of Object.entries(entries)) this.setExport(key, value);
  }, { context });
  const storage = options.productionStorage ? new vm.SourceTextModule(storageSource, {
    context, initializeImportMeta(meta) { meta.url = "https://example.invalid/archive/storage.js"; },
  }) : synthetic({
    StorageMode: { MEMORY: "memory", SESSION: "session", LOCAL: "local" },
    getArchiveScopeId: () => "fixture",
    getStorageMode: () => options.storageMode || "session",
    getStoredMode: () => options.storageMode || "session",
    async initStorage() {},
  });
  await storage.link(() => { throw new Error("unexpected storage dependency"); });
  await storage.evaluate();
  const session = new vm.SourceTextModule(sessionSource, { context });
  await session.link(name => { assert.equal(name, "./storage.js"); return storage; });
  await session.evaluate();
  const dependencies = {
    "./storage.js": storage,
    "./session.js": session,
    "./coi-detector.js": synthetic({ COI_STATE: {}, getCOIState() {},
      initCOIDetection() {}, onServiceWorkerActivated() {} }),
    "./password-strength.js": synthetic({ createStrengthMeter() {} }),
    "./sw-register.js": synthetic({ registerServiceWorker() {} }),
  };
  let database = synthetic({
    async initDatabase(bytes) {
      dbCalls.push(["init", [...bytes]]);
      await options.initializeDatabase?.(dbCalls.filter(call => call[0] === "init").length);
    },
    getStatistics() { return { conversations: 1, messages: 1 }; },
    closeDatabase() { dbCalls.push(["close"]); },
  });
  if (options.productionDatabase) {
    // Keep the actual database generation/admission/cleanup code. Only the
    // external SQLite-WASM runtime is controlled to pause its startup.
    const heap = new Uint8Array(1024);
    const sqlite = {
      oo1: { DB: class {
        constructor() { this.pointer = 1; dbCalls.push(["native-open"]); }
        checkRc(code) { assert.equal(code, 0); }
        close() { dbCalls.push(["native-close"]); }
      } },
      wasm: { alloc: () => 8, heap8u: () => heap, dealloc() {} },
      capi: { sqlite3_deserialize: () => 0 },
    };
    const vendor = synthetic({ default: async () => {
      await options.initializeWasm?.();
      return sqlite;
    } });
    await vendor.link(() => { throw new Error("unexpected vendor dependency"); });
    await vendor.evaluate();
    database = new vm.SourceTextModule(databaseSource, {
      context, initializeImportMeta(meta) { meta.url = "https://example.invalid/archive/database.js"; },
      async importModuleDynamically(name) {
        assert.equal(name, "https://example.invalid/archive/vendor/sqlite3.mjs");
        return vendor;
      },
    });
  }
  await database.link(() => { throw new Error("unexpected database dependency"); });
  await database.evaluate();
  dependencies["./database.js"] = database;
  const viewer = synthetic({ init() {} });
  await viewer.link(() => { throw new Error("unexpected viewer dependency"); });
  await viewer.evaluate();
  const module = new vm.SourceTextModule(`${authSource}
    export { init, lockArchive, restoreSession, persistSession, clearStoredSession, expireActiveSession,
      handleWorkerError, handleDecryptFailed, recoverFromAppInitFailure,
      handleDecryptSuccess, loadUnencryptedDatabase, closeLiveDatabase,
      beginAppInitAttempt, handleSessionVisibilityChange, getSessionKeys,
      handleUnlockClick, unlockWithRecoveryText, openQrScanner, closeQrScanner,
      setupEventListeners, getTofuKey, loadArchiveMetadata, acceptNewFingerprint, ownerFingerprint };
    export function prepareFixture(scanner, key, fixtureConfig, startup) {
      cacheElements();
      config = fixtureConfig || { encrypted: true, export_id: "fixture" };
      qrScanner = scanner;
      window.cassSession = key ? { dek: key, config } : null;
      elements.appScreen.classList[startup ? "add" : "remove"]("hidden");
      elements.authScreen.classList[startup ? "remove" : "add"]("hidden");
      elements.passwordInput.value = "private password";
      if (!startup) initializeCryptoWorker();
    }
    export function blockBrowserStorage(name) {
      // Define the denial inside the browser realm: Node's contextified outer
      // object otherwise turns a throwing host getter into undefined.
      Object.defineProperty(globalThis, name, {
        configurable: true, get() { throw new Error("browser storage is blocked"); },
      });
    }
    export function allowBrowserStorage(name, storage) {
      Object.defineProperty(globalThis, name, { configurable: true, value: storage });
    }
  `, { context, initializeImportMeta(meta) { meta.url = "https://example.invalid/archive/auth.js"; },
    async importModuleDynamically(name) {
      if (name === "./viewer.js") return viewer;
      assert.equal(name, "./database.js");
      imports.push(name);
      await options.importDatabase?.(imports.length);
      return database;
    },
  });
  await module.link(name => {
    assert.ok(dependencies[name], `unexpected auth dependency ${name}`);
    return dependencies[name];
  });
  await module.evaluate();
  const api = module.namespace;
  api.prepareFixture(options.scanner || null, options.startup ? null : AUTH_DEK,
    options.config, options.startup);
  const keys = api.getSessionKeys();
  const activeStorage = options.storageMode === "local" ? localStorage : sessionStorage;
  const seedSession = expiry => {
    activeStorage.setItem(keys.DEK, AUTH_DEK);
    activeStorage.setItem(keys.UNLOCKED, "true");
    if (expiry !== null) activeStorage.setItem(keys.EXPIRY, expiry);
  };
  async function loadSettings() {
    const source = readFileSync(new URL("../../src/pages_assets/settings.js", import.meta.url), "utf8");
    const module = new vm.SourceTextModule(source + "\nexport { handleClearAll, handleResetSession };", { context });
    await module.link(name => { assert.equal(name, "./storage.js"); return storage; });
    await module.evaluate();
    await module.namespace.initSettings(null, { onSessionReset(action, storageCleanup) {
      window.dispatchEvent({ type: "cass:lock", detail: { action, source: "viewer", storageCleanup } });
    } });
    return module.namespace;
  }
  return { api, node, window, events, workers, timers, dbCalls, imports, loadSettings,
    storage: storage.namespace,
    database: database.namespace,
    sessionStorage, localStorage, activeStorage, keys, seedSession,
    now: () => now, advance(ms) { now += ms; } };
}

for (const action of ["handleClearAll", "handleResetSession"]) {
  for (const fails of [true, false]) {
    test(`settings ${action} locks before OPFS and keeps retries fenced through ${fails ? "failure" : "success"}`, async () => {
      const opfs = deferred(), entered = deferred(), notifications = [];
      const f = await authFixture({ productionStorage: true, navigator: { storage: {
        getDirectory() { entered.resolve(); return opfs.promise; },
      } } });
      let reloads = 0;
      f.window.location = { href: "https://example.invalid/archive/", reload() { reloads++; } };
      f.window.showNotification = (message, type) => notifications.push({ message, type });
      f.api.setupEventListeners();
      f.seedSession(String(f.now() + 60_000));
      const settings = await f.loadSettings();
      const pending = settings[action]();
      assert.equal(f.window.cassSession, null);
      assert.equal(f.activeStorage.getItem(f.keys.DEK), null);
      assert.ok(f.node("app-screen").classList.contains("hidden"));
      assert.ok(f.dbCalls.some(call => call[0] === "close"));
      await entered.promise;
      // A second lock must not reopen the form during the first cleanup.
      const repeated = f.api.lockArchive();
      f.node("password").value = "fixture retry";
      f.api.handleUnlockClick({ preventDefault() {} });
      assert.equal(f.node("unlock-btn").disabled, true);
      assert.equal(f.workers.at(-1).messages.length, 0);
      if (fails) opfs.reject(new Error("OPFS unavailable"));
      else opfs.resolve({ async *keys() {} });
      await Promise.all([pending, repeated]);
      assert.equal(f.node("unlock-btn").disabled, false);
      assert.equal(notifications.at(-1).type, fails ? "error" : "success");
      assert.equal(reloads, Number(action === "handleResetSession" && !fails));
    });
  }
}

for (const expiry of [null, "", "garbage", "NaN", "Infinity", "1700000060000suffix",
  "1700000060000.5", " 1700000060000", "+1700000060000", "1.7e12", "01700000060000",
  "0", "1699999999999", "1700000000000", "9007199254740992", "1702147483648"]) {
  test(`authentication refuses unusable stored expiry ${JSON.stringify(expiry)}`, async () => {
    const f = await authFixture();
    f.seedSession(expiry);
    assert.equal(f.api.restoreSession(), false);
    assert.equal(f.window.cassSession, null);
    assert.equal(f.timers.size, 0);
    assert.equal(f.activeStorage.values.size, 0, "rejected DEK and unlock markers must be cleared");
  });
}

for (const storageMode of ["session", "local"]) {
  test(`authentication restores a valid ${storageMode} deadline and enforces it on visibility`, async () => {
    const f = await authFixture({ storageMode });
    f.seedSession(String(f.now() + 60_000));
    assert.equal(f.api.restoreSession(), true);
    assert.equal(f.window.cassSession.dek, AUTH_DEK);
    assert.equal(f.timers.size, 1);
    assert.equal([...f.timers.values()][0].delay, 60_000);
    f.advance(60_000);
    f.api.handleSessionVisibilityChange();
    assert.equal(f.window.cassSession, null);
    assert.ok(f.node("app-screen").classList.contains("hidden"));
    assert.equal(f.events.at(-1).detail.action, "expired");
    await Promise.resolve();
  });
}

test("authentication never publishes a restored key when its expiry timer fails", async () => {
  const f = await authFixture({ timerFailure: true });
  f.seedSession(String(f.now() + 60_000));
  assert.equal(f.api.restoreSession(), false);
  assert.equal(f.window.cassSession, null);
  assert.equal(f.activeStorage.values.size, 0);
});

test("changing persistence cannot renew an already expired authentication session", async () => {
  const f = await authFixture();
  assert.equal(f.api.persistSession(AUTH_DEK, f.now()), false);
  assert.equal(f.window.cassSession, null);
  assert.equal(f.timers.size, 0);
  assert.equal(f.activeStorage.values.size, 0);
  assert.equal(f.events.at(-1).type, "cass:lock");
});

test("fresh authentication keeps the default deadline when persistence changes", async () => {
  const options = { storageMode: "memory" };
  const f = await authFixture(options);
  f.api.persistSession(AUTH_DEK);
  const deadline = f.now() + 4 * 60 * 60 * 1000;
  assert.equal(f.sessionStorage.values.size + f.localStorage.values.size, 0);
  assert.equal([...f.timers.values()][0].delay, 4 * 60 * 60 * 1000);
  f.advance(10_000);
  options.storageMode = "session";
  f.api.persistSession(AUTH_DEK);
  assert.equal(f.sessionStorage.getItem(f.keys.EXPIRY), String(deadline));
  options.storageMode = "local";
  f.api.persistSession(AUTH_DEK);
  assert.equal(f.sessionStorage.values.size, 0);
  assert.equal(f.localStorage.getItem(f.keys.EXPIRY), String(deadline));
  assert.equal([...f.timers.values()][0].delay, deadline - f.now());
});

for (const denial of ["getter", "methods", "missing"]) {
  test(`fresh memory-only authentication works when unused storage ${denial} access is denied`, async () => {
    const f = await authFixture({ storageMode: "memory" });
    for (const name of ["sessionStorage", "localStorage"]) {
      if (denial === "getter") {
        f.api.blockBrowserStorage(name);
      } else if (denial === "missing") {
        f.api.allowBrowserStorage(name, undefined);
      } else {
        f[name].getItem = () => { throw new Error("browser storage is blocked"); };
        f[name].removeItem = () => { throw new Error("browser storage is blocked"); };
      }
    }
    assert.equal(f.api.persistSession(AUTH_DEK), true);
    assert.equal(f.window.cassSession.dek, AUTH_DEK);
    assert.equal(f.timers.size, 1);
    assert.equal(f.sessionStorage.values.size + f.localStorage.values.size, 0);
    const cleanup = f.api.clearStoredSession();
    assert.equal(cleanup.cleared, false, "unavailable storage was not verified empty");
    await f.api.lockArchive();
    assert.equal(f.window.cassSession, null);
    assert.equal(f.timers.size, 0);
    assert.match(f.node("auth-error:.error-message").textContent, /could not clear.*saved session/i);
  });
}

test("a missing store cannot certify cleanup or prevent revoking the other store", async () => {
  const f = await authFixture({ storageMode: "local" });
  f.seedSession(String(f.now() + 60_000));
  assert.equal(f.localStorage.getItem(f.keys.DEK), AUTH_DEK);
  f.api.allowBrowserStorage("sessionStorage", undefined);
  const result = f.api.clearStoredSession();
  assert.equal(result.cleared, false);
  assert.equal(result.knownResidue, false);
  assert.equal(f.localStorage.getItem(f.keys.DEK), null);
  assert.equal(f.localStorage.getItem(f.keys.UNLOCKED), null);
  assert.equal(f.localStorage.getItem(f.keys.EXPIRY), null);
  f.api.allowBrowserStorage("sessionStorage", f.sessionStorage);
  assert.equal(f.api.clearStoredSession().cleared, true);
});

test("verified empty storage does not prevent memory-only use when removal is disabled", async () => {
  const f = await authFixture({ storageMode: "memory" });
  let removals = 0;
  for (const storage of [f.sessionStorage, f.localStorage]) {
    storage.removeItem = () => { removals += 1; throw new Error("deletion denied"); };
  }
  assert.equal(f.api.persistSession(AUTH_DEK), true);
  assert.equal(removals, 0, "already empty keys need no mutation");
  assert.equal(f.api.clearStoredSession().cleared, true);
});

for (const storageMode of ["session", "local"]) {
  for (const origin of ["observed", "persisted", "partial-write"]) {
    test(`memory-only retry refuses inaccessible ${storageMode} keys after ${origin}`, async () => {
      const options = { storageMode };
      const f = await authFixture(options);
      const name = `${storageMode}Storage`;
      const denyStorage = () => f.api.blockBrowserStorage(name);
      if (origin === "observed") {
        f.seedSession(String(f.now() + 60_000));
        assert.equal(f.api.restoreSession(), true);
        denyStorage();
      } else if (origin === "persisted") {
        assert.equal(f.api.persistSession(AUTH_DEK), true);
        denyStorage();
      } else {
        const write = f.activeStorage.setItem.bind(f.activeStorage);
        f.activeStorage.setItem = (key, value) => {
          write(key, value);
          if (key === f.keys.DEK) {
            denyStorage();
            throw new Error("write failed after retaining the key");
          }
        };
        assert.equal(f.api.persistSession(AUTH_DEK), false);
      }
      options.storageMode = "memory";
      assert.equal(f.api.persistSession(AUTH_DEK), false);
      assert.equal(f.window.cassSession, null);
      assert.equal(f.timers.size, 0);
      assert.equal(f.activeStorage.values.get(f.keys.DEK), AUTH_DEK);
      assert.match(f.node("auth-error:.error-message").textContent, /could not clear.*saved session/i);
    });
  }
}

test("verified deletion releases prior persistence ownership before a later memory-only unlock", async () => {
  const options = { storageMode: "local" };
  const f = await authFixture(options);
  assert.equal(f.api.persistSession(AUTH_DEK), true);
  f.api.blockBrowserStorage("localStorage");
  options.storageMode = "memory";
  assert.equal(f.api.persistSession(AUTH_DEK), false);
  f.api.allowBrowserStorage("localStorage", f.localStorage);
  assert.equal(f.api.clearStoredSession().cleared, true);
  assert.equal(f.localStorage.values.size, 0);
  f.api.blockBrowserStorage("localStorage");
  assert.equal(f.api.persistSession(AUTH_DEK), true, "the previous key was verifiably deleted");
});

for (const storageMode of ["session", "local"]) {
  test(`authentication startup restores saved ${storageMode} preference through the real storage module`, async () => {
    const config = { encrypted: true, export_id: "Zmlyc3QtdmlzaXQ=" };
    const f = await authFixture({
      productionStorage: true, startup: true, storageMode, config,
      fetch: async url => url.pathname.endsWith("config.json")
        ? Response.json(config) : new Response(null, { status: 404 }),
    });
    f.localStorage.setItem(f.storage.StorageKeys.MODE, storageMode);
    const digest = createHash("sha256").update(JSON.stringify(config)).digest("hex");
    f.localStorage.setItem(f.api.getTofuKey(), digest.slice(0, 16).match(/../g).join(":"));
    f.seedSession(String(f.now() + 60_000));
    assert.equal(f.storage.getStorageMode(), "memory", "the module starts with the secure default");
    await f.api.init();
    assert.equal(f.storage.getStorageMode(), storageMode);
    assert.equal(f.window.cassSession.dek, AUTH_DEK);
    assert.equal(f.activeStorage.getItem(f.keys.DEK), AUTH_DEK);
    assert.equal(f.workers.at(-1).messages[0].type, "DECRYPT_DATABASE");
    assert.equal(f.timers.size, 1);
    assert.equal([...f.timers.values()][0].delay, 60_000);
  });
}

test("fresh startup and password unlock stay memory-only when the browser blocks both storage backends", async () => {
  const config = { encrypted: true, export_id: "Zmlyc3QtdmlzaXQ=" };
  const f = await authFixture({
    productionStorage: true, startup: true, config,
    fetch: async url => url.pathname.endsWith("config.json")
        ? Response.json(config) : new Response(null, { status: 404 }),
  });
  f.api.blockBrowserStorage("sessionStorage");
  f.api.blockBrowserStorage("localStorage");
  await f.api.init();
  assert.equal(f.storage.getStorageMode(), "memory");
  assert.equal(f.window.cassSession, null);
  f.node("password").value = "private password";
  await f.api.handleUnlockClick();
  const worker = f.workers.at(-1);
  const unlock = worker.messages.at(-1);
  assert.equal(unlock.type, "UNLOCK_PASSWORD");
  worker.onmessage({ data: { type: "UNLOCK_SUCCESS", requestId: unlock.requestId, dek: AUTH_DEK } });
  assert.equal(worker.messages.at(-1).type, "DECRYPT_DATABASE");
  assert.equal(f.window.cassSession.dek, AUTH_DEK);
  assert.equal(f.node("app-screen").classList.contains("hidden"), false);
  assert.equal(f.sessionStorage.values.size + f.localStorage.values.size, 0);
  assert.equal(f.api.clearStoredSession().cleared, false);
});

for (const initialized of [false, true]) {
  test(`an intentional memory choice survives ${initialized ? "repeated" : "first"} initialization after preference writes fail`, async () => {
    const f = await authFixture({ productionStorage: true });
    f.localStorage.setItem(f.storage.StorageKeys.MODE, "local");
    if (initialized) await f.storage.initStorage();
    f.localStorage.setItem = () => { throw new Error("preferences are read-only"); };
    await f.storage.setStorageMode("memory");
    assert.equal(f.localStorage.getItem(f.storage.StorageKeys.MODE), "local");
    assert.equal(await f.storage.initStorage(), "memory", "viewer initialization cannot undo the live choice");
    assert.equal(await f.storage.initStorage(), "memory", "reopening the viewer cannot reset it either");
    assert.equal(f.api.persistSession(AUTH_DEK), true);
    assert.equal(f.storage.getStorageMode(), "memory");
    assert.equal(f.localStorage.getItem(f.keys.DEK), null);
    assert.equal(f.sessionStorage.getItem(f.keys.DEK), null);
  });
}

for (const silentlyRefuse of [false, true]) {
  test(`authentication lock reports ${silentlyRefuse ? "silent" : "throwing"} storage cleanup failure and continues clearing`, async () => {
    const f = await authFixture();
    f.seedSession(String(f.now() + 60_000));
    for (const [key, value] of f.sessionStorage.values) f.localStorage.setItem(key, value);
    const remove = f.sessionStorage.removeItem.bind(f.sessionStorage);
    f.sessionStorage.removeItem = key => {
      if (key === f.keys.DEK) {
        if (silentlyRefuse) return;
        throw new Error("storage removal refused");
      }
      remove(key);
    };

    await f.api.lockArchive({ broadcast: true });
    assert.equal(f.window.cassSession, null);
    assert.equal(f.timers.size, 0);
    assert.ok(f.node("app-screen").classList.contains("hidden"));
    assert.equal(f.sessionStorage.getItem(f.keys.DEK), AUTH_DEK, "the refused deletion is not claimed successful");
    assert.equal(f.sessionStorage.getItem(f.keys.UNLOCKED), null, "one failed key must not skip revocation");
    assert.equal(f.sessionStorage.getItem(f.keys.EXPIRY), null);
    assert.equal(f.localStorage.values.size, 0, "the independent backend must still be cleared");
    assert.match(f.node("auth-error:.error-message").textContent, /could not clear.*saved session/i);
    assert.equal(f.node("auth-error:.error-message").textContent.includes(AUTH_DEK), false);
    assert.equal(f.api.restoreSession(), false, "partial key residue is not a restorable session");
  });
}

for (const storageMode of ["session", "local"]) {
  for (const rejectedField of ["EXPIRY", "DEK", "UNLOCKED"]) {
    for (const silentlyRefuse of [false, true]) {
      test(`authentication refuses ${storageMode} persistence when ${rejectedField} ${silentlyRefuse ? "is not stored" : "throws"}`, async () => {
        const f = await authFixture({ storageMode });
        const write = f.activeStorage.setItem.bind(f.activeStorage);
        f.activeStorage.setItem = (key, value) => {
          if (key === f.keys[rejectedField]) {
            if (silentlyRefuse) return;
            throw new Error("storage quota exceeded");
          }
          write(key, value);
        };
        assert.equal(f.api.persistSession(AUTH_DEK), false);
        assert.equal(f.window.cassSession, null);
        assert.equal(f.timers.size, 0);
        assert.equal(f.activeStorage.values.size, 0, "a partial session write must be rolled back");
        assert.ok(f.node("app-screen").classList.contains("hidden"));
        assert.match(f.node("auth-error:.error-message").textContent, /save.*session/i);
        assert.equal(f.events.at(-1).type, "cass:lock");
      });
    }
  }
}

test("authentication cannot replace a persisted key while prior cleanup is refused", async () => {
  const f = await authFixture();
  f.seedSession(String(f.now() + 60_000));
  const remove = f.activeStorage.removeItem.bind(f.activeStorage);
  f.activeStorage.removeItem = key => {
    if (key === f.keys.DEK) throw new Error("storage removal refused");
    remove(key);
  };
  const writes = [];
  f.activeStorage.setItem = (key, value) => writes.push([key, value]);
  assert.equal(f.api.persistSession(btoa("x".repeat(32))), false);
  assert.equal(f.window.cassSession, null);
  assert.deepEqual(writes, [], "do not publish a replacement into ambiguous persistent state");
  assert.equal(f.activeStorage.getItem(f.keys.UNLOCKED), null);
});

test("switching to memory-only storage locks and reports an uncleared saved key", async () => {
  const options = { storageMode: "local" };
  const f = await authFixture(options);
  assert.equal(f.api.persistSession(AUTH_DEK), true);
  f.api.setupEventListeners();
  const remove = f.localStorage.removeItem.bind(f.localStorage);
  f.localStorage.removeItem = key => {
    if (key === f.keys.DEK) throw new Error("storage removal refused");
    remove(key);
  };
  options.storageMode = "memory";
  f.window.dispatchEvent({ type: "cass:session-mode-change", detail: { mode: "memory" } });
  assert.equal(f.window.cassSession, null);
  assert.ok(f.node("app-screen").classList.contains("hidden"));
  assert.equal(f.localStorage.getItem(f.keys.UNLOCKED), null);
  assert.match(f.node("auth-error:.error-message").textContent, /could not clear.*saved session/i);
});

test("successful persistent authentication remains restorable after verified storage writes", async () => {
  const f = await authFixture({ storageMode: "local" });
  assert.equal(f.api.persistSession(AUTH_DEK), true);
  assert.equal(f.localStorage.getItem(f.keys.UNLOCKED), "true");
  f.window.cassSession = null;
  assert.equal(f.api.restoreSession(), true);
  assert.equal(f.window.cassSession.dek, AUTH_DEK);
  assert.equal(f.timers.size, 1);
  assert.equal([...f.timers.values()][0].delay, 4 * 60 * 60 * 1000);
});

for (const boundary of ["lock", "expiry", "worker-error", "decrypt-error", "init-error"]) {
  test(`authentication ${boundary} fences plaintext before a stalled camera can finish`, async () => {
    const scanner = deferred();
    const f = await authFixture({ scanner: { stop: () => scanner.promise, clear() {} } });
    f.seedSession(String(f.now() + 60_000));
    const observed = [];
    f.window.addEventListener("cass:lock", () => observed.push({
      key: f.window.cassSession, hidden: f.node("app-screen").classList.contains("hidden"),
    }));
    let pending;
    try {
      if (boundary === "lock") pending = f.api.lockArchive({ broadcast: true });
      if (boundary === "expiry") pending = f.api.expireActiveSession();
      if (boundary === "worker-error") pending = f.api.handleWorkerError(new Error("worker stopped"));
      if (boundary === "decrypt-error") pending = f.api.handleDecryptFailed({ error: "bad payload" });
      if (boundary === "init-error") pending = f.api.recoverFromAppInitFailure("init failed", new Error("bad DB"));
      assert.equal(f.window.cassSession, null);
      assert.ok(f.node("app-screen").classList.contains("hidden"));
      assert.ok(!f.node("auth-screen").classList.contains("hidden"));
      assert.equal(f.node("password").value, "");
      assert.equal(f.activeStorage.values.size, 0);
      assert.deepEqual(observed, [{ key: null, hidden: true }]);
      assert.ok(f.workers[0].terminated);
      await pending;
      // This wait completes while stop() is still unresolved: database cleanup
      // and the retry form must not depend on camera hardware making progress.
      await new Promise(resolve => setImmediate(resolve));
      assert.ok(f.dbCalls.some(call => call[0] === "close"));
    } finally { scanner.resolve(); }
  });
}

test("late decrypted payload cannot initialize or close a newer archive after lock", async () => {
  const importGate = deferred(), importing = deferred();
  const f = await authFixture({ importDatabase: async count => {
    if (count === 1) { importing.resolve(); await importGate.promise; }
  } });
  const staleBytes = new Uint8Array([9, 8, 7]);
  const stale = f.api.handleDecryptSuccess({ dbBytes: staleBytes });
  await importing.promise;
  await f.api.lockArchive({ broadcast: true });
  f.api.beginAppInitAttempt();
  f.window.cassSession = { dek: AUTH_DEK };
  await f.api.handleDecryptSuccess({ dbBytes: new Uint8Array([1, 2, 3]) });
  importGate.resolve();
  await stale;
  assert.deepEqual(f.dbCalls, [["close"], ["init", [1, 2, 3]]]);
  assert.deepEqual([...staleBytes], [0, 0, 0]);
  assert.equal(f.window.cassSession.dek, AUTH_DEK);
  assert.equal(f.events.filter(event => event.type === "cass:db-ready").length, 1);
});

test("late cancelled initialization cannot close the replacement database", async () => {
  const initializing = deferred(), initGate = deferred();
  const f = await authFixture({ initializeDatabase: async count => {
    if (count === 1) { initializing.resolve(); await initGate.promise; }
  } });
  const bytes = new Uint8Array([9, 8, 7]);
  const stale = f.api.handleDecryptSuccess({ dbBytes: bytes });
  await initializing.promise;
  await f.api.lockArchive({ broadcast: true });
  f.api.beginAppInitAttempt();
  f.window.cassSession = { dek: AUTH_DEK };
  await f.api.handleDecryptSuccess({ dbBytes: new Uint8Array([1, 2, 3]) });
  initGate.reject(new Error("Database initialization was cancelled"));
  await stale;
  assert.equal(f.dbCalls.filter(call => call[0] === "close").length, 1);
  assert.equal(f.events.filter(event => event.type === "cass:db-ready").length, 1);
  assert.deepEqual([...bytes], [0, 0, 0]);
  assert.equal(f.window.cassSession.dek, AUTH_DEK);
});

test("an obsolete cleanup cannot close a newer database", async () => {
  const f = await authFixture();
  const oldToken = f.api.beginAppInitAttempt();
  f.api.beginAppInitAttempt();
  f.window.cassSession = { dek: AUTH_DEK };
  await f.api.handleDecryptSuccess({ dbBytes: new Uint8Array([1, 2, 3]) });
  await f.api.closeLiveDatabase(oldToken);
  assert.deepEqual(f.dbCalls, [["init", [1, 2, 3]]]);
});

test("plain archive loading is cancelled before a late database import materializes it", async () => {
  const importing = deferred(), importGate = deferred();
  const f = await authFixture({
    config: { encrypted: false, payload: { size_bytes: 3 } },
    fetch: async () => new Response(new Uint8Array([9, 8, 7])),
    importDatabase: async count => {
      if (count === 1) { importing.resolve(); await importGate.promise; }
    },
  });
  const stale = f.api.loadUnencryptedDatabase();
  await importing.promise;
  await f.api.lockArchive({ broadcast: true });
  importGate.resolve();
  assert.equal(await stale, false);
  assert.deepEqual(f.dbCalls, [["close"]]);
  assert.equal(f.events.filter(event => event.type === "cass:db-ready").length, 0);
});

test("lock revokes production database initialization before a late WASM runtime returns", async () => {
  const booting = deferred(), runtime = deferred();
  let runtimeStarts = 0;
  const f = await authFixture({ productionDatabase: true, initializeWasm: async () => {
    if (runtimeStarts++ === 0) {
      booting.resolve();
      await runtime.promise;
    }
  } });
  const bytes = new Uint8Array([9, 8, 7]);
  const stale = f.api.handleDecryptSuccess({ dbBytes: bytes });
  await booting.promise;
  try {
    const lock = f.api.lockArchive({ broadcast: false });
    assert.equal(f.database.isDatabaseReady(), false);
    assert.deepEqual([...bytes], [0, 0, 0], "lock must wipe pending plaintext before WASM settles");
    assert.throws(() => f.database.queryAll("SELECT 1"), /not initialized/i);
    await lock;

    // A new unlock must not wait for the obsolete runtime download/startup.
    f.api.beginAppInitAttempt();
    f.window.cassSession = { dek: AUTH_DEK };
    const replacement = new Uint8Array([1, 2, 3]);
    await f.database.initDatabase(replacement);
    assert.equal(f.database.isDatabaseReady(), true);
    assert.deepEqual([...replacement], [0, 0, 0]);
    assert.equal(runtimeStarts, 2);
    assert.deepEqual(f.dbCalls, [["native-open"]]);

    runtime.resolve();
    await stale;
    assert.equal(f.database.isDatabaseReady(), true, "stale startup must not replace or close the new database");
    assert.equal(f.window.cassSession.dek, AUTH_DEK);
    assert.deepEqual(f.dbCalls, [["native-open"]], "cancelled startup must not construct a native handle");
    const relock = f.api.lockArchive({ broadcast: false });
    assert.equal(f.database.isDatabaseReady(), false, "close must happen before lock yields");
    assert.deepEqual(f.dbCalls, [["native-open"], ["native-close"]]);
    await relock;
  } finally {
    runtime.resolve();
    await stale;
  }
});

test("cancelled startup completion cannot release a replacement database admission", async () => {
  const booting = [deferred(), deferred()];
  const runtimes = [deferred(), deferred()];
  let runtimeStarts = 0;
  const f = await authFixture({ productionDatabase: true, initializeWasm: async () => {
    const index = runtimeStarts++;
    assert.ok(index < runtimes.length, "a duplicate initialization must not start another runtime");
    booting[index].resolve();
    await runtimes[index].promise;
  } });
  const staleBytes = new Uint8Array([9, 8, 7]);
  const stale = assert.rejects(f.database.initDatabase(staleBytes), /cancelled/i);
  const currentBytes = new Uint8Array([1, 2, 3]);
  let current = null;
  try {
    await booting[0].promise;
    f.database.closeDatabase();
    assert.deepEqual([...staleBytes], [0, 0, 0]);

    current = f.database.initDatabase(currentBytes);
    // Observe an unexpected early rejection instead of hanging on booting[1].
    await Promise.race([
      booting[1].promise,
      current.then(() => { throw new Error("replacement settled before its runtime was ready"); }),
    ]);
    runtimes[0].resolve();
    await stale;
    assert.equal(f.database.isDatabaseReady(), false);
    assert.deepEqual([...currentBytes], [1, 2, 3], "stale cleanup must not wipe the replacement");
    const duplicate = new Uint8Array([4, 5, 6]);
    await assert.rejects(f.database.initDatabase(duplicate), /already in progress/i);
    assert.deepEqual([...duplicate], [0, 0, 0], "refused input still transfers cleanup ownership");
    assert.equal(runtimeStarts, 2);

    runtimes[1].resolve();
    await current;
    assert.equal(f.database.isDatabaseReady(), true);
    assert.deepEqual([...currentBytes], [0, 0, 0]);
    assert.deepEqual(f.dbCalls, [["native-open"]]);
  } finally {
    for (const runtime of runtimes) runtime.resolve();
    await Promise.allSettled([stale, current]);
    f.database.closeDatabase();
  }
});

test("worker failure synchronously closes the production database without a viewer listener", async () => {
  const f = await authFixture({ productionDatabase: true });
  await f.database.initDatabase(new Uint8Array([1, 2, 3]));
  assert.equal(f.database.isDatabaseReady(), true);
  const failure = f.api.handleWorkerError(new Error("stopped"));
  assert.equal(f.database.isDatabaseReady(), false);
  assert.deepEqual(f.dbCalls, [["native-open"], ["native-close"]]);
  await failure;
});

test("lock rejects queued unlock callbacks but permits a fresh retry after cleanup", async () => {
  const f = await authFixture();
  f.window.addEventListener("cass:lock", () => {
    f.node("password").value = "queued password";
    void f.api.handleUnlockClick();
    f.api.unlockWithRecoveryText(AUTH_DEK, "queued recovery");
  });
  await f.api.lockArchive({ broadcast: true });
  assert.equal(f.workers.at(-1).messages.length, 0);
  f.node("password").value = "fresh password";
  await f.api.handleUnlockClick();
  assert.equal(f.workers.at(-1).messages.length, 1);
  assert.equal(f.workers.at(-1).messages[0].type, "UNLOCK_PASSWORD");
});

test("a stopped camera callback cannot unlock again after the archive is locked", async () => {
  const f = await authFixture();
  const stopped = deferred();
  let onScan;
  f.window.Html5Qrcode = class {
    async start(_camera, _options, success) { onScan = success; }
    stop() { return stopped.promise; }
    clear() {}
  };
  try {
    await f.api.openQrScanner();
    assert.equal(typeof onScan, "function");
    await f.api.lockArchive({ broadcast: true });
    onScan(AUTH_DEK);
    assert.equal(f.window.cassSession, null);
    assert.equal(f.workers.at(-1).messages.length, 0);
    assert.ok(f.node("app-screen").classList.contains("hidden"));
  } finally { stopped.resolve(); }
});

test("a scanner-open request queued before lock cannot reopen the camera afterward", async () => {
  const stopped = deferred();
  const f = await authFixture({ scanner: { stop: () => stopped.promise, clear() {} } });
  let opened = 0;
  f.window.Html5Qrcode = class { constructor() { opened += 1; } async start() {} };
  const closing = f.api.closeQrScanner();
  const opening = f.api.openQrScanner();
  await f.api.lockArchive({ broadcast: true });
  stopped.resolve();
  await Promise.all([closing, opening]);
  assert.equal(opened, 0);
});

function publishedMetadata(config, payload = null) {
  const rawConfig = JSON.stringify(config, null, 2);
  const entry = bytes => ({
    size: Buffer.byteLength(bytes),
    sha256: createHash("sha256").update(bytes).digest("hex"),
  });
  const files = { "config.json": entry(rawConfig) };
  if (payload) files["payload/data.db"] = entry(payload);
  return { rawConfig, manifest: { version: 1, files } };
}

test("a stale published manifest cannot admit changed config bytes or restore a saved key", async () => {
  const config = { encrypted: true, export_id: "old" };
  const { rawConfig, manifest } = publishedMetadata(config);
  const f = await authFixture({ startup: true, config, fetch: async url =>
    url.pathname.endsWith("/config.json") ? new Response(rawConfig.replace("old", "new"))
      : Response.json(manifest),
  });
  f.seedSession(String(f.now() + 60_000));
  await f.api.init();
  assert.match(f.node("auth-error:.error-message").textContent, /verification failed/i);
  assert.equal(f.activeStorage.getItem(f.keys.DEK), null);
  assert.equal(f.workers.length, 0);
});

test("unreadable, malformed and incomplete integrity manifests never select the legacy fallback", async () => {
  const config = { encrypted: true };
  const { rawConfig } = publishedMetadata(config);
  for (const reply of [() => new Response(null, { status: 503 }), () => new Response("truncated"),
    () => Response.json({ version: 1, files: {} }), () => { throw Error("network unavailable"); }]) {
    const f = await authFixture({ startup: true, config, fetch: async url =>
      url.pathname.endsWith("/config.json") ? new Response(rawConfig) : reply(),
    });
    await assert.rejects(f.api.loadArchiveMetadata());
  }
});

test("plaintext database bytes must match the published digest before SQLite receives them", async () => {
  const original = Uint8Array.of(11, 22, 33);
  const config = { encrypted: false, payload: { path: "./payload/data.db", size_bytes: 3 } };
  const { rawConfig, manifest } = publishedMetadata(config, original);
  let altered = true, cacheMode;
  const f = await authFixture({ startup: true, config, fetch: async (url, options) => {
    if (url.pathname.endsWith("/config.json")) return new Response(rawConfig);
    if (url.pathname.endsWith("/integrity.json")) return Response.json(manifest);
    cacheMode = options?.cache;
    return new Response(altered ? Uint8Array.of(11, 22, 34) : original);
  } });
  await f.api.init();
  await assert.rejects(f.api.loadUnencryptedDatabase(), /SHA-256 mismatch/);
  assert.equal(f.imports.length, 0);
  altered = false;
  assert.equal(await f.api.loadUnencryptedDatabase(), true);
  assert.deepEqual(f.dbCalls, [["init", [...original]]]);
  assert.equal(cacheMode, "no-store");
});

test("a changed fingerprint blocks password and recovery until the displayed change is accepted", async () => {
  const config = { encrypted: true, export_id: "published" };
  const { rawConfig, manifest } = publishedMetadata(config);
  const current = createHash("sha256").update("config.json" + manifest.files["config.json"].sha256)
    .digest("hex").slice(0, 16);
  const f = await authFixture({ startup: true, config, fetch: async url =>
    url.pathname.endsWith("/config.json") ? new Response(rawConfig) : Response.json(manifest),
  });
  f.localStorage.setItem(f.api.getTofuKey(), "previous");
  f.seedSession(String(f.now() + 60_000));
  await f.api.init();
  await f.api.handleUnlockClick();
  f.api.unlockWithRecoveryText("fixture recovery", "unlocking");
  assert.equal(f.workers[0].messages.length, 0);
  assert.equal(f.activeStorage.getItem(f.keys.DEK), null);
  assert.equal(f.api.acceptNewFingerprint("unrelated"), false);
  assert.equal(f.api.acceptNewFingerprint(current), true);
  await f.api.handleUnlockClick();
  assert.equal(f.workers[0].messages[0].type, "UNLOCK_PASSWORD");
});

test("a stored session cannot restore on a first visit without a matching prior fingerprint", async () => {
  const config = { encrypted: true };
  const { rawConfig, manifest } = publishedMetadata(config);
  const f = await authFixture({ startup: true, config, fetch: async url =>
    url.pathname.endsWith("/config.json") ? new Response(rawConfig) : Response.json(manifest),
  });
  f.seedSession(String(f.now() + 60_000));
  await f.api.init();
  assert.equal(f.activeStorage.getItem(f.keys.DEK), null);
  assert.equal(f.workers[0].messages.length, 0);
  await f.api.handleUnlockClick();
  assert.equal(f.workers[0].messages[0].type, "UNLOCK_PASSWORD");
});

test("locking a plaintext archive aborts a stalled response and permits a fresh open immediately", async () => {
  const waiting = deferred(), firstRead = deferred(), never = deferred();
  const firstPart = Uint8Array.of(41, 42);
  let signal, reads = 0, cancels = 0, calls = 0;
  const f = await authFixture({
    config: { encrypted: false, payload: { size_bytes: 3 } },
    fetch: async (_url, options) => {
      if (calls++ > 0) return new Response(Uint8Array.of(1, 2, 3));
      signal = options.signal;
      return { status: 200, body: { getReader() { return {
        async read() {
          if (reads++ === 0) return { done: false, value: firstPart };
          firstRead.resolve();
          return waiting.promise;
        },
        cancel() { cancels++; return never.promise; },
        releaseLock() {},
      }; } } };
    },
  });
  const old = f.api.loadUnencryptedDatabase();
  await firstRead.promise;
  assert.deepEqual([...firstPart], [0, 0]);
  await f.api.lockArchive({ broadcast: true });
  assert.equal(signal.aborted, true);
  assert.equal(cancels, 1);
  assert.equal(await f.api.loadUnencryptedDatabase(), true);
  const late = Uint8Array.of(43);
  waiting.resolve({ done: false, value: late });
  assert.equal(await old, false);
  assert.deepEqual([...late], [0]);
  assert.deepEqual(f.dbCalls, [["close"], ["init", [1, 2, 3]]]);
  never.resolve();
});

test("viewer fingerprints match the publisher for UTF-8 paths independent of JSON order", async () => {
  const { api } = await authFixture();
  const record = digit => ({ sha256: digit.repeat(64), size: 1 });
  const manifest = { version: 1, files: {
    "\u{10000}.txt": record("2"), "z.txt": record("1"), "\uE000.txt": record("3"),
  } };
  // Shared known vector with the Rust bundle writer's test_compute_fingerprint.
  assert.equal(await api.ownerFingerprint(manifest), "c4ed6704631dc12c");
  manifest.generated_at = "later";
  assert.equal(await api.ownerFingerprint(manifest), "c4ed6704631dc12c");
});

test("an existing pin migrates only when the exact previously observed manifest matches", async () => {
  const config = { encrypted: true };
  const { rawConfig, manifest } = publishedMetadata(config);
  const oldPin = createHash("sha256").update(JSON.stringify(manifest)).digest("hex")
    .slice(0, 16).match(/../g).join(":");
  const f = await authFixture({ startup: true, config, fetch: async url =>
    url.pathname.endsWith("/config.json") ? new Response(rawConfig) : Response.json(manifest),
  });
  f.localStorage.setItem(f.api.getTofuKey(), oldPin);
  await f.api.init();
  const expected = await f.api.ownerFingerprint(manifest);
  assert.equal(f.node("fingerprint-value").textContent, expected);
  assert.equal(f.localStorage.getItem(f.api.getTofuKey()), expected);
  assert.match(f.node("fingerprint-help").title, /matches previous visit/);
});
