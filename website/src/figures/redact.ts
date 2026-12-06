/**
 * Secret redaction, live: cass's own `redact_content` and its sixteen patterns, compiled to WebAssembly and
 * running in the page's shared worker (client/runtime.ts), on whatever is in the box. Nothing leaves the tab.
 *
 * The page arrives with the engine's answer for the first sample already drawn (figures/redact-prerender.ts).
 * When the engine starts it answers the same text the same way, so the markup is left as it is and only the
 * timing appears. Each new redaction plays once: the secret, then its collapse into the marker cass stores.
 */
import type { RedactReply } from "../../wasm/engine";
import { call, start, warmOn, warmWhenIdle, watch } from "../client/runtime";
import { fmtMs, wireBadge } from "./engine-view";
import { $, $$, calm, press } from "./lib";
import { countHtml, inputHtml, redactions, signature, storedHtml, tally } from "./redact-view";

type Range = { start: number; end: number };

/** The spans drawn in the highlight layer, read back from its markup (UTF-16 offsets into the text). */
function rangesIn(back: HTMLElement): Range[] {
  const out: Range[] = [];
  let at = 0;
  for (const node of back.childNodes) {
    const n = node.textContent?.length ?? 0;
    if (node.nodeName === "MARK") out.push({ start: at, end: at + n });
    at += n;
  }
  return out;
}

/** Keeps the highlights that an edit did not touch, shifted to the edited text, until the engine answers. */
function carry(ranges: Range[], before: string, after: string): Range[] {
  const max = Math.min(before.length, after.length);
  let head = 0;
  while (head < max && before.charCodeAt(head) === after.charCodeAt(head)) head++;
  let tail = 0;
  while (tail < max - head && before.charCodeAt(before.length - 1 - tail) === after.charCodeAt(after.length - 1 - tail)) tail++;
  const delta = after.length - before.length;
  const editEnd = before.length - tail;
  return ranges.flatMap((r) => (r.end <= head ? [r] : r.start >= editEnd ? [{ start: r.start + delta, end: r.end + delta }] : []));
}

export default function mount(root: HTMLElement) {
  const box = $("[data-rx]", root);
  const text = $<HTMLTextAreaElement>("textarea[data-input]", box);
  const edit = text.parentElement!;
  const back = $("[data-back]", box);
  const out = $("[data-out]", box);
  const count = $("[data-count]", box);
  const src = $("p[data-source]", box);
  const msText = $("[data-ms-text]", box);
  const status = $("[data-status]", box);
  const samples = $$<HTMLButtonElement>("[data-sample]", box);
  const cells = $$<HTMLElement>("[data-p]", box);

  /** The signature of the output on screen: the build's answer to begin with. */
  let shown = box.dataset.sig ?? "";
  let ranges = rangesIn(back);
  let last = text.value;
  let live = false;
  let busy = false;
  let again = false;
  /** Play every redaction of the next answer (a new sample), not only the new ones. */
  let all = false;
  let played = false;
  let announce = 0;

  const say = (s: string) => {
    clearTimeout(announce);
    announce = window.setTimeout(() => (status.textContent = s), 700);
  };

  /** Plays the collapse on the given redactions, one after another. */
  function play(marks: HTMLElement[]) {
    if (calm()) return;
    played = true;
    marks.forEach((m, i) => {
      m.classList.remove("in");
      m.style.setProperty("--d", `${Math.min(i, 8) * 160}ms`);
      // A fresh start for a replay: the class comes back on the next frame.
      requestAnimationFrame(() => m.classList.add("in"));
    });
  }

  function lightTally(r: RedactReply) {
    const counts = tally(r);
    for (const li of cells) {
      const b = li.querySelector("b")!;
      const n = counts.get(li.dataset.p!) ?? 0;
      const was = Number(b.textContent);
      b.textContent = String(n);
      li.toggleAttribute("data-on", n > 0);
      if (n > was && !calm()) li.animate([{ transform: "scale(1.06)" }, { transform: "none" }], { duration: 420, easing: "cubic-bezier(.2,.8,.2,1)" });
    }
  }

  function draw(r: RedactReply, input: string) {
    ranges = r.spans.map(({ start, end }) => ({ start, end }));
    back.innerHTML = inputHtml(input, ranges);
    const html = storedHtml(r);
    const sig = signature(html);
    if (sig !== shown) {
      // Which redactions were already on screen: those stay still, the new ones play.
      const before = new Map<string, number>();
      for (const m of $$<HTMLElement>(".rx-x", out)) before.set(m.dataset.k!, (before.get(m.dataset.k!) ?? 0) + 1);
      out.innerHTML = html;
      shown = sig;
      const fresh = $$<HTMLElement>(".rx-x", out).filter((m) => {
        if (all) return true;
        const had = before.get(m.dataset.k!) ?? 0;
        if (had) before.set(m.dataset.k!, had - 1);
        return !had;
      });
      play(fresh);
      count.innerHTML = countHtml(r);
      lightTally(r);
    }
    all = false;
    msText.innerHTML = `<b>${fmtMs(r.ms)}</b> in your browser`;
    delete box.dataset.stale;
    const n = redactions(r);
    say(n ? `${n} ${n === 1 ? "secret" : "secrets"} redacted` : "Nothing redacted");
  }

  /** Redacts the box's text. One call at a time: edits during one fold into the next. */
  async function run() {
    if (!live) {
      // Kept, not lost: the engine redacts the box's text once it is up.
      if (box.dataset.state !== "failed") box.dataset.stale = "";
      void start().catch(() => {});
      return;
    }
    if (busy) {
      again = true;
      return;
    }
    busy = true;
    const input = text.value;
    try {
      const r = await call("redact", input);
      if (input === text.value) draw(r, input);
      else again = true;
    } catch (error) {
      console.warn("redaction failed", error);
    } finally {
      busy = false;
      if (again) {
        again = false;
        void run();
      }
    }
  }

  text.addEventListener("input", () => {
    ranges = carry(ranges, last, text.value);
    last = text.value;
    back.innerHTML = inputHtml(text.value, live ? ranges : []);
    press(samples, samples.find((b) => b.dataset.text === text.value));
    void run();
  });
  for (const b of samples)
    b.addEventListener("click", () => {
      press(samples, b);
      text.value = last = b.dataset.text!;
      src.innerHTML = b.dataset.src!;
      ranges = [];
      back.innerHTML = inputHtml(text.value, ranges);
      edit.scrollTop = 0;
      out.scrollTop = 0;
      all = true;
      void run();
    });

  // The first sample's redactions play once, when the figure is in view.
  const seen = new IntersectionObserver(
    (entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      seen.disconnect();
      if (!played) play($$<HTMLElement>(".rx-x", out));
    },
    { threshold: 0.6 },
  );
  seen.observe(out);

  wireBadge(root);
  watch((state) => {
    box.dataset.state = state;
    if (state === "loading") msText.textContent = "Starting cass…";
    if (state === "failed") {
      msText.textContent = "Needs a newer browser";
      delete box.dataset.stale;
    }
    if (state === "live" && !live) {
      live = true;
      // The build's answer, asked again: the output stays as it is, and the timing is the reader's own.
      void run();
    }
  });
  warmOn(box);
  warmWhenIdle();
}
