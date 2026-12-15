/**
 * The redaction figure at build time: its samples, and the engine's answer for the first one, drawn into the
 * page so the figure reads complete before any script runs. The page's engine (figures/redact.ts) answers the
 * same text the same way, so it takes over without changing the markup.
 *
 * The samples are the messages of the sample archive (capture/sample-home.ts) where an agent was handed a
 * credential, as the engine's own session connectors read them from each agent's file (every one but the
 * Codex rollout's, whose reader WASI cannot run), plus a pasted .env that trips eight patterns at once.
 * Every credential in them is invented.
 */
import { mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { PLANTED_SECRETS, writeSampleHome } from "../../capture/sample-home";
import type { RedactReply } from "../../wasm/engine";
import { escape } from "../parts";
import { engine, engineBadge, live, source } from "./engine-build";
import { agentOf, day } from "./engine-view";
import { sampleTranscript } from "./redact-logic";
import { countHtml, inputHtml, signature, storedHtml, tallyHtml } from "./redact-view";

export interface Sample {
  /** What the chip says. */
  label: string;
  /** The agent whose session it is (a connector slug), or null for the pasted .env. */
  agent: string | null;
  /** When the message was sent, Unix milliseconds. */
  at: number | null;
  text: string;
  /** Which planted credentials it holds (capture/sample-home.ts). */
  planted: (keyof typeof PLANTED_SECRETS)[];
}

/** What each archive message is, by the credentials pasted into it. */
const KINDS: [planted: (keyof typeof PLANTED_SECRETS)[], label: string][] = [
  [["awsKeyId", "awsSecret"], "AWS keys in a CI log"],
  [["githubToken"], "A token in a git remote"],
  [["stripeKey", "stripeWebhook"], "Stripe keys in an env"],
  [["awsKeyId2", "dbPassword"], "Keys hardcoded in a DAG"],
  [["jwt"], "A JWT from an auth log"],
  [["slackToken"], "A Slack token in YAML"],
];

/** The sample home, written to one scratch directory (overwritten each build); only the files holding a planted credential. */
function leakyFiles() {
  const home = join(tmpdir(), "cass-web-redact-home");
  mkdirSync(home, { recursive: true });
  const since = Date.now() - 1000;
  writeSampleHome(home);
  const secrets = Object.values(PLANTED_SECRETS);
  const files: { path: string; text: string }[] = [];
  const walk = (dir: string) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory()) walk(path);
      // Only this build's files (by ctime: the sample backdates one file's mtime).
      else if (statSync(path).ctimeMs >= since) {
        const text = readFileSync(path, "utf8");
        if (secrets.some((s) => text.includes(s))) files.push({ path: relative(home, path), text });
      }
    }
  };
  walk(home);
  return files.sort((a, b) => a.path.localeCompare(b.path));
}

function archiveSamples(): Sample[] {
  const parsed = engine.parse(leakyFiles());
  const found: Sample[] = [];
  for (const c of parsed.conversations)
    for (const m of c.messages) {
      const planted = (Object.keys(PLANTED_SECRETS) as (keyof typeof PLANTED_SECRETS)[]).filter((k) => m.text.includes(PLANTED_SECRETS[k]));
      if (!planted.length) continue;
      const kind = KINDS.find(([keys]) => keys.length === planted.length && keys.every((k) => planted.includes(k)));
      found.push({ label: kind?.[1] ?? planted.join(" and "), agent: c.agent, at: m.created_at ?? null, text: m.text, planted });
    }
  const rank = (s: Sample) => KINDS.findIndex(([, label]) => label === s.label) >>> 0;
  return found.sort((a, b) => rank(a) - rank(b));
}

/** The pasted .env first: it trips the most patterns. */
const envSample = (): Sample => ({ label: "A pasted .env", agent: null, at: null, text: sampleTranscript(), planted: [] });

export const samples: Sample[] = [envSample(), ...archiveSamples()];
if (samples.length < 4) throw new Error(`The redaction figure found only ${samples.length - 1} sample-archive messages with a planted credential`);

/** cass's sixteen pattern names, in its order, from the module (which checks the list against cass's fingerprint). */
const withSources = engine.redact("", { sources: true });
export const patternNames = (withSources.patterns ?? []).map((p) => p.name);
if (!withSources.fingerprint_matches || patternNames.length !== live.about.redaction.patterns)
  throw new Error("engine.wasm's pattern list does not match cass's redaction fingerprint");

