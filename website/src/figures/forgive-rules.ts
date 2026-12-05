/**
 * Typical agent mistakes and what cass did with them: the command as typed, and
 * the auto-correction note cass printed on stderr, both recorded from the real
 * binary by capture/capture.ts.
 */
import { captured } from "../captured";
import { escape } from "../parts";

export const corrections = captured.corrections;

/** "Canonical form: search auth bug --robot --limit 5" at the end of a note names what ran. */
const canonical = (notes: string[]) => notes.map((n) => n.match(/Canonical form: (.+)$/)?.[1]).find(Boolean);

export function forgiveOut(i: number) {
  const c = corrections[i]!;
  const ran = canonical(c.notes);
  return `<p class="micro">Typed</p><pre class="fg-canon typed" tabindex="0"><code>${escape(c.cmd)}</code></pre>${
    ran ? `<p class="micro">Ran</p><pre class="fg-canon" tabindex="0"><code>cass ${escape(ran)}</code></pre>` : ""
  }<p class="micro">Printed on stderr · exit ${c.exit}</p><ul class="fg-notes">${c.notes.map((n) => `<li><code>${escape(n)}</code></li>`).join("")}</ul>`;
}
