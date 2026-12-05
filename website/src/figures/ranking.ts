/** Ranking modes: the same eight hits under each of the TUI's six orderings. */
import { $, onSeg, reorder } from "./lib";
import { formula, rankingRows, type Mode } from "./ranking-data";

export default function mount(root: HTMLElement) {
  const list = $("[data-list]", root);
  const f = $("[data-formula]", root);
  onSeg(root, "mode", (v) => {
    reorder(list, rankingRows(v as Mode));
    f.innerHTML = formula(v as Mode);
  });
}