export interface FirstRedaction {
  sample: Sample;
  reply: RedactReply;
  html: string;
  sig: string;
}
const first = (sample: Sample): FirstRedaction => {
  const reply = engine.redact(sample.text);
  const html = storedHtml(reply);
  return { sample, reply, html, sig: signature(html) };
};
export const firstRedaction = first(samples[0]!);
/** The build's engine, for tests that compare the page with fresh answers. */
export const redactNow = (text: string) => engine.redact(text);

/** Where a sample comes from, as the line over the text box says it. */
export function sampleSource(s: Sample) {
  if (!s.agent) return `<span class="rx-from">Pasted into a chat</span>`;
  const a = agentOf(s.agent);
  return `<span class="agent" style="--a:${a.color}"><span class="glyph" aria-hidden="true">${a.glyph}</span>${escape(a.name)}</span><span class="rx-from">sample archive · ${day(s.at)}</span>`;
}

const chip = (s: Sample, i: number) => {
  const a = s.agent ? agentOf(s.agent) : null;
  return `<button type="button" data-sample="${i}" aria-pressed="${i === 0}" data-text="${escape(s.text)}" data-src="${escape(sampleSource(s))}"${a ? ` style="--a:${a.color}" title="A ${escape(a.name)} session in the sample archive"` : ""}>${a ? `<span class="glyph" aria-hidden="true">${a.glyph}</span>` : ""}<span class="rx-k">${escape(s.label)}</span>${a ? `<span class="sr"> (${escape(a.name)})</span>` : ""}</button>`;
};

/** The figure's badge: what runs, and what proves it is cass's. */
export const redactBadge = () =>
  engineBadge("This is cass’s own <code>redact_content</code>, the function its indexer runs on every message and title before anything is stored.", [
    ["cass’s own source, compiled in", source("src/indexer/redact_secrets.rs")],
    [
      "Patterns",
      `cass checks ${patternNames.length} regular expressions and uses indentation to find multiline YAML credentials. Policy fingerprint <code>${escape(live.about.redaction.fingerprint.slice(0, 20))}…</code>`,
    ],
    ["JSON", "Fields named like a secret lose their value whatever it holds, as cass’s indexer does it"],
  ]);

/** The figure's body: samples, the text box, what cass stores, and the sixteen patterns. */
export function redactBody() {
  const f = firstRedaction;
  return `<div class="rdx" data-rx data-sig="${f.sig}" data-state="idle">
<div class="rx-try" role="group" aria-label="Samples">${samples.map(chip).join("")}</div>
<div class="rx-grid">
<section class="rx-pane rx-in" aria-labelledby="rx-in-h"><header class="rx-head"><p class="micro" id="rx-in-h"><span class="rx-step" aria-hidden="true">1</span>What your agent wrote</p><p class="rx-src" data-source>${sampleSource(f.sample)}</p></header>
<div class="rx-edit"><div class="rx-back" aria-hidden="true" data-back>${inputHtml(f.sample.text, f.reply.spans)}</div><textarea aria-label="Session text to redact: edit it or paste your own" spellcheck="false" autocomplete="off" autocapitalize="off" maxlength="8000" data-input>${escape(f.sample.text)}</textarea></div></section>
<section class="rx-pane rx-out" aria-labelledby="rx-out-h"><header class="rx-head"><p class="micro" id="rx-out-h"><span class="rx-step" aria-hidden="true">2</span>What cass stores</p><p class="rx-count" data-count>${countHtml(f.reply)}</p></header>
<pre class="rx-pre" tabindex="0" aria-label="The text as cass stores it, each redaction labeled with the patterns that caught it" data-out>${f.html}</pre></section>
<section class="rx-rail" aria-labelledby="rx-rail-h"><header class="rx-head"><p class="micro" id="rx-rail-h"><span class="rx-step" aria-hidden="true">3</span>${patternNames.length} patterns + YAML</p></header><ol class="rx-tally" data-tally>${tallyHtml(patternNames, f.reply)}</ol></section>
</div>
<div class="rx-read"><p class="rx-fp"><code>redact_content</code><span>pattern fingerprint <code>${escape(live.about.redaction.fingerprint.slice(0, 18))}…</code> = cass’s</span></p><p class="rx-ms" data-ms><i aria-hidden="true"></i><span data-ms-text>Live on first edit</span></p></div>
<p class="sr" role="status" data-status></p><noscript><p class="rx-nojs">This is cass’s real redaction of the first sample. Editing it needs JavaScript.</p></noscript></div>`;
}
