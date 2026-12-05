/** Self-repair: what cass does for each kind of failure. */
import { $, $$, press } from "./lib";
import { scenarioDetail, scenarios } from "./recovery-data";

export default function mount(root: HTMLElement) {
  const detail = $("[data-detail]", root);
  const tabs = $$<HTMLButtonElement>("[data-s]", root);
  for (const t of tabs)
    t.addEventListener("click", () => {
      press(tabs, t);
      detail.innerHTML = scenarioDetail(scenarios.find((s) => s.id === t.dataset.s)!);
    });
}
