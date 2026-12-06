/** Actual viewer/controller code with a minimal event DOM and controlled source.
 * Run: node --experimental-vm-modules --test tests/pages_conversation_find_ui.mjs
 * Browser layout, the conversation renderer and sqlite-wasm are not mocked into
 * passing claims: they are outside this controller test. Backend SQL is exercised
 * separately by pages_conversation_find.mjs against real SQLite.
 */
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { DatabaseSync } from "node:sqlite";
import vm from "node:vm";

const sourceText = await readFile(new URL("../src/pages_assets/viewer.js", import.meta.url), "utf8");
const SPECIAL_WORKSPACE = '/work/a?x=1&title="<img src=x onerror=alert(1)>"/#100%';

class Events {
  listeners = new Map();
  addEventListener(type, fn, capture = false) {
    const entries = this.listeners.get(type) ?? [];
    if (!entries.some((e) => e.fn === fn && e.capture === capture)) entries.push({ fn, capture });
    this.listeners.set(type, entries);
  }
  removeEventListener(type, fn, capture = false) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((e) => e.fn !== fn || e.capture !== capture));
  }
  fire(type, props = {}) {
    const event = { target: this, defaultPrevented: false, stopped: false,
      preventDefault() { this.defaultPrevented = true; },
      stopPropagation() { this.stopped = true; }, ...props };
    for (const { fn } of this.listeners.get(type) ?? []) fn(event);
    return event;
  }
  dispatchEvent(event) { return this.fire(event.type, event); }
}

class Element extends Events {
  constructor(document, id = "") {
    super();
    this.document = document;
    this.id = id;
    this.value = "";
    this.textContent = "";
    this.attrs = new Map();
    this.dataset = {};
    this.children = [];
    this.style = {};
    this.scrollTop = 0;
    this.classes = new Set();
    this.classList = {
      add: (...names) => names.forEach((name) => this.classes.add(name)),
      remove: (...names) => names.forEach((name) => this.classes.delete(name)),
      contains: (name) => this.classes.has(name),
      toggle: (name, force = !this.classes.has(name)) => {
        if (force) this.classes.add(name); else this.classes.delete(name);
        return force;
      },
    };
  }
  set innerHTML(value) {
    this.html = value;
    this.children = [];
    // Establish IDs/classes only; there is deliberately no layout simulation.
    for (const match of value.matchAll(/<([a-z][\w-]*)\b([^>]*)>/gi)) {
      const id = match[0].match(/\bid="([^"]+)"/)?.[1] ?? "";
      const element = new Element(this.document, id);
      element.tagName = match[1];
      const classes = match[0].match(/class="([^"]*)"/)?.[1] ?? "";
      element.classList.add(...classes.split(/\s+/).filter(Boolean));
      for (const attr of match[0].matchAll(/data-([\w-]+)="([^"]*)"/g)) {
        element.dataset[attr[1].replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = attr[2];
      }
      if (id) this.document.nodes.set(id, element);
      this.appendChild(element);
    }
  }
  get innerHTML() { return this.html ?? this.textContent.replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;"); }
  setAttribute(name, value) { this.attrs.set(name, String(value)); }
  removeAttribute(name) { this.attrs.delete(name); }
  getAttribute(name) { return this.attrs.get(name) ?? null; }
  matches(selector) {
    return selector.startsWith(".") ? this.classList.contains(selector.slice(1))
      : selector.startsWith("#") && this.id === selector.slice(1);
  }
  querySelectorAll(selector) {
    return this.children.flatMap((child) => [
      ...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector),
    ]);
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; }
  get options() { return this.children.filter((child) => child.tagName === "option"); }
  focus() { this.document.activeElement = this; }
  select() { this.selected = true; }
  closest(selector) {
    return (selector === "[data-find-action]" && this.dataset.findAction) || this.matches(selector)
      ? this : this.parent?.closest(selector) ?? null;
  }
  appendChild(child) { child.parent = this; this.children.push(child); }
  remove() { if (this.parent) this.parent.children = this.parent.children.filter((child) => child !== this); }
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((a, b) => { resolve = a; reject = b; });
  return { promise, resolve, reject };
}

