/**
 * Helpers shared by the engine-backed figures (redaction, ranking): formatting that the build and the page
 * must agree on, and the engine badge's behavior. Safe to bundle for the page.
 */
import { bySlug } from "../agents";

/** FNV-1a of a string, in base 36: equal markup, equal signature, so the page can leave the build's markup alone. */
export function signature(s: string) {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h.toString(36);
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/** Seconds or milliseconds to milliseconds (cass's `ts_to_secs` rule). */
const toMs = (ts: number) => (Math.abs(ts) >= 10_000_000_000 ? ts : ts * 1000);
/** A day, in UTC so the build and every reader print the same thing. */
export function day(ts: number | null | undefined) {
  if (!ts || ts <= 0) return "";
  const d = new Date(toMs(ts));
  return `${MONTHS[d.getUTCMonth()]} ${d.getUTCDate()}`;
}
/** How long before `now` (Unix seconds), in whole days or hours. */
export function ago(ts: number | null | undefined, now: number) {
  if (!ts || ts <= 0) return "undated";
  const hours = Math.max(0, now - toMs(ts) / 1000) / 3600;
  return hours < 24 ? `${Math.max(1, Math.round(hours))}h ago` : `${Math.round(hours / 24)}d ago`;
}

const unknown = { name: "", color: "#8088ae", glyph: "•" };
export const agentOf = (slug: string) => bySlug.get(slug) ?? { ...unknown, name: slug };

/** The engine's own timing. The browser's clock steps in tenths of a millisecond, so faster reads as < 0.1. */
export const fmtMs = (ms: number) => (ms < 0.1 ? "< 0.1 ms" : ms < 10 ? `${ms.toFixed(2)} ms` : `${ms.toFixed(1)} ms`);

/** The engine badge's details close on Escape and on a click anywhere else. */
export function wireBadge(root: HTMLElement) {
  root.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    const open = root.querySelector<HTMLDetailsElement>("details.rust[open]");
    if (!open) return;
    open.open = false;
    open.querySelector("summary")?.focus();
  });
  for (const d of root.querySelectorAll<HTMLDetailsElement>("details.rust"))
    d.addEventListener("toggle", () => {
      if (!d.open) return;
      const away = (e: PointerEvent) => {
        if (d.contains(e.target as Node)) return;
        d.open = false;
        removeEventListener("pointerdown", away);
      };
      addEventListener("pointerdown", away);
    });
}
