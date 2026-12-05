import { secretPatterns } from "../facts";
import { marked, PATTERNS, sampleTranscript } from "../figures/redact-logic";
import { escape } from "../layout";
import { chapterClose, chapterOpen, chips, cmd, figure, icon, section, spell, type Chapter, type IconName, type Refs } from "../parts";

export const privacy: Chapter = {
  n: 5,
  id: "privacy",
  label: "Private by default",
  short: "Privacy",
  icon: "lock",
  colour: "#f7768e",
  title: "Your sessions *stay on your machine*.",
  thesis:
    "Transcripts hold API keys, client code and half-formed ideas. cass reads them where they are, keeps its archive in your own data directory and never modifies the original files. Your session data leaves the machine only when you send it.",
  sections: [
    ["redact", "Secret redaction"],
    ["network", "Network"],
    ["forget", "Forgetting"],
  ],
  glance: [
    [String(secretPatterns), "secret patterns"],
    ["0", "session files modified"],
    ["5", "times it uses the network"],
    ["AES-256", "for encrypted exports"],
  ],
};

const covered = [
  "AWS keys",
  "GitHub tokens",
  "Slack tokens",
  "Stripe keys",
  "OpenAI keys",
  "Anthropic keys",
  "Bearer and Authorization headers",
  "Cookies",
  "JWTs",
  "Private-key blocks",
  "Credentials in URLs",
  "JSON fields named like password or token",
];

if (PATTERNS.length !== secretPatterns) throw new Error(`The redaction demo has ${PATTERNS.length} patterns; cass has ${secretPatterns}`);

const redactFigure = () => {
  const text = sampleTranscript();
  const m = marked(text);
  return figure({
    name: "redact",
    todo: "Edit the transcript, or paste your own, and see what cass would store",
    kind: "live",
    note: `The ${spell(secretPatterns)} patterns from \`src/indexer/redact_secrets.rs\`, translated to JavaScript, run in your browser on up to 8,000 characters: nothing you type here leaves the page. Every value in the sample is invented.`,
    body: `<div class="rd"><label class="rd-in"><span class="micro">Session text</span><textarea spellcheck="false" rows="11" maxlength="8000" aria-label="Session text to redact">${escape(text)}</textarea></label><div class="rd-out"><p class="micro">Stored in the archive <span data-total aria-live="polite">· ${m.total} redacted</span></p><pre class="rd-pre" tabindex="0" aria-label="Text as stored, with credentials redacted" data-out>${m.html}</pre><ul class="rd-legend" data-legend>${m.legend}</ul></div></div>`,
  });
};

/** The only times cass uses the network: what triggers each, and the switch that controls it. */
const network: [title: string, ico: IconName, when: string, what: string][] = [
  ["Models", "download", "cass models install", "Downloads MiniLM from Hugging Face, checksums verified. Air-gapped machines use `--from-file`."],
  ["Embedding services", "out", "CASS_EXTERNAL_EMBEDDINGS=1", "Required consent before text goes to an external embedder. A URL alone sends nothing."],
  ["Updates", "redo", "CASS_SKIP_UPDATE=1 turns it off", "The TUI asks GitHub for a newer release at most once an hour, never in CI."],
  ["Other machines", "fleet", "cass sources sync", "Pulls from your machines over your SSH, with strict host-key checks."],
  ["Exports", "archive", "cass export-html · cass pages", "Redacted by default. Keeping secrets takes `--include-secrets`; Pages refuses any credential."],
];

const networkBody = () =>
  `<div class="nw2 reveal"><div class="nw2-core"><span class="nw2-ico">${icon("lock")}</span><div><p class="micro">On your machine, always</p><p>Indexing, search, ranking and semantic inference. No account to create and no server to run.</p></div></div><ul class="nw2-gates">${network
    .map(
      ([t, ico, when, what]) =>
        `<li><span class="nw2-ico">${icon(ico)}</span><h4>${escape(t)}</h4><code>${escape(when)}</code><p>${what.replace(/`(.+?)`/g, (_, c: string) => `<code>${escape(c)}</code>`)}</p></li>`,
    )
    .join("")}</ul></div>`;

const forgetBody = () =>
  `<div class="fg2 reveal"><div>${cmd("cass forget --workspace-glob '/work/scratch/*' --older-than 90d --json")}<p>Previews what would go: counts and sample sessions. Nothing changes until you repeat it with <code>--apply</code>, and the search index is rebuilt once afterwards.</p></div><div>${cmd("cass sources agents exclude openclaw")}<p>Stops indexing a noisy harness for good. By default it also removes what that harness already archived, at once and without a preview; <code>--keep-indexed-data</code> blocks future imports only.</p></div><div>${cmd("CASS_EXCLUDE_PATHS=~/clients/acme cass index")}<p>Keeps a directory out of the archive, the index and the raw mirror from now on.</p></div></div>`;

export const renderPrivacy = (ref: Refs) =>
  chapterOpen(privacy) +
  section({
    ref,
    id: "redact",
    eyebrow: "Secret redaction",
    title: "Keys are scrubbed *before indexing*.",
    kicker: `With the default \`CASS_INDEX_REDACTION=full\`, ${spell(secretPatterns)} patterns replace credentials before anything reaches SQLite or the index, so search results and robot output can't repeat them. The original files, and cass's raw mirror of them, keep the raw text on your disk.`,
    more: ["How redaction works", "secret-redaction-at-index-time"],
    body: chips(covered, "What the patterns cover") + redactFigure(),
  }) +
  section({
    ref,
    id: "network",
    eyebrow: "Network",
    title: "Your data leaves *only when you send it*.",
    kicker: "These five are the only times cass talks to the network, and each starts with something you run or set.",
    more: ["Integrity and safety", "integrity-safety"],
    body: networkBody(),
  }) +
  section({
    ref,
    id: "forget",
    eyebrow: "Forgetting",
    title: "Remove history *on purpose*.",
    kicker: "cass never deletes archived history on its own. It removes conversations when you tell it to, and `cass forget` shows you what it would remove before it does.",
    more: ["Forgetting and exclusions", "environment"],
    body: forgetBody(),
  }) +
  chapterClose;
