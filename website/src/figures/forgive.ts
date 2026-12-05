/** Forgiving syntax: pick a recorded mistake to see what cass ran and printed. */
import { forgiveOut } from "./forgive-rules";
import { $, $$, press } from "./lib";

export default function mount(root: HTMLElement) {
  const out = $("[data-out]", root);
  const buttons = $$<HTMLButtonElement>("[data-i]", root);
  for (const b of buttons)
    b.addEventListener("click", () => {
      press(buttons, b);
      out.innerHTML = forgiveOut(Number(b.dataset.i));
    });
}