function openFixtureHandle(realRows, navigation, sqlReads) {
  const native = new DatabaseSync(":memory:");
  native.exec(`CREATE TABLE conversations (
    id INTEGER PRIMARY KEY, agent TEXT, workspace TEXT, title TEXT, source_path TEXT,
    started_at INTEGER, ended_at INTEGER, message_count INTEGER, metadata_json TEXT);
    CREATE TABLE messages (
      id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL, idx INTEGER, content TEXT, role TEXT);
    CREATE INDEX message_order ON messages(conversation_id, idx);
    CREATE VIRTUAL TABLE messages_fts USING fts5(content, tokenize = 'porter unicode61');
    CREATE VIRTUAL TABLE messages_code_fts USING fts5(content, tokenize = 'unicode61');`);
  const insert = native.prepare("INSERT INTO messages(id,conversation_id,idx,content) VALUES(?, ?, ?, ?)");
  for (const row of realRows ?? []) insert.run(row.id, row.conversation, row.idx, row.content);
  if (navigation) {
    const rows = [
      [1, "/project/one", "run selected answer", 3000],
      [2, "/project/one", "running related answer", 3000],
      [3, "/project/two", "run other project", 3000],
      [4, "/project/one", "run older answer", 1000],
      [5, SPECIAL_WORKSPACE, "run special workspace", 3000],
    ];
    for (const [id, workspace, content, started] of rows) {
      native.prepare("INSERT INTO conversations VALUES(?, 'codex', ?, ?, '/source', ?, ?, 1, '{}')")
        .run(id, workspace, `Conversation ${id}`, started, started);
      insert.run(id * 10, id, 0, content);
      for (const table of ["messages_fts", "messages_code_fts"]) {
        native.prepare(`INSERT INTO ${table}(rowid,content) VALUES(?, ?)`).run(id * 10, content);
      }
    }
    native.exec("PRAGMA query_only=ON");
  }
  return {
    prepare(sql) {
      const statement = native.prepare(sql);
      const log = { sql, params: [], rows: [] };
      sqlReads.push(log);
      let iterator, row;
      return {
        bind(params) { log.params = params; },
        step() {
          iterator ??= statement.iterate(...log.params);
          const next = iterator.next(); row = next.value;
          if (!next.done) log.rows.push({ ...row });
          return !next.done;
        },
        get(key) { return typeof key === "number" ? Object.values(row)[key] : { ...row }; },
        finalize() { iterator?.return(); },
      };
    },
    close() { native.close(); },
  };
}

