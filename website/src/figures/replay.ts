/** An agent's session with cass, one real command at a time. */
import { escape, icon, termBody } from "../parts";
import { $, $$, calm, press } from "./lib";
import { steps } from "./replay-data";

/** Milliseconds per typed character, and how long to leave each output on screen while playing. */
const TYPE_MS = 12;
const readFor = (out: string) => Math.min(9000, Math.max(3500, out.length * 12));

export default function mount(root: HTMLElement) {
  const buttons = $$<HTMLButtonElement>("[data-step]", root);
  const term = $("[data-term]", root);
  const why = $("[data-why]", root);
  const count = $("[data-count]", root);
  const exit = $("[data-exit]", root);
  const prev = $<HTMLButtonElement>("[data-prev]", root);
  const next = $<HTMLButtonElement>("[data-next]", root);
  const play = $<HTMLButtonElement>("[data-play]", root);
  let at = 0;
  let timer = 0;
  let typing = 0;

  /** Shows step i; returns how long its typing takes. */
  const show = (i: number, animate = false) => {
    at = i;
    const s = steps[i]!;
    press(buttons, buttons[i]);
    prev.disabled = i === 0;
    next.disabled = i === steps.length - 1;
    // A button that becomes disabled drops keyboard focus; keep the reader in the figure.
    if (document.activeElement instanceof HTMLButtonElement && document.activeElement.disabled) (i === 0 ? next : prev).focus();
    count.textContent = `Step ${i + 1} of ${steps.length}`;
    why.textContent = s.why;
    exit.textContent = `exit ${s.exit}`;
    exit.classList.toggle("bad", s.exit !== 0);
    cancelAnimationFrame(typing);
    term.scrollTop = 0;
    if (!animate || calm()) {
      term.innerHTML = termBody(s.cmd, s.out);
      return 0;
    }
    // Types the command, then prints the output at once, as a terminal would.
    const start = performance.now();
    const tick = (t: number) => {
      const n = Math.min(s.cmd.length, Math.floor((t - start) / TYPE_MS));
      term.innerHTML =
        n < s.cmd.length
          ? `<span class="ps">$</span> <span class="cmd-text">${escape(s.cmd.slice(0, n))}</span><span class="caret"></span>`
          : termBody(s.cmd, s.out);
      if (n < s.cmd.length) typing = requestAnimationFrame(tick);
    };
    typing = requestAnimationFrame(tick);
    return s.cmd.length * TYPE_MS;
  };
  const stop = () => {
    clearTimeout(timer);
    timer = 0;
    play.innerHTML = `${icon("play")}<span>Play</span>`;
  };
  const advance = (i: number) => {
    const typed = show(i, true);
    timer = i < steps.length - 1 ? window.setTimeout(() => advance(i + 1), typed + readFor(steps[i]!.out)) : 0;
    if (!timer) stop();
  };
  buttons.forEach((b, i) =>
    b.addEventListener("click", () => {
      stop();
      show(i, true);
    }),
  );
  prev.addEventListener("click", () => {
    stop();
    show(Math.max(0, at - 1), true);
  });
  next.addEventListener("click", () => {
    stop();
    show(Math.min(steps.length - 1, at + 1), true);
  });
  play.addEventListener("click", () => {
    if (timer) return stop();
    play.innerHTML = `${icon("pause")}<span>Pause</span>`;
    advance(at === steps.length - 1 ? 0 : at);
  });
}
