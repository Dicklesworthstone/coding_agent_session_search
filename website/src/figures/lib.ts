/** Small helpers shared by the figures' scripts. */

export const $ = <T extends Element = HTMLElement>(sel: string, root: ParentNode = document) => {
  const el = root.querySelector<T>(sel);
  if (!el) throw new Error(`Missing ${sel}`);
  return el;
};
export const $$ = <T extends Element = HTMLElement>(sel: string, root: ParentNode = document) => [...root.querySelectorAll<T>(sel)];
export const calm = () => matchMedia("(prefers-reduced-motion: reduce)").matches;

/** Marks one button of a group as pressed. */
export function press(buttons: HTMLElement[], on: HTMLElement | undefined) {
  for (const b of buttons) b.setAttribute("aria-pressed", String(b === on));
}

/** A segmented control rendered by `seg()`: calls `fn` with the chosen value. */
export function onSeg(root: ParentNode, name: string, fn: (v: string) => void) {
  const group = $(`[data-seg="${name}"]`, root);
  const buttons = $$<HTMLButtonElement>("button", group);
  for (const b of buttons)
    b.addEventListener("click", () => {
      press(buttons, b);
      fn(b.dataset.v!);
    });
}

/** A slider rendered by `range()`: `fn` gets the value and returns the text to show. */
export function onRange(root: ParentNode, name: string, fn: (v: number) => string) {
  const label = $(`[data-range="${name}"]`, root);
  const input = $<HTMLInputElement>("input", label);
  const out = $("output", label);
  const update = () => {
    const min = Number(input.min);
    const max = Number(input.max);
    input.style.setProperty("--p", `${((Number(input.value) - min) / (max - min)) * 100}%`);
    out.textContent = fn(Number(input.value));
  };
  input.addEventListener("input", update);
  return input;
}

/** A switch rendered by `toggle()`. */
export function onToggle(root: ParentNode, name: string, fn: (on: boolean) => void) {
  const b = $<HTMLButtonElement>(`[data-toggle="${name}"]`, root);
  b.addEventListener("click", () => {
    const on = b.getAttribute("aria-pressed") !== "true";
    b.setAttribute("aria-pressed", String(on));
    fn(on);
  });
  return b;
}

/** Moves list items to their new order with a short slide (FLIP), unless motion is reduced. */
export function reorder(list: HTMLElement, html: string, key = "key") {
  const before = new Map<string, number>();
  for (const li of $$(`:scope > li[data-${key}]`, list)) before.set(li.dataset[key]!, li.getBoundingClientRect().top);
  list.innerHTML = html;
  if (calm()) return;
  for (const li of $$(`:scope > li[data-${key}]`, list)) {
    const was = before.get(li.dataset[key]!);
    if (was === undefined) continue;
    const dy = was - li.getBoundingClientRect().top;
    if (!dy) continue;
    li.animate([{ transform: `translateY(${dy}px)` }, { transform: "none" }], { duration: 380, easing: "cubic-bezier(.2,.8,.2,1)" });
  }
}
