/** Secret redaction: cass's patterns, run on whatever is typed here. Nothing leaves the page. */
import { $ } from "./lib";
import { marked } from "./redact-logic";

export default function mount(root: HTMLElement) {
  const input = $<HTMLTextAreaElement>("textarea", root);
  const out = $("[data-out]", root);
  const legend = $("[data-legend]", root);
  const total = $("[data-total]", root);
  let queued = 0;
  const run = () => {
    queued = 0;
    const m = marked(input.value);
    out.innerHTML = m.html || " ";
    legend.innerHTML = m.legend;
    total.textContent = `· ${m.total} redacted`;
  };
  input.addEventListener("input", () => (queued ||= requestAnimationFrame(run)));
}
