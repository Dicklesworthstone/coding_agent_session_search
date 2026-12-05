/** Search modes: lexical, semantic and hybrid lists, fused with reciprocal rank fusion. */
import { fusionMeta, fusionRows, type Mode } from "./fusion-data";
import { $, onRange, onSeg, onToggle } from "./lib";

export default function mount(root: HTMLElement) {
  let mode: Mode = "hybrid";
  let k = 60;
  let model = true;
  const table = $("[data-table]", root);
  const meta = $("[data-meta]", root);
  const render = () => {
    table.innerHTML = fusionRows(mode, k, model);
    meta.innerHTML = fusionMeta(mode, model);
  };
  onSeg(root, "mode", (v) => {
    mode = v as Mode;
    render();
  });
  onRange(root, "k", (v) => {
    k = v;
    render();
    return v === 60 ? "60 (cass)" : String(v);
  });
  onToggle(root, "model", (on) => {
    model = on;
    render();
  });
}
