/**
 * The search-modes figure: one query, run by cass's engine in a Web Worker (client/runtime.ts) in hybrid mode,
 * drawn as both legs and their fusion (figures/fusion-view.ts). Typing reruns the search; the K slider reruns
 * the fusion with that K, in the engine.
 *
 * The page arrives with the engine's answer for the first state already drawn (figures/live-prerender.ts).
 * When the engine starts it answers that state again; equal markup leaves the figure exactly as it is.
 */
import type { SearchReply } from "../../wasm/engine";
import { call, start, warmOn, warmWhenIdle, watch } from "../client/runtime";
import { $, $$, calm, onRange, press } from "./lib";
import { fmtMs } from "./live-data";
import { fusionHtml, fusionReadout, fusionRequest, fusionSay, signature } from "./fusion-view";

export default function mount(root: HTMLElement) {
  const box = $("[data-fx]", root);
  const grid = $("[data-fx-grid]", box);
  const input = $<HTMLInputElement>("input[type=search]", box);
  const read = $("[data-fx-read]", box);
  const msText = $("[data-ms-text]", box);
  const status = $("[data-status]", box);
  const chips = $$<HTMLButtonElement>("[data-q]", box);
  const shows = $$<HTMLButtonElement>("[data-seg=show] button", box);
  let k = Number(box.dataset.k) || 60;
  let shown = box.dataset.sig ?? "";
  let shownQ = input.value;
  let live = false;
  let busy = false;
  let again = false;
  let announce = 0;

  /** Slides fused rows and their wires from where they were, when only K changed. */
  function animate(before: { rows: Map<string, number>; paths: Map<string, string> }) {
    if (calm()) return;
    for (const li of $$<HTMLElement>("[data-fused] > li[data-key]", grid)) {
      const was = before.rows.get(li.dataset.key!);
      if (was === undefined) continue;
      const dy = was - li.getBoundingClientRect().top;
      if (dy) li.animate([{ transform: `translateY(${dy}px)` }, { transform: "none" }], { duration: 320, easing: "cubic-bezier(.2,.8,.2,1)" });
    }
    for (const p of $$<SVGPathElement>("path[data-key]", grid)) {
      const was = before.paths.get(`${p.getAttribute("class")}|${p.dataset.key}`);
      const now = p.getAttribute("d");
      // `d` animates as a CSS property where the browser supports it; elsewhere the wire simply moves.
      if (was && now && was !== now)
        try {
          p.animate([{ d: `path("${was}")` }, { d: `path("${now}")` }], { duration: 320, easing: "cubic-bezier(.2,.8,.2,1)" });
        } catch {}
    }
  }

  function draw(r: SearchReply, slide: boolean) {
    const html = fusionHtml(r);
    const sig = signature(html);
    if (sig !== shown) {
      const before = { rows: new Map<string, number>(), paths: new Map<string, string>() };
      if (slide) {
        for (const li of $$<HTMLElement>("[data-fused] > li[data-key]", grid)) before.rows.set(li.dataset.key!, li.getBoundingClientRect().top);
        for (const p of $$<SVGPathElement>("path[data-key]", grid)) before.paths.set(`${p.getAttribute("class")}|${p.dataset.key}`, p.getAttribute("d") ?? "");
      }
      grid.innerHTML = html;
      shown = sig;
      // Keep lit the hit the pointer is on.
      if (grid.dataset.hl) for (const el of $$(`[data-key="${grid.dataset.hl}"]`, grid)) el.classList.add("hl");
      if (slide) animate(before);
      read.innerHTML = fusionReadout(r);
    }
    msText.innerHTML = `<b>${fmtMs(r.ms.total ?? 0)}</b> in your browser`;
    delete box.dataset.stale;
    clearTimeout(announce);
    announce = window.setTimeout(() => (status.textContent = fusionSay(r)), 700);
  }

  /** One search at a time: changes made during one are folded into the next. */
  async function run() {
    for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.q === input.value));
    const q = input.value;
    if (!q.trim()) return;
    if (!live) {
      if (box.dataset.state !== "failed") box.dataset.stale = "";
      void start().catch(() => {});
      return;
    }
    if (busy) {
      again = true;
      return;
    }
    busy = true;
    const at = k;
    try {
      const r = await call("search", fusionRequest(q, at));
      if (q === input.value && at === k) {
        draw(r, q === shownQ);
        shownQ = q;
      } else again = true;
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

  $("[data-form]", box).addEventListener("submit", (e) => e.preventDefault());
  input.addEventListener("input", () => void run());
  for (const c of chips)
    c.addEventListener("click", () => {
      input.value = c.dataset.q!;
      void run();
    });
  onRange(box, "k", (v) => {
    k = v;
    box.dataset.k = String(v);
    void run();
    return v === 60 ? "60 · cass" : String(v);
  });
  // Pointing at a hit lights it in every list it is in, and the wires between.
  const light = (key: string | undefined) => {
    if (key === grid.dataset.hl) return;
    for (const el of $$(".hl", grid)) el.classList.remove("hl");
    if (key === undefined) delete grid.dataset.hl;
    else {
      grid.dataset.hl = key;
      for (const el of $$(`[data-key="${key}"]`, grid)) el.classList.add("hl");
    }
  };
  grid.addEventListener("pointerover", (e) => light((e.target as Element).closest<HTMLElement>("li[data-key]")?.dataset.key));
  grid.addEventListener("pointerleave", () => light(undefined));
  // On a phone the columns take turns.
  for (const b of shows)
    b.addEventListener("click", () => {
      press(shows, b);
      grid.dataset.show = b.dataset.v!;
    });

  watch((state) => {
    box.dataset.state = state;
    if (state === "loading") msText.textContent = "Starting cass…";
    if (state === "failed") {
      msText.textContent = "Needs a newer browser";
      delete box.dataset.stale;
    }
    if (state === "live" && !live) {
      live = true;
      // The build's answer, asked again: the figure stays as it is, and the timing is the reader's own.
      void run();
    }
  });
  warmOn(box);
  warmWhenIdle();
}
