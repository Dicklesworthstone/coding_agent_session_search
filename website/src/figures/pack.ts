/** Answer packs: what fits a token budget, a session cap and a freshness policy. */
import { $, onRange, onToggle } from "./lib";
import { PACK_SESSIONS, PACK_TOKENS, packRows } from "./pack-data";

export default function mount(root: HTMLElement) {
  let tokens = PACK_TOKENS;
  let sessions = PACK_SESSIONS;
  let strict = false;
  const list = $("[data-list]", root);
  const sum = $("[data-sum]", root);
  const meter = $("[data-meter]", root);
  const render = () => {
    const r = packRows(tokens, sessions, strict);
    list.innerHTML = r.list;
    sum.innerHTML = r.summary;
    meter.style.width = `${Math.min(100, (r.used / tokens) * 100).toFixed(1)}%`;
  };
  onRange(root, "tokens", (v) => {
    tokens = v;
    render();
    return v.toLocaleString("en-US");
  });
  onRange(root, "sessions", (v) => {
    sessions = v;
    render();
    return String(v);
  });
  onToggle(root, "strict", (on) => {
    strict = on;
    render();
  });
}
