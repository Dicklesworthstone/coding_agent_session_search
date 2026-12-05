/** Path mappings: longest matching prefix, optionally per agent. */
import { $, $$, press } from "./lib";
import { defaultMappings, mappingResult, type Mapping } from "./mapping-logic";

export default function mount(root: HTMLElement) {
  const path = $<HTMLInputElement>("[data-path]", root);
  const agent = $<HTMLSelectElement>("[data-agent]", root);
  const out = $("[data-out]", root);
  const why = $("[data-why]", root);
  const rules = $$<HTMLElement>("[data-rule]", root);
  const presets = $$<HTMLButtonElement>("[data-p]", root);
  const mappings: Mapping[] = defaultMappings.map((m) => ({ ...m }));
  const run = () => {
    const r = mappingResult(mappings, path.value, agent.value);
    out.innerHTML = r.html;
    why.textContent = r.why;
    rules.forEach((li, i) => li.classList.toggle("on", i === r.rule));
  };
  rules.forEach((li, i) => {
    for (const input of $$<HTMLInputElement>("input", li))
      input.addEventListener("input", () => {
        mappings[i]![input.dataset.field as "from" | "to"] = input.value;
        run();
      });
  });
  path.addEventListener("input", () => {
    press(presets, undefined);
    run();
  });
  agent.addEventListener("change", run);
  for (const p of presets)
    p.addEventListener("click", () => {
      path.value = p.dataset.p!;
      if (p.dataset.a) agent.value = p.dataset.a;
      press(presets, p);
      run();
    });
}
