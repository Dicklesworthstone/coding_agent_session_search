/**
 * The TUI's ranking modes, live: a hybrid search of the sample archive on cass's engine, then the engine's
 * `rank` (cass's src/ui/ranking.rs) over those hits, both in the page's shared worker (client/runtime.ts).
 *
 * The page arrives with the engine's Balanced order for the first query (figures/ranking-prerender.ts). When
 * the engine starts it answers that same question again with the same markup, so nothing moves. A new mode
 * re-orders the same rows: each glides to its new place (FLIP, transforms only) and its bars rescale.
 */
import type { RankingMode, RankReply, SearchReply } from "../../wasm/engine";
import { call, start, warmOn, warmWhenIdle, watch } from "../client/runtime";
import { agentOf, fmtMs, signature, wireBadge } from "./engine-view";
import { $, $$, calm, press } from "./lib";
import { FOR, formulaHtml, MODES, noteHtml, readHtml, relevanceShare, rowsHtml } from "./ranking-view";

/** The parts of a row that change with the mode; the hit itself (agent, snippet, terms) does not. */
const MOVING = [".rk2-n", ".rk2-mv", ".rk2-score"];

export default function mount(root: HTMLElement) {
  const box = $("[data-rk]", root);
  const input = $<HTMLInputElement>("[data-input]", box);
  const list = $("[data-list]", box);
  const formula = $("[data-formula]", box);
  const note = $("[data-note]", box);
  const split = $("[data-split]", box);
  const forText = $("[data-for-text]", box);
  const read = $("[data-read]", box);
  const msText = $("[data-ms-text]", box);
  const status = $("[data-status]", box);
  const indexed = root.querySelector<HTMLElement>("[data-indexed]");
  const modes = $$<HTMLButtonElement>(".rk2-modes button", box);
  const chips = $$<HTMLButtonElement>("[data-q]", box);
  const limit = Number(box.dataset.limit) || 8;
  const now = Number(box.dataset.now);

  let mode = box.dataset.mode as RankingMode;
  /** The signature of the rows on screen: the build's to begin with. */
  let shown = box.dataset.sig ?? "";
  /** The search the rows come from, once the engine has answered one. */
  let hits: SearchReply | undefined;
  let live = false;
  let busy = false;
  let again = false;
  let announce = 0;

  const say = (s: string) => {
    clearTimeout(announce);
    announce = window.setTimeout(() => (status.textContent = s), 600);
  };

  /** Puts the new order on screen. Same hits: rows move to their places. Other hits: the list is replaced. */
  function show(html: string) {
    const sig = signature(html);
    if (sig === shown) return;
    shown = sig;
    const tpl = document.createElement("template");
    tpl.innerHTML = html;
    const next = [...tpl.content.children] as HTMLElement[];
    const rows = new Map($$<HTMLElement>(":scope > li", list).map((li) => [li.dataset.key!, li]));
    if (next.length !== rows.size || next.some((li) => !rows.has(li.dataset.key!))) {
      list.innerHTML = html;
      return;
    }
    const top = new Map([...rows].map(([k, li]) => [k, li.getBoundingClientRect().top]));
    for (const fresh of next) {
      const li = rows.get(fresh.dataset.key!)!;
      li.setAttribute("style", fresh.getAttribute("style")!);
      for (const sel of MOVING) li.querySelector(sel)!.replaceWith(fresh.querySelector(sel)!);
      list.append(li);
    }
    if (calm()) return;
    for (const li of rows.values()) {
      const dy = top.get(li.dataset.key!)! - li.getBoundingClientRect().top;
      if (Math.abs(dy) < 1) continue;
      li.animate([{ transform: `translateY(${dy}px)` }, { transform: "none" }], { duration: 560, easing: "cubic-bezier(.2,.8,.2,1)" });
    }
  }

  function draw(s: SearchReply, r: RankReply) {
    show(rowsHtml(s, r));
    formula.innerHTML = formulaHtml(r);
    note.innerHTML = noteHtml(r);
    split.style.setProperty("--wr", String(relevanceShare(r)));
    forText.textContent = FOR[r.mode];
    read.innerHTML = readHtml(s);
    msText.innerHTML = `<b>${fmtMs(s.ms.total ?? 0)}</b> search in your browser`;
    delete box.dataset.stale;
    const top = s.hits[r.order[0]!];
    const rule = r.weights ? `${r.weights.relevance} relevance plus ${r.weights.recency} recency` : `by message time, ${r.mode === "date_newest" ? "newest" : "oldest"} first`;
    say(`${MODES.find(([m]) => m === r.mode)![1]}: ${rule}. ${s.hits.length} hits${top ? `, first from ${agentOf(top.agent).name}` : ""}.`);
  }

  const rank = (s: SearchReply, m: RankingMode) =>
    call("rank", { mode: m, now, hits: s.hits.map((h) => ({ score: h.score, created_at: h.created_at, match_type: h.match_type })) });

  /** Searches when the query changed, then ranks. One at a time: changes during one fold into the next. */
  async function run() {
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
    const q = input.value.trim();
    const m = mode;
    try {
      if (!q) {
        hits = undefined;
        list.innerHTML = `<li class="rk2-none">Type a search to rank its hits.</li>`;
        shown = "";
        read.innerHTML = "";
      } else {
        const s = hits?.query === q ? hits : await call("search", { q, mode: "hybrid", limit });
        const r = await rank(s, m);
        if (q === input.value.trim() && m === mode) {
          hits = s;
          if (s.hits.length) draw(s, r);
          else {
            list.innerHTML = `<li class="rk2-none">No hits for that. Try one of the examples.</li>`;
            shown = "";
            read.innerHTML = readHtml(s);
          }
        } else again = true;
      }
    } catch (error) {
      console.warn("ranking failed", error);
    } finally {
      busy = false;
      if (again) {
        again = false;
        void run();
      }
    }
  }

  for (const b of modes)
    b.addEventListener("click", () => {
      mode = b.dataset.v as RankingMode;
      box.dataset.mode = mode;
      press(modes, b);
      void run();
    });
  const setQuery = (q: string) => {
    input.value = q;
    for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.q === q));
    void run();
  };
  for (const c of chips) c.addEventListener("click", () => setQuery(c.dataset.q!));
  input.addEventListener("input", () => {
    for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.q === input.value.trim()));
    void run();
  });
  $("[data-form]", box).addEventListener("submit", (e) => e.preventDefault());

  wireBadge(root);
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
      // The build's question, asked again: the rows stay as they are.
      void run();
    }
  });
  warmOn(box);
  warmWhenIdle();
}
