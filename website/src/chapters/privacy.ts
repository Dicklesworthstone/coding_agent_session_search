import { secretPatterns } from "../facts";
import { patternNames, redactBadge, redactBody, samples } from "../figures/redact-prerender";
import { escape } from "../layout";
import { chapterClose, chapterOpen, cmd, figure, icon, section, spell, type Chapter, type IconName, type Refs } from "../parts";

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
    ["5", "network uses, all listed"],
    ["AES-256", "for encrypted exports"],
  ],
};

// The engine reports cass's pattern list; the page's count comes from cass's source. They must agree.
if (patternNames.length !== secretPatterns) throw new Error(`The redaction demo's engine has ${patternNames.length} patterns; cass has ${secretPatterns}`);

const redactFigure = () =>
  figure({
    name: "redact",
    todo: "Pick a leak, or paste your own: watch cass scrub it",
    badge: redactBadge(),
    note: `${spell(samples.length - 1, true)} leaks from the sample archive, read from each agent’s own session files by cass’s connectors, plus a pasted \`.env\`. Every key is invented, and your own text never leaves this tab.`,
    body: redactBody(),
  });

/** The only times cass uses the network: what triggers each, and the switch that controls it. */
const network: [title: string, ico: IconName, when: string, what: string][] = [
  ["Models", "download", "cass models install", "Downloads MiniLM from Hugging Face, checksums verified. Air-gapped machines use `--from-file`."],
  ["Embedding services", "out", "CASS_EXTERNAL_EMBEDDINGS=1", "Your explicit consent before any text reaches an external embedder. A URL alone sends nothing."],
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
  `<div class="fg2 reveal"><div>${cmd("cass forget --workspace-glob '/work/scratch/*' --older-than 90d --json")}<p>Previews what would go, with counts and sample sessions. Repeat it with <code>--apply</code> to remove them; the search index is rebuilt once afterwards.</p></div><div>${cmd("cass sources agents exclude openclaw")}<p>Stops indexing a noisy harness and immediately removes what it already archived. <code>--keep-indexed-data</code> blocks only future imports.</p></div><div>${cmd("CASS_EXCLUDE_PATHS=~/clients/acme cass index")}<p>Keeps a directory out of the archive, the index and the raw mirror from now on.</p></div></div>`;

export const renderPrivacy = (ref: Refs) =>
  chapterOpen(privacy) +
  section({
    ref,
    id: "redact",
    eyebrow: "Secret redaction",
    title: "Keys are scrubbed *before indexing*.",
    kicker: `By default (\`CASS_INDEX_REDACTION=full\`), ${spell(secretPatterns)} patterns replace credentials before anything reaches SQLite or the index, so results and robot output never repeat them. Your original files, and cass's raw mirror of them, stay exactly as your agents wrote them.`,
    more: ["How redaction works", "secret-redaction-at-index-time"],
    body: redactFigure(),
  }) +
  section({
    ref,
    id: "network",
    eyebrow: "Network",
    title: "Your data leaves *only when you send it*.",
    kicker: "cass talks to the network in exactly these five cases, and each one starts with something you run or set.",
    more: ["Integrity and safety", "integrity-safety"],
    body: networkBody(),
  }) +
  section({
    ref,
    id: "forget",
    eyebrow: "Forgetting",
    title: "Remove history *on purpose*.",
    kicker: "Archived history stays until you remove it, and `cass forget` previews what will go before anything does.",
    more: ["Forgetting and exclusions", "environment"],
    body: forgetBody(),
  }) +
  chapterClose;
