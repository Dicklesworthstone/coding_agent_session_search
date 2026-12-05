/** The query-language demo: live search over invented sessions, with how the query was read. */
import { $, $$ } from "./lib";
import { parseInfo } from "./query";
import { index, renderResults, status } from "./results";

export default function mount(root: HTMLElement) {
  const input = $<HTMLInputElement>("input", root);
  const form = $<HTMLFormElement>("[data-search]", root);
  const results = $("[data-results]", root);
  const parse = $("[data-parse]", root);
  const stat = $("[data-status]", root);
  const ms = $("[data-ms]", root);
  const chips = $$<HTMLButtonElement>(".win-chips button", root);
  const agents = new Set<string>();

  const run = () => {
    const r = index.search(input.value, { agents });
    parse.innerHTML = parseInfo(r);
    results.scrollTop = 0;
    if (!input.value.trim()) {
      results.innerHTML = `<p class="empty">Type a query, or pick one of the examples above.</p>`;
      stat.textContent = "Waiting for a query";
      ms.textContent = "";
      return;
    }
    results.innerHTML = renderResults(r);
    stat.textContent = status(r);
    ms.textContent = `${r.ms < 1 ? r.ms.toFixed(2) : r.ms.toFixed(1)} ms in your browser`;
  };
  form.addEventListener("submit", (e) => e.preventDefault());
  input.addEventListener("input", run);

  for (const chip of chips)
    chip.addEventListener("click", () => {
      const slug = chip.dataset.agent!;
      if (!slug) agents.clear();
      else if (agents.has(slug)) agents.delete(slug);
      else agents.add(slug);
      for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.agent ? agents.has(c.dataset.agent) : agents.size === 0));
      run();
    });

  for (const t of $$<HTMLButtonElement>(".win-try button", root))
    t.addEventListener("click", () => {
      input.value = t.dataset.q!;
      run();
    });

  run();
}
