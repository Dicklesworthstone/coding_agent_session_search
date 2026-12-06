/**
 * The live search demos (the hero's and the query-language figure's): cass's engine, running in a Web Worker
 * (client/runtime.ts), answering every keystroke on the sample archive.
 *
 * The page arrives with the engine's first answer already in it (figures/live-prerender.ts). When the engine
 * starts it answers that same question again; the answer's markup has the same signature, so the list is
 * left exactly as it is and only the timing appears. What the reader types before the engine is ready is
 * kept: the list dims and the latest query runs as soon as the engine is up.
 */
import type { Mode, SearchReply } from "../../wasm/engine";
import { call, start, warmOn, warmWhenIdle, watch } from "../client/runtime";
import { $, $$, press } from "./lib";
import { fmtMs, hitsHtml, parseHtml, promptHtml, readoutHtml, signature } from "./live-data";

export default function mount(root: HTMLElement) {
  const box = root.matches("[data-live]") ? root : $("[data-live]", root);
  const input = $<HTMLInputElement>("input[type=search]", box);
  const list = $("[data-hits]", box);
  const read = $("[data-read]", box);
  const msText = $("[data-ms-text]", box);
  const status = $("[data-status]", box);
  const parse = box.querySelector<HTMLElement>("[data-parse]");
  // The engine badge sits in the box (hero) or in the figure's header (query language).
  const indexed = root.querySelector<HTMLElement>("[data-indexed]");
  const chips = $$<HTMLButtonElement>(".hs-try [data-q]", box);
  const modes = $$<HTMLButtonElement>("[data-seg=mode] button", box);
  const limit = Number(box.dataset.limit) || 5;
  const messages = Number(box.dataset.messages) || 0;
  let mode = box.dataset.mode as Mode;
  /** The signature of the list on screen: the build's answer to begin with. */
  let shown = box.dataset.sig ?? "";
  let live = false;
  let busy = false;
  let again = false;
  let announce = 0;

  const show = (html: string) => {
    const sig = signature(html);
    if (sig === shown) return;
    list.innerHTML = html;
    shown = sig;
  };
  const say = (text: string) => {
    clearTimeout(announce);
    // Once typing pauses: a screen reader should hear the count, not every keystroke's.
    announce = window.setTimeout(() => (status.textContent = text), 700);
  };
  function draw(r: SearchReply) {
    show(hitsHtml(r));
    read.innerHTML = readoutHtml(r);
    if (parse) parse.innerHTML = parseHtml(r);
    msText.innerHTML = `<b>${fmtMs(r.ms.total ?? 0)}</b> in your browser`;
    delete box.dataset.stale;
    say(`${r.hits.length} ${r.hits.length === 1 ? "result" : "results"}${r.mode === "lexical" ? "" : `, ${r.mode} search`}`);
  }

  /** Runs the box's query. One search at a time: keystrokes during one are folded into the next. */
  async function run() {
    for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.q === input.value));
    if (!input.value.trim()) {
      show(promptHtml(messages));
      read.innerHTML = "";
      if (parse) parse.innerHTML = "";
      delete box.dataset.stale;
      return;
    }
    if (!live) {
      // Kept, not lost: the engine runs the box's query once it is up. (If it could not start, the build's
      // answer stays as it is.)
      if (box.dataset.state !== "failed") box.dataset.stale = "";
      void start().catch(() => {});
      return;
    }
    if (busy) {
      again = true;
      return;
    }
    busy = true;
    const q = input.value;
    const m = mode;
    try {
      const r = await call("search", { q, mode: m, limit });
      if (q === input.value && m === mode) draw(r);
      else again = true;
    } catch (error) {
      console.warn("search failed", error);
    } finally {
      busy = false;
      if (again) {
        again = false;
        void run();
      }
    }
  }

  const setMode = (m: Mode) => {
    mode = m;
    box.dataset.mode = m;
    press(modes, modes.find((b) => b.dataset.v === m));
    void run();
  };

  $("[data-form]", box).addEventListener("submit", (e) => e.preventDefault());
  input.addEventListener("input", () => void run());
  for (const c of chips)
    c.addEventListener("click", () => {
      input.value = c.dataset.q!;
      void run();
    });
  for (const b of modes) b.addEventListener("click", () => setMode(b.dataset.v as Mode));
  // The empty-result hint offers another mode.
  list.addEventListener("click", (e) => {
    const b = (e.target as HTMLElement).closest<HTMLButtonElement>("[data-set-mode]");
    if (b) setMode(b.dataset.setMode as Mode);
  });
  // Escape closes the engine badge's details.
  root.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    const open = root.querySelector<HTMLDetailsElement>("details[open]");
    if (open) {
      open.open = false;
      open.querySelector("summary")?.focus();
    }
  });

  // ...and so does a click anywhere else.
  for (const d of $$<HTMLDetailsElement>("details.rust", root))
    d.addEventListener("toggle", () => {
      if (!d.open) return;
      const away = (e: PointerEvent) => {
        if (d.contains(e.target as Node)) return;
        d.open = false;
        removeEventListener("pointerdown", away);
      };
      addEventListener("pointerdown", away);
    });

  watch((state, booted) => {
    box.dataset.state = state;
    if (state === "loading") msText.textContent = "Starting cass…";
    if (state === "failed") {
      msText.textContent = "Needs a newer browser";
      delete box.dataset.stale;
    }
    if (state === "live" && !live) {
      live = true;
      if (indexed && booted) indexed.textContent = ` · indexed on this device in ${fmtMs(booted.ms.index)}`;
      // The build's answer, asked again: the list stays as it is, and the timing is the reader's own.
      void run();
    }
  });
  warmOn(box);
  warmWhenIdle();
}