async function fixture(realRows = null, navigation = false) {
  const document = { nodes: new Map(), activeElement: null,
    getElementById(id) { return this.nodes.get(id) ?? null; },
    createElement(tag = "div") { const element = new Element(this); element.tagName = tag; return element; },
  };
  for (const id of ["app-content", "root", "body"]) document.nodes.set(id, new Element(document, id));
  document.documentElement = document.nodes.get("root");
  document.body = document.nodes.get("body");
  const window = new Events();
  window.location = { hash: "#/", href: "https://example.invalid/archive/#/" };
  const replacedHistory = [];
  window.history = { replaceState(_state, _unused, href) {
    replacedHistory.push(href);
    window.location.href = href;
    window.location.hash = new URL(href).hash;
  } };
  let ready = true;
  let onNavigate;
  let throwNavigation = false;
  const pendingRoutes = [];
  const routes = [];
  const calls = [];
  const sources = [];
  const rendered = [];
  let currentConversation = null;
  let onBack;
  let now = 1_800_000_000_000;
  const logs = [];
  const stubRouter = {
    navigate(path, options) {
      if (throwNavigation) throw new Error("router failure");
      routes.push({ path, options });
      // Match production: hash changes synchronously, the route event follows.
      window.location.hash = `#${path}`;
      pendingRoutes.push(path);
    },
    goToConversation(id, messageId) { this.navigate(messageId ? `/c/${id}/m/${messageId}` : `/c/${id}`); },
    destroy() {},
  };
  const navigate = (view, conversationId = null, messageId = null) => {
    const path = view === "conversation" ? `/c/${conversationId}${messageId ? `/m/${messageId}` : ""}` : `/${view}`;
    window.location.hash = `#${path}`;
    onNavigate({ view, params: { conversationId, messageId, path }, query: {}, raw: path });
  };
  class Source {
    constructor(id) { this.id = id; this.disposed = false; sources.push(this); }
    findText(text, options) {
      const d = deferred();
      calls.push({ ...d, source: this, text, options });
      return d.promise;
    }
    dispose() { this.disposed = true; }
  }
  const noOp = () => {};
  const imports = {
    "./conversation.js": { cleanupConversationViewer: () => { currentConversation = null; },
      clearViewer: () => { currentConversation = null; }, getCurrentConversation: () => currentConversation,
      initConversationViewer: (_container, back) => { onBack = back; }, loadConversation: (id, message) => {
        currentConversation = { id };
        rendered.push({ id, message });
        document.getElementById("conversation-view").innerHTML = "<article>rendered message</article>";
        return Promise.resolve();
      } },
    "./database.js": { ConversationMessageSource: Source, closeDatabase: () => { ready = false; },
      getStatistics: () => ({ conversations: 2, messages: 1000, agents: [] }), isDatabaseReady: () => ready },
    "./router.js": { buildConversationPath: (id, m) => `/c/${id}${m ? `/m/${m}` : ""}`,
      buildSearchPath: () => "/search", createRouter: (options) => {
        onNavigate = options.onNavigate; navigate("search"); return stubRouter;
      }, getRouter: () => stubRouter,
      parseSearchParams: () => ({ query: "", agent: null, since: null, until: null, timePreset: null }) },
    "./search.js": { cleanupSearch: noOp, clearSearch: noOp, getSearchState: () => ({ query: "", filters: {} }),
      initSearch: noOp, setSearchRoute: async () => {} },
    "./settings.js": { cleanupSettings: noOp, initSettings: async () => {}, render: async () => {} },
    "./share.js": { copyConversationLink: async () => ({ success: true }), getConversationLink: (id, m) => `${id}/${m}`,
      isWebShareAvailable: () => false, shareConversation: async () => false },
    "./stats.js": { clearStatsCache: noOp, initStats: noOp, renderStatsDashboard: noOp },
    "./storage.js": { initStorage: async () => {}, StorageKeys: { THEME: "theme" } },
  };
  const context = vm.createContext({ document, window, AbortController, URL, URLSearchParams, setTimeout, clearTimeout,
    Date: class extends Date { static now() { return now; } },
    console: Object.fromEntries(["log", "debug", "warn", "error"].map((key) => [key, (...args) => logs.push(args)])),
    localStorage: { getItem: () => null }, CustomEvent: class { constructor(type, options) { this.type = type; this.detail = options.detail; } },
  });
  const sqlReads = [];
  const realModules = new Map();
  let reopenDatabase = () => {};
  if (realRows || navigation) {
    const databaseText = await readFile(new URL("../src/pages_assets/database.js", import.meta.url), "utf8");
    const dbModule = new vm.SourceTextModule(databaseText + `
      export function installFixture(handle) { db = handle; isInitialized = true; lifecycleGeneration++; }
    `, { context });
    await dbModule.link(() => { throw new Error("unexpected database import"); });
    await dbModule.evaluate();
    reopenDatabase = () => dbModule.namespace.installFixture(openFixtureHandle(realRows, navigation, sqlReads));
    reopenDatabase();
    for (const name of ["ConversationMessageSource", "closeDatabase", "isDatabaseReady"]) {
      imports["./database.js"][name] = dbModule.namespace[name];
    }
    if (navigation) realModules.set("./database.js", dbModule);
  }
  if (navigation) {
    for (const path of ["router.js", "virtual-list.js", "search.js"]) {
      const text = await readFile(new URL(`../src/pages_assets/${path}`, import.meta.url), "utf8");
      const real = new vm.SourceTextModule(text, { context });
      await real.link((specifier) => {
        const dependency = realModules.get(specifier);
        assert(dependency, `unexpected ${path} import ${specifier}`);
        return dependency;
      });
      await real.evaluate();
      realModules.set(`./${path}`, real);
    }
  }
  const module = new vm.SourceTextModule(sourceText + `
    export const findTest = { runTranscriptFind, openTranscriptFind, closeTranscriptFind, handleSessionReset };
  `, { context });
  await module.link(async (specifier) => {
    if (realModules.has(specifier)) return realModules.get(specifier);
    const values = imports[specifier];
    assert(values, `unexpected dependency ${specifier}`);
    return new vm.SyntheticModule(Object.keys(values), function () {
      for (const [key, value] of Object.entries(values)) this.setExport(key, value);
    }, { context });
  });
  await module.evaluate();
  const api = module.namespace;
  api.init();
  await Promise.resolve();
  if (navigation) await new Promise((resolve) => setTimeout(resolve, 0));
  const node = (id) => document.getElementById(`transcript-find${id ? `-${id}` : ""}`);
  return { api, window, document, calls, sources, routes, rendered, logs, navigate, node, sqlReads, replacedHistory,
    search: realModules.get("./search.js")?.namespace,
    route(path) { window.location.hash = `#${path}`; window.fire("hashchange"); },
    backToSearch() { onBack(); window.fire("hashchange"); },
    flushNavigation() { window.fire("hashchange"); },
    setNow(value) { now = value; },
    input(text) { node("input").value = text; node("input").fire("input"); },
    click(action) { const button = new Element(document); button.dataset.findAction = action;
      return node("").fire("click", { target: button }); },
    key(key, options = {}) { return window.fire("keydown", { key, target: document.activeElement,
      ctrlKey: false, metaKey: false, shiftKey: false, altKey: false, isComposing: false, ...options }); },
    flushRoute() {
      const path = pendingRoutes.shift();
      if (!path) return;
      const [_, __, id, ___, messageId] = path.split("/");
      navigate("conversation", Number(id), messageId ? Number(messageId) : null);
    },
    breakNavigation() { throwNavigation = true; },
    pendingConversation() { currentConversation = null; },
    unlock() { reopenDatabase(); ready = true; window.fire("cass:db-ready"); api.init(); },
    close() { api.cleanup(); },
  };
}

const found = (messageId = 812, index = 900, wrapped = false) => ({ messageId, index, total: 1000, checked: 128, wrapped });
const settle = async () => { await Promise.resolve(); await Promise.resolve(); };

test("settings lock still revokes the session when the browser rejects a history rewrite", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("private");
    const request = f.api.findTest.runTranscriptFind(1);
    const pending = Promise.resolve();
    const events = [];
    f.window.addEventListener("cass:lock", event => events.push(event.detail));
    f.window.history.replaceState = () => { throw new Error("history unavailable"); };
    f.api.findTest.handleSessionReset("clear-all", pending);
    assert.equal(events.length, 1);
    assert.equal(events[0].storageCleanup, pending);
    assert.equal(f.api.getState().initialized, false);
    assert(f.calls[0].options.signal.aborted);
    assert(f.sources[0].disposed);
    f.calls[0].resolve(found());
    await request;
    assert.equal(f.routes.length, 0);
  } finally { f.close(); }
});

