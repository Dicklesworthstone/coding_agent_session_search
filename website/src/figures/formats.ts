/** Connectors: pick an agent, see its location and an example record before and after. */
import { sampleDetail } from "./formats-data";
import { $, $$, press } from "./lib";

export default function mount(root: HTMLElement) {
  const detail = $("[data-detail]", root);
  const buttons = $$<HTMLButtonElement>("[data-agent]", root);
  for (const b of buttons)
    b.addEventListener("click", () => {
      press(buttons, b);
      const slug = b.dataset.agent!;
      detail.innerHTML = sampleDetail(slug);
    });
}
