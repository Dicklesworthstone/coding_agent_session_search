import { readme } from "../facts";
import { defaultMappings, defaultPath, mappingResult, type Mapping } from "../figures/mapping-logic";
import { escape } from "../layout";
import { chapterClose, chapterOpen, cmd, figure, section, type Chapter, type Refs } from "../parts";

export const fleet: Chapter = {
  n: 4,
  id: "fleet",
  label: "Every machine",
  short: "Machines",
  icon: "fleet",
  colour: "#7dcfff",
  title: "One index for *every machine*.",
  thesis:
    "Your agents run on laptops, desktops and build servers. cass pulls their session files over SSH with rsync, records where each conversation came from, and searches every machine's history from the one in front of you.",
  sections: [
    ["setup", "Setup wizard"],
    ["mappings", "Path mappings"],
    ["provenance", "Provenance"],
    ["fresh", "Staying current"],
  ],
  glance: [
    ["1", "command to set up"],
    ["SSH", "rsync, read-only on remotes"],
    ["15 min", "between scheduled runs"],
    ["0", "files deleted by a sync"],
  ],
};

/** The sources.toml example from the README's "Configuration File" section, so the two cannot disagree. */
const sourcesToml = (() => {
  const m = readme.match(/#### Configuration File[\s\S]*?```toml\n([\s\S]*?)\n```/);
  if (!m) throw new Error("The README's sources.toml example was not found");
  return m[1]!;
})();
const config = `<div class="cfg reveal"><p class="micro">sources.toml, as the README documents it</p><pre class="fmt-raw" tabindex="0"><code>${escape(sourcesToml)}</code></pre><p>The wizard writes it, and it stays plain enough to edit by hand. Linux keeps it in <code>~/.config/cass/</code>, macOS in <code>~/Library/Application Support/cass/</code>.</p></div>`;

const steps: [string, string][] = [
  ["Discover", "Reads the hosts in ~/.ssh/config, and your tailnet with --tailscale."],
  ["Probe", "Checks each host for cass, agent data, session counts, disk and memory."],
  ["Install", "Puts cass on any host that needs it, as a checksummed binary or a source build."],
  ["Configure and sync", "Writes sources.toml with paths and mappings, then pulls the sessions."],
];

const setupBody = () =>
  `<div class="wz"><ol class="wz-steps reveal">${steps
    .map(([t, d], i) => `<li><span class="n">${i + 1}</span><div><strong>${escape(t)}</strong><p>${escape(d)}</p></div></li>`)
    .join("")}</ol>${config}</div><p class="fig-foot plain reveal"><code>--dry-run</code> previews every change; an interrupted setup continues with <code>--resume</code>.</p>`;

const mappingFigure = () => {
  const r = mappingResult(defaultMappings, defaultPath, "claude_code");
  const rule = (m: Mapping, i: number) =>
    `<li class="mp-rule${r.rule === i ? " on" : ""}" data-rule="${i}"><span class="n">${i + 1}</span><label><span class="micro">from</span><input type="text" value="${escape(m.from)}" data-field="from" spellcheck="false" aria-label="Rule ${i + 1}: remote prefix"></label><label><span class="micro">to</span><input type="text" value="${escape(m.to)}" data-field="to" spellcheck="false" aria-label="Rule ${i + 1}: local prefix"></label><span class="mp-agents">${m.agents ? `only ${escape(m.agents.join(", "))}` : "all agents"}</span></li>`;
  return figure({
    name: "mapping",
    todo: "Edit the recorded path, the agent or a rule",
    kind: "live",
    note: "Ported from `PathMapping::apply` and `rewrite_path_for_agent`. Test your own with `cass sources mappings test <source> <path>`.",
    body: `<div class="mp"><div class="mp-in"><label><span class="micro">Path recorded on workstation</span><input type="text" value="${escape(defaultPath)}" data-path spellcheck="false" aria-label="Remote path"></label><label class="mp-agent"><span class="micro">Agent</span><select data-agent aria-label="Agent"><option value="claude_code">claude_code</option><option value="codex">codex</option><option value="gemini">gemini</option></select></label></div><ol class="mp-rules">${defaultMappings
      .map(rule)
      .join("")}</ol><div class="mp-out" aria-live="polite"><p class="micro">Opens on this machine as</p><p class="mp-path" data-out>${r.html}</p><p class="mp-why" data-why>${escape(r.why)}</p></div><div class="mp-presets" role="group" aria-label="Example paths"><button type="button" data-p="/home/dev/projects/api/src/auth/refresh.ts">A project file</button><button type="button" data-p="/home/dev/projects/legacy/billing/main.go" data-a="codex">Legacy, from Codex</button><button type="button" data-p="/home/dev/projects/legacy/billing/main.go" data-a="claude_code">Legacy, from Claude</button><button type="button" data-p="/home/dev/projectsX/notes.md">Not a boundary</button></div></div>`,
  });
};

const provenanceBody = () =>
  `<div class="pv"><dl class="pv-fields reveal"><div><dt><code>source_id</code></dt><dd>Which machine: <code>local</code>, <code>laptop</code>, <code>workstation</code>.</dd></div><div><dt><code>origin_kind</code></dt><dd><code>local</code> or <code>remote</code>.</dd></div><div><dt><code>origin_host</code></dt><dd>The remote host label.</dd></div><div><dt><code>workspace_original</code></dt><dd>The project path before any mapping.</dd></div></dl><div class="pv-side reveal">${cmd('cass search "auth error" --source laptop --json')}${cmd("cass stats --by-source")}<p>In the TUI, F11 cycles all, local and remote sources, and each remote hit shows its machine.</p></div></div>
<div class="keep reveal"><div><h4>Additive sync</h4><p>rsync runs without <code>--delete</code>, so a session a remote machine prunes stays in your archive. Retire the laptop and its history stays searchable.</p></div><div><h4>A mirror of the originals</h4><p>Indexing keeps a content-addressed copy of each source file it reads. Large transcripts are stored in 256 KiB chunks, so an appended session costs only its new tail.</p></div><div><h4>Read-only remotes</h4><p>A key restricted to <code>rrsync -ro</code> works. Host keys are checked strictly, and cass never writes to the remote side while syncing.</p></div></div>`;

const fresh: [what: string, when: string, how: string][] = [
  ["Catch-up on read", "A search, pack or TUI launch that finds the index stale starts a detached, low-priority index run and answers from the current index right away.", "On by default"],
  ["Scheduled", "launchd on macOS or systemd timers on Linux: an incremental run every 15 minutes and a full pass at 03:00, even when no cass process is open. Remote sources you give a schedule sync first.", "cass schedule install"],
  ["Watch mode", "Runs in the foreground, follows agent log directories and re-indexes a conversation when its file changes.", "cass index --watch"],
];
/** A day of scheduled runs: an incremental pass every 15 minutes and a full one at 03:00. */
const day = () => {
  const ticks = Array.from({ length: 96 }, (_, i) => {
    const full = i === 12;
    const x = (i / 96) * 100;
    return `<i class="${full ? "full" : i % 4 === 0 ? "hour" : ""}" style="left:${x.toFixed(3)}%"></i>`;
  }).join("");
  const hours = [0, 3, 6, 9, 12, 15, 18, 21].map((h) => `<span style="left:${((h / 24) * 100).toFixed(3)}%">${String(h).padStart(2, "0")}:00</span>`).join("");
  return `<div class="day reveal" role="img" aria-label="A day of scheduled runs: an incremental index every 15 minutes, 96 a day, and a full pass at 03:00."><p class="micro">One day of <code>cass schedule install</code></p><div class="day-track">${ticks}<b class="day-full" style="left:12.5%">full pass</b></div><div class="day-hours">${hours}</div><p class="day-key"><span><i class="t"></i>incremental, every 15 min</span><span><i class="f"></i>full pass, 03:00</span></p></div>`;
};

const freshBody = () =>
  day() +
  `<ul class="fr reveal">${fresh
    .map(([w, d, h]) => `<li><h4>${escape(w)}</h4><p>${escape(d)}</p><code>${escape(h)}</code></li>`)
    .join("")}</ul><p class="fig-foot plain reveal">Catch-up and scheduled runs lower their own CPU and I/O priority, and scheduled jobs skip a turn when the machine is under heavy load. Every indexer, a watcher included, takes the same lock, so two never run at once.</p>`;

export const renderFleet = (ref: Refs) =>
  chapterOpen(fleet) +
  section({
    ref,
    id: "setup",
    eyebrow: "Setup wizard",
    title: "Start from *your SSH config*.",
    kicker:
      "`cass sources setup` finds your hosts, checks which ones have agent sessions, installs cass where it is missing, writes the configuration and syncs. Everything after that is `cass sources sync`, or a scheduled job.",
    more: ["Remote sources", "remote-sources-multi-machine-search"],
    body: setupBody(),
  }) +
  section({
    ref,
    id: "mappings",
    eyebrow: "Path mappings",
    title: "Remote paths, *local links*.",
    kicker:
      "Mappings rewrite a server path like `/home/dev/projects/api` to the same checkout on your laptop, so every file link opens locally. The longest matching prefix wins, and a rule can target specific agents.",
    more: ["Path mappings", "path-mappings"],
    body: mappingFigure(),
  }) +
  section({
    ref,
    id: "provenance",
    eyebrow: "Provenance",
    title: "Know where *each session came from*.",
    kicker: "Every conversation records the machine it came from and its original path. Filter on them in search, stats and timelines.",
    more: ["Remote archive safety", "remote-archive-safety"],
    body: provenanceBody(),
  }) +
  section({
    ref,
    id: "fresh",
    eyebrow: "Staying current",
    title: "Fresh *without a cron job*.",
    kicker: "Three ways to keep up with your work, and none of them blocks a search.",
    more: ["Keeping the index fresh", "keeping-the-index-fresh-automatic"],
    body: freshBody(),
  }) +
  chapterClose;