test("find bar is mounted on real viewer initialization and keyboard-scoped to conversations", async () => {
  const f = await fixture();
  try {
    assert(f.node("").classList.contains("hidden"));
    assert.equal(f.key("f", { ctrlKey: true }).defaultPrevented, false);
    f.navigate("conversation", 7);
    assert(!f.node("").classList.contains("hidden"));
    assert(f.node("form").classList.contains("hidden"));
    const open = f.key("f", { metaKey: true });
    assert(open.defaultPrevented && open.stopped);
    assert.equal(f.document.activeElement, f.node("input"));
    assert.equal(f.node("open").getAttribute("aria-expanded"), "true");
    assert.match(f.node("status").textContent, /case-sensitive/);
    assert.equal(f.sources.length, 0, "opening controls must not read the archive");
    for (const options of [{ ctrlKey: true, shiftKey: true }, { ctrlKey: true, altKey: true },
      { ctrlKey: true, isComposing: true }, { ctrlKey: true, defaultPrevented: true }]) {
      const e = f.key("f", options);
      assert.equal(e.stopped, false);
    }
  } finally { f.close(); }
});

test("buttons and submit navigate matched message IDs and retain focus/query across rerender", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7);
    f.click("open");
    const input = f.node("input");
    f.input("private exact text");
    assert(f.node("form").fire("submit").defaultPrevented);
    assert.equal(f.calls[0].options.afterMessageId, null);
    f.calls[0].options.onProgress({ checked: 128, total: 1000 });
    assert.match(f.node("status").textContent, /128 of 1000/);
    f.calls[0].resolve(found());
    await settle();
    assert.deepEqual(f.routes.map((r) => r.path), ["/c/7/m/812"]);
    assert.equal(f.routes[0].options.replace, true);
    f.flushRoute();
    assert.deepEqual(f.rendered.at(-1), { id: 7, message: 812 });
    assert.equal(f.node("input"), input);
    assert.equal(input.value, "private exact text");
    assert.equal(f.document.activeElement, input);
    assert.match(f.node("status").textContent, /Found message 901 of 1000/);
    assert.equal(f.api.getCurrentShareLink(), "7/812");
    assert.equal(f.node("form").getAttribute("aria-busy"), "false");
    f.click("previous");
    assert.equal(f.calls[1].options.direction, -1);
    assert.equal(f.calls[1].options.afterMessageId, 812);
    f.calls[1].resolve(found(16, 3, true));
    await settle();
    assert.match(f.node("status").textContent, /message 4 of 1000 \(wrapped\)/);
    assert(!JSON.stringify(f.routes).includes("private exact text"));
    assert(!JSON.stringify(f.logs).includes("private exact text"));
  } finally { f.close(); }
});

test("a sole match scrolls again even when no hash-change event would occur", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7, 812);
    f.click("open"); f.input("sole");
    const operation = f.api.findTest.runTranscriptFind(1);
    f.calls[0].resolve(found()); await operation;
    assert.equal(f.routes.length, 0);
    assert.equal(f.rendered.length, 2);
    assert.deepEqual(f.rendered.at(-1), { id: 7, message: 812 });
  } finally { f.close(); }
});

test("Enter, Shift+Enter and F3 dispatch once and Escape cancels without navigating back", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("text");
    assert(f.key("Enter").defaultPrevented);
    assert.equal(f.calls.length, 1);
    assert.equal(f.calls[0].options.direction, 1);
    assert(f.key("Enter", { shiftKey: true }).defaultPrevented);
    assert(f.calls[0].options.signal.aborted);
    assert.equal(f.calls[1].options.direction, -1);
    f.key("F3"); assert.equal(f.calls[2].options.direction, 1);
    f.key("F3", { shiftKey: true }); assert.equal(f.calls[3].options.direction, -1);
    const close = f.key("Escape");
    assert(close.defaultPrevented && close.stopped);
    assert.equal(f.api.getState().view, "conversation");
    assert.equal(f.node("input").value, "");
    assert(f.node("form").classList.contains("hidden"));
    assert(f.calls.every((call) => call.options.signal.aborted));
    for (const call of f.calls) call.resolve(found());
    await settle(); assert.equal(f.routes.length, 0);
    assert.equal(f.document.activeElement, f.node("open"));
    assert.equal(f.key("Escape").defaultPrevented, false);
  } finally { f.close(); }
});

