/**
 * The connector figure: for five agents, a session file exactly as written in
 * that agent's format, and the messages the real cass stored from it (recorded
 * by capture/capture.ts). For the others, where cass looks and what it reads.
 */
import { agents } from "../agents";
import { captured } from "../captured";
import { escape, terminal } from "../parts";

export const samples = captured.formats;

/** The figure's right-hand panel for one agent. */
export function sampleDetail(slug: string) {
  const a = agents.find((x) => x.slug === slug)!;
  const s = samples[slug];
  const head = `<p class="fmt-where"><span class="agent" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><code>${escape(s?.path ?? a.where)}</code><span class="fmt-kind">${escape(a.format)}</span></p>`;
  if (!s)
    return `${head}<div class="fmt-none"><p>cass reads ${escape(a.name)} sessions from <code>${escape(a.where)}</code> (${escape(a.format)}) into the same conversation and message records as every other agent, so one query searches them together.</p><p>Pick an agent with a dot to see its file on disk beside what cass stored.</p></div>`;
  return `${head}<div class="fmt-pair"><div class="fmt-col"><p class="micro">The file on disk</p><pre class="fmt-raw" tabindex="0"><code>${escape(s.raw)}</code></pre></div><div class="fmt-col"><p class="micro">What cass stored</p>${terminal(s.stored, "cass")}</div></div>`;
}