test("changed input suppresses stale progress, success and rejection from an earlier request", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("old query");
    const first = f.api.findTest.runTranscriptFind(1);
    f.input("new query");
    assert(f.calls[0].options.signal.aborted);
    f.calls[0].options.onProgress({ checked: 999, total: 1000 });
    assert.doesNotMatch(f.node("status").textContent, /999/);
    const next = f.api.findTest.runTranscriptFind(1);
    assert.equal(f.calls[1].options.afterMessageId, null);
    f.calls[0].resolve(found(1, 0)); await first;
    assert.equal(f.routes.length, 0);
    assert.equal(f.node("form").getAttribute("aria-busy"), "true");
    f.calls[1].resolve(found(2, 1)); await next;
    assert.deepEqual(f.routes.map((r) => r.path), ["/c/7/m/2"]);
    f.flushRoute();
    const stale = f.api.findTest.runTranscriptFind(1);
    f.input("third query");
    f.calls[2].reject(new Error("private old query failure")); await stale;
    assert.match(f.node("status").textContent, /case-sensitive/);
    assert(!JSON.stringify(f.logs).includes("private old query failure"));
  } finally { f.close(); }
});

test("leaving the conversation clears private state and aborts pending work for every route", async () => {
  for (const route of ["search", "settings", "stats", "not-found"]) {
    const f = await fixture();
    try {
      f.navigate("conversation", 7); f.click("open"); f.input("private");
      const operation = f.api.findTest.runTranscriptFind(1);
      f.navigate(route);
      assert(f.calls[0].options.signal.aborted);
      assert(f.sources[0].disposed);
      assert.equal(f.node("input").value, "");
      assert(f.node("").classList.contains("hidden"));
      f.calls[0].resolve(found()); await operation;
      assert.equal(f.routes.length, 0);
      assert.equal(f.key("F3").defaultPrevented, false);
    } finally { f.close(); }
  }
});

test("changing conversation cannot reuse an old source, needle or anchor", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("private");
    const old = f.api.findTest.runTranscriptFind(1);
    f.navigate("conversation", 8, 20);
    assert(f.sources[0].disposed);
    assert.equal(f.node("input").value, "");
    f.calls[0].resolve(found()); await old;
    assert.equal(f.routes.length, 0);
    f.click("open"); f.input("other");
    const fresh = f.api.findTest.runTranscriptFind(-1);
    assert.equal(f.sources[1].id, 8);
    assert.equal(f.calls[1].options.afterMessageId, null);
    f.calls[1].resolve(found(22, 21)); await fresh;
    assert.equal(f.routes.at(-1).path, "/c/8/m/22");
  } finally { f.close(); }
});

test("a hash change not yet delivered to the router suppresses late completion", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("private");
    const operation = f.api.findTest.runTranscriptFind(1);
    f.window.location.hash = "#/settings";
    f.calls[0].resolve(found()); await operation;
    assert.equal(f.routes.length, 0);
    assert.equal(f.node("form").getAttribute("aria-busy"), "false");
  } finally { f.close(); }
});

test("same-conversation navigation cancels a request without losing the find controls", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("text");
    const operation = f.api.findTest.runTranscriptFind(1);
    f.navigate("conversation", 7, 6);
    assert(f.calls[0].options.signal.aborted);
    f.calls[0].resolve(found()); await operation;
    assert.match(f.node("status").textContent, /cancelled by navigation/);
    assert.equal(f.node("input").value, "text");
    const again = f.api.findTest.runTranscriptFind(1);
    assert.equal(f.calls[1].options.afterMessageId, 6);
    f.calls[1].resolve(found()); await again;
  } finally { f.close(); }
});

test("lock and cleanup clear controls, remove listeners, and fence late results across reinitialization", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("private");
    const oldInput = f.node("input"), oldForm = f.node("form");
    const operation = f.api.findTest.runTranscriptFind(1);
    f.window.fire("cass:lock", { detail: { source: "auth" } });
    assert(f.calls[0].options.signal.aborted);
    assert(f.sources[0].disposed);
    assert.equal(oldInput.value, "");
    assert.equal(oldForm.listeners.get("submit").length, 0);
    assert.equal(f.window.listeners.get("keydown").length, 0);
    f.unlock();
    f.navigate("conversation", 7); f.click("open"); f.input("new owner");
    const newer = f.api.findTest.runTranscriptFind(1);
    f.calls[0].resolve(found()); await operation;
    assert.equal(f.routes.length, 0);
    f.calls[1].resolve(found(25, 24)); await newer;
    assert.equal(f.routes.at(-1).path, "/c/7/m/25");
    assert.equal(f.window.listeners.get("keydown").length, 1);
  } finally { f.close(); }
});

test("no match, invalid input, backend failure and navigation failure stay distinguishable", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open");
    await f.api.findTest.runTranscriptFind(1);
    assert.equal(f.calls.length, 0);
    assert.match(f.node("status").textContent, /Enter text/);
    f.input("nothing");
    const empty = f.api.findTest.runTranscriptFind(1);
    f.calls[0].resolve({ messageId: null, index: -1, total: 1000 }); await empty;
    assert.match(f.node("status").textContent, /No matching messages.*all 1000/);
    const error = f.api.findTest.runTranscriptFind(1);
    f.calls[1].reject(new Error("private database detail")); await error;
    assert.match(f.node("status").textContent, /Could not search/);
    assert.doesNotMatch(f.node("status").textContent, /No matching/);
    assert(f.sources[0].disposed);
    assert(!JSON.stringify(f.logs).includes("private database detail"));
    const retry = f.api.findTest.runTranscriptFind(1);
    assert.equal(f.sources.length, 2);
    f.breakNavigation();
    f.calls[2].resolve(found()); await retry;
    assert.match(f.node("status").textContent, /navigation failed/);
    assert.equal(f.node("form").getAttribute("aria-busy"), "false");
  } finally { f.close(); }
});

test("close button erases the query and releases the source; reopening starts a fresh find", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("  literal whitespace  ");
    const operation = f.api.findTest.runTranscriptFind(1);
    assert.equal(f.calls[0].text, "  literal whitespace  ");
    f.click("close");
    f.calls[0].resolve(found()); await operation;
    assert(f.sources[0].disposed);
    assert.equal(f.node("input").value, "");
    assert.equal(f.node("open").getAttribute("aria-expanded"), "false");
    f.key("F3");
    assert.equal(f.calls.length, 1, "F3 with empty query should focus, not scan");
    assert.equal(f.document.activeElement, f.node("input"));
  } finally { f.close(); }
});


test("viewer and real database backend find offscreen literal text and select only the matching conversation", async () => {
  const needle = "private exact %_ ' 東京";
  const rows = Array.from({ length: 500 }, (_, i) => ({
    id: 10000 - i, conversation: 7, idx: i * 2, content: i === 402 ? needle : "ordinary message",
  }));
  rows.push({ id: 1, conversation: 8, idx: 0, content: needle });
  const f = await fixture(rows);
  try {
    f.navigate("conversation", 7); f.click("open"); f.input(needle);
    await f.api.findTest.runTranscriptFind(1);
    assert.equal(f.routes.length, 1);
    assert.equal(f.routes[0].path, "/c/7/m/9598");
    f.flushRoute();
    assert.deepEqual(f.rendered.at(-1), { id: 7, message: 9598 });
    assert.match(f.node("status").textContent, /Found message 403 of 500/);
    await f.api.findTest.runTranscriptFind(-1);
    assert.match(f.node("status").textContent, /message 403 of 500 \(wrapped\)/);
    assert.equal(f.rendered.length, 3, "sole match must be reselected without another hash event");
    const scans = f.sqlReads.filter((q) => q.sql.includes("AS matched"));
    assert(scans.length > 3);
    assert(scans.every((q) => q.rows.length <= 128 && q.rows.every((r) => !Object.hasOwn(r, "content"))));
    assert(!JSON.stringify(f.routes).includes(needle));
  } finally { f.close(); }
});


test("loading or missing conversation metadata is not mistaken for a successfully empty transcript", async () => {
  const f = await fixture();
  try {
    f.navigate("conversation", 7); f.click("open"); f.input("text");
    f.pendingConversation();
    await f.api.findTest.runTranscriptFind(1);
    assert.equal(f.sources.length, 0);
    assert.match(f.node("status").textContent, /loading or unavailable/);
    assert.doesNotMatch(f.node("status").textContent, /No matching messages/);
    assert.equal(f.node("form").getAttribute("aria-busy"), "false");
  } finally { f.close(); }
});

// These navigation cases run the real viewer, router, search controller and
// database SQL together. Only peripheral panels, transcript rendering and the
// DOM event surface are controlled; SQLite/FTS5 executes each actual query.
async function navigationSettled() {
  await new Promise((resolve) => setTimeout(resolve, 0));
  await Promise.resolve();
}

function displayedConversations(f) {
  return [...f.document.getElementById("results-list").innerHTML.matchAll(/data-conversation-id="(\d+)"/g)]
    .map((match) => Number(match[1]));
}

function chooseSearchMode(f, mode) {
  const button = f.document.getElementById("search-view").querySelectorAll(".search-mode-btn")
    .find((candidate) => candidate.dataset.mode === mode);
  assert(button, `missing rendered ${mode} mode button`);
  f.document.getElementById("search-mode-toggle").fire("click", { target: button });
}

test("viewer applies workspace-only deep links and intersects workspace with full-text queries", async () => {
  const f = await fixture(null, true);
  try {
    f.route("/search?workspace=%2Fproject%2Fone");
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), [2, 1, 4]);
    assert.equal(f.search.getSearchState().filters.workspace, "/project/one");
    assert.equal(f.api.getState().searchFilters.workspace, "/project/one");
    f.route("/search?q=selected&workspace=%2Fproject%2Fone");
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), [1]);
    f.route("/search?q=selected&workspace=%2Fproject%2Ftwo");
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), []);
    assert.equal(f.search.getSearchState().resultCount, 0);
  } finally { f.close(); }
});

test("unknown or hostile workspace routes stay exact and cannot widen or become markup", async () => {
  const f = await fixture(null, true);
  try {
    for (const workspace of ["/absent", "' OR 1=1 --", SPECIAL_WORKSPACE]) {
      f.route(`/search?workspace=${encodeURIComponent(workspace)}`);
      await navigationSettled();
      assert.deepEqual(displayedConversations(f), workspace === SPECIAL_WORKSPACE ? [5] : []);
      const query = f.sqlReads.at(-1);
      assert(query.params.includes(workspace));
      assert(!query.sql.includes(workspace));
      const control = f.document.getElementById("workspace-filter");
      assert.equal(control.value, workspace);
      const option = control.options.find((option) => option.value === workspace);
      assert.equal(option.textContent, workspace);
      assert(!option.innerHTML.includes("<img"));
    }
  } finally { f.close(); }
});

test("opening a result clears plaintext results but Back restores the executed query, filters and mode", async () => {
  const f = await fixture(null, true);
  try {
    // Change the controls without updating the initial #/ URL, as real typing
    // and filter events do. Code mode excludes the stemmed 'running' sibling.
    await f.search.setSearchRoute({ query: "run", workspace: "/project/one", agent: "codex",
      since: 2000, until: 4000, searchMode: "code" });
    assert.deepEqual(displayedConversations(f), [1]);
    const card = f.document.getElementById("results-list").querySelector(".result-card");
    f.document.getElementById("results-list").fire("click", { target: card });
    f.flushNavigation();
    assert.equal(f.api.getState().view, "conversation");
    assert.equal(f.search.getSearchState().query, "");
    assert.equal(f.search.getSearchState().resultCount, 0);
    assert.equal(f.document.getElementById("results-list").innerHTML, "");
    assert(!JSON.stringify(f.api.getState()).includes("selected answer"));

    const saved = new URL(f.replacedHistory.at(-1));
    const params = new URLSearchParams(saved.hash.split("?")[1]);
    assert.equal(params.get("q"), "run");
    assert.equal(params.get("workspace"), "/project/one");
    assert.equal(params.get("mode"), "code");
    assert.equal(params.get("since"), "2000");
    assert.equal(params.get("until"), "4000");

    f.backToSearch();
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), [1]);
    assert.equal(f.search.getSearchState().searchMode, "code");
    assert.equal(f.search.getSearchState().filters.agent, "codex");
    // Browser Back follows the replaced search entry through the same router.
    f.api.navigateToConversation(1, 10);
    f.flushNavigation();
    f.route(saved.hash.slice(1));
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), [1]);
  } finally { f.close(); }
});

test("relative search windows retain exact bounds on return and database refresh", async () => {
  const f = await fixture(null, true);
  try {
    f.route("/search?workspace=%2Fproject%2Fone&time=week&mode=code");
    await navigationSettled();
    const original = f.search.getSearchState().filters;
    assert.equal(original.until - original.since, 7 * 24 * 60 * 60 * 1000);
    f.api.navigateToConversation(1, 10);
    f.flushNavigation();
    f.setNow(original.until + 2 * 24 * 60 * 60 * 1000);
    f.backToSearch();
    await navigationSettled();
    assert.equal(f.search.getSearchState().filters.since, original.since);
    assert.equal(f.search.getSearchState().filters.until, original.until);
    assert.equal(f.search.getSearchState().filters.workspace, "/project/one");

    // A normal reopen/ready refresh must use live controls, not the original
    // URL or the last route's stale metadata.
    await f.search.setSearchRoute({ query: "run", workspace: "/project/two", searchMode: "code",
      since: 2000, until: 4000 });
    f.api.init();
    await navigationSettled();
    assert.deepEqual(displayedConversations(f), [3]);
    const restored = f.search.getSearchState();
    assert.equal(restored.filters.workspace, "/project/two");
    assert.equal(restored.filters.since, 2000);
    assert.equal(restored.filters.until, 4000);
    assert.equal(restored.searchMode, "code");
  } finally { f.close(); }
});

test("invalid modes and date ranges remain refused through navigation and refresh", async () => {
  const f = await fixture(null, true);
  try {
    for (const invalid of ["mode=wrong", "since=bad", "time=custom"]) {
      f.route(`/search?q=run&workspace=%2Fproject%2Fone&${invalid}`);
      await navigationSettled();
      assert.equal(f.search.getSearchState().resultCount, 0);
      assert(f.search.getSearchState().filterError || f.search.getSearchState().modeError);
      f.api.navigateToConversation(1, 10);
      f.flushNavigation();
      f.backToSearch();
      await navigationSettled();
      assert.equal(f.search.getSearchState().resultCount, 0);
      assert(f.search.getSearchState().filterError || f.search.getSearchState().modeError);
      f.api.init();
      await navigationSettled();
      assert.equal(f.search.getSearchState().resultCount, 0);
      assert(f.search.getSearchState().filterError || f.search.getSearchState().modeError);
    }
  } finally { f.close(); }
});

test("selecting a valid mode recovers a rejected mode without losing routed bounds or filters", async () => {
  const f = await fixture(null, true);
  try {
    f.route("/search?q=run&workspace=%2Fproject%2Fone&agent=codex&mode=wrong&since=2000&until=4000");
    await navigationSettled();
    let state = f.search.getSearchState();
    assert(state.modeError);
    assert.equal(state.filterError, null);
    assert.equal(state.resultCount, 0);
    assert.equal(state.filters.since, 2000);
    assert.equal(state.filters.until, 4000);

    chooseSearchMode(f, "code");
    await navigationSettled();
    state = f.search.getSearchState();
    assert.equal(state.modeError, null);
    assert.equal(state.filterError, null);
    assert.equal(state.query, "run");
    assert.equal(state.filters.workspace, "/project/one");
    assert.equal(state.filters.agent, "codex");
    assert.equal(state.filters.since, 2000);
    assert.equal(state.filters.until, 4000);
    assert.deepEqual(displayedConversations(f), [1]);

    f.api.navigateToConversation(1, 10);
    f.flushNavigation();
    f.backToSearch();
    await navigationSettled();
    assert.equal(f.search.getSearchState().searchMode, "code");
    assert.deepEqual(displayedConversations(f), [1]);
    chooseSearchMode(f, "prose");
    await navigationSettled();
    assert.deepEqual(displayedConversations(f).sort(), [1, 2]);
  } finally { f.close(); }
});

test("mode and date corrections cannot clear each other's unresolved route errors", async () => {
  const f = await fixture(null, true);
  try {
    for (const badDate of ["since=bad&until=4000", "time=custom"]) {
      for (const firstCorrection of ["mode", "date"]) {
        f.route(`/search?q=run&workspace=%2Fproject%2Fone&agent=codex&mode=wrong&${badDate}`);
        await navigationSettled();
        assert(f.search.getSearchState().modeError);
        assert(f.search.getSearchState().filterError);
        if (firstCorrection === "mode") {
          chooseSearchMode(f, "code");
        } else {
          const time = f.document.getElementById("time-filter");
          time.value = "";
          time.fire("change");
        }
        await navigationSettled();
        let state = f.search.getSearchState();
        assert.equal(state.resultCount, 0);
        assert.equal(Boolean(state.modeError), firstCorrection === "date");
        assert.equal(Boolean(state.filterError), firstCorrection === "mode");

        // Both the correction and the still-invalid raw input must survive
        // leaving search. Neither navigation nor refresh may clear the error.
        f.api.navigateToConversation(1, 10);
        f.flushNavigation();
        f.backToSearch();
        await navigationSettled();
        f.api.init();
        await navigationSettled();
        state = f.search.getSearchState();
        assert.equal(state.resultCount, 0);
        assert.equal(state.searchMode, firstCorrection === "mode" ? "code" : "wrong");
        assert.equal(Boolean(state.modeError), firstCorrection === "date");
        assert.equal(Boolean(state.filterError), firstCorrection === "mode");
        if (firstCorrection === "mode") {
          const params = new URLSearchParams(f.window.location.hash.split("?")[1]);
          const original = new URLSearchParams(badDate);
          for (const [key, value] of original) assert.equal(params.get(key), value);
          const time = f.document.getElementById("time-filter");
          time.value = "";
          time.fire("change");
        } else {
          chooseSearchMode(f, "code");
        }
        await navigationSettled();
        state = f.search.getSearchState();
        assert.equal(state.modeError, null);
        assert.equal(state.filterError, null);
        assert.equal(state.query, "run");
        assert.equal(state.filters.workspace, "/project/one");
        assert.equal(state.filters.agent, "codex");
        assert.deepEqual(displayedConversations(f).sort(), [1, 4]);
      }
    }
  } finally { f.close(); }
});

for (const action of ["lock", "cleanup"]) {
  test(`${action} clears remembered search parameters as well as pending plaintext results`, async () => {
    const f = await fixture(null, true);
    try {
      await f.search.setSearchRoute({ query: "private needle", workspace: SPECIAL_WORKSPACE,
        agent: "codex", searchMode: "code", since: 0, until: 4000 });
      f.api.navigateToConversation(1, 10);
      f.flushNavigation();
      const workspaces = f.document.getElementById("workspace-filter");
      const agents = f.document.getElementById("agent-filter");
      const root = f.document.getElementById("app-content");
      assert.ok(workspaces.options.some(option => option.value === SPECIAL_WORKSPACE));
      if (action === "lock") f.window.fire("cass:lock", { detail: {} });
      else f.api.cleanup();
      const state = f.api.getState();
      assert.equal(state.initialized, false);
      assert.equal(state.searchQuery, "");
      assert.equal(state.searchMode, "auto");
      assert(Object.values(state.searchFilters).every((value) => value === null));
      assert.equal(f.search.getSearchState().query, "");
      assert.equal(f.search.getSearchState().resultCount, 0);
      assert.equal(workspaces.options.length, 0);
      assert.equal(agents.options.length, 0);
      assert.equal(root.innerHTML, "");
      if (action === "lock") assert.equal(f.window.location.hash, "#/");
      f.unlock();
      await navigationSettled();
      assert.ok(f.api.getState().initialized);
      assert.ok(f.document.getElementById("workspace-filter").options.some(
        option => option.value === SPECIAL_WORKSPACE,
      ));
    } finally { f.close(); }
  });
}
