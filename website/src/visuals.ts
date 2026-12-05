/**
 * Drawn diagrams: the hero's map of agents flowing into one index, and the
 * illustrations on the overview cards. These are diagrams, not pictures of the
 * product; every picture of the product on the site is a real screenshot.
 */
import { agent, agents } from "./agents";
import { captured } from "./captured";
import { escape, mark } from "./layout";

const r1 = (n: number) => Math.round(n * 10) / 10;

/** A deterministic scatter, so the build is reproducible. */
function rng(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}

/** The agents the hero names, with the storage each one writes. */
const named: [slug: string, store: string][] = [
  ["claude_code", "JSONL"],
  ["codex", "JSONL · zstd"],
  ["cursor", "SQLite"],
  ["gemini", "JSON"],
  ["aider", "Markdown"],
  ["copilot_cli", "JSONL"],
  ["opencode", "SQLite"],
  ["cline", "task folders"],
  ["amp", "thread JSON"],
];

const outputs: [label: string, who: string][] = [
  ["Terminal UI", "for you"],
  ["Robot JSON", "for agents"],
  ["MCP server", "for agent tools"],
  ["HTML export", "to share"],
];

/** The hero: every agent's sessions flowing into one index, and out to the four ways of reading it. */
export function converge() {
  const W = 700;
  const H = 580;
  const cx = 446;
  const cy = 300;
  const ring = 46;
  const nodes = named.map(([slug, store], i) => {
    const y = 64 + i * 58;
    const t = (y - cy) / 260;
    return { a: agent(slug), store, x: r1(176 - 46 * t * t), y };
  });
  const rest = agents.filter((a) => !named.some(([s]) => s === a.slug));
  const rand = rng(35);
  const minor = rest.map((a, i) => {
    const y = 52 + ((i + 0.5) / rest.length) * 470 + (rand() - 0.5) * 18;
    const x = 214 + rand() * 78 + Math.abs((y - cy) / 260) * 20;
    return { a, x: r1(x), y: r1(y), r: r1(2.2 + rand() * 1.6) };
  });
  const into = (x: number, y: number) => `M${x} ${y}C${r1(x + 150)} ${y} ${cx - 120} ${cy} ${cx - ring} ${cy}`;
  const outY = outputs.map((_, i) => 168 + i * 88);
  const out = (y: number) => `M${cx + ring} ${cy}C${cx + 84} ${cy} ${cx + 66} ${y} ${cx + 146} ${y}`;
  const flows = [
    ...minor.map((m) => `<path class="cv-line faint" d="${into(m.x, m.y)}" stroke="${m.a.color}"/>`),
    ...nodes.map((n) => `<path class="cv-line" d="${into(n.x, n.y)}" stroke="${n.a.color}"/>`),
    ...outY.map((y) => `<path class="cv-line outl" d="${out(y)}"/>`),
  ].join("");
  // A dash travels each named path; pathLength makes its timing independent of the path's length.
  const pulses = [
    ...nodes.map((n, i) => `<path class="cv-pulse" pathLength="100" d="${into(n.x, n.y)}" stroke="${n.a.color}" style="--d:${r1(-((i * 1.37) % 4.2))}s"/>`),
    ...outY.map((y, i) => `<path class="cv-pulse out" pathLength="100" d="${out(y)}" style="--d:${r1(-((i * 0.9 + 0.4) % 3.6))}s"/>`),
  ].join("");
  const dots = minor.map((m) => `<circle cx="${m.x}" cy="${m.y}" r="${m.r}" fill="${m.a.color}" class="cv-minor"><title>${escape(m.a.name)}</title></circle>`).join("");
  const labeled = nodes
    .map(
      (n, i) =>
        `<g class="cv-node${i > 4 ? " minor" : ""}"><circle cx="${n.x}" cy="${n.y}" r="13" fill="${n.a.color}" opacity=".14"/><circle cx="${n.x}" cy="${n.y}" r="9.5" fill="none" stroke="${n.a.color}" stroke-width="1.6"/><circle cx="${n.x}" cy="${n.y}" r="4.6" fill="${n.a.color}"/><text x="${n.x - 22}" y="${n.y - 1}" text-anchor="end" class="cv-name">${escape(n.a.name)}</text><text x="${n.x - 22}" y="${n.y + 14}" text-anchor="end" class="cv-store">${escape(n.store)}</text></g>`,
    )
    .join("");
  const ends = outY
    .map(
      (y, i) =>
        `<g class="cv-out"><rect x="${cx + 146}" y="${y - 7}" width="14" height="14" rx="4" class="cv-port"/><text x="${cx + 172}" y="${y - 1}" class="cv-name">${outputs[i]![0]}</text><text x="${cx + 172}" y="${y + 14}" class="cv-store">${outputs[i]![1]}</text></g>`,
    )
    .join("");
  const hub = `<g class="cv-hub"><circle cx="${cx}" cy="${cy}" r="96" fill="url(#cv-glow)"/><circle cx="${cx}" cy="${cy}" r="${ring + 12}" class="cv-halo"/><circle cx="${cx}" cy="${cy}" r="${ring}" class="cv-core"/><svg x="${cx - 25}" y="${cy - 25}" width="50" height="50" viewBox="0 0 32 32">${mark.replace(/^<svg[^>]*>|<\/svg>$/g, "")}</svg><text x="${cx}" y="${cy + ring + 30}" text-anchor="middle" class="cv-hubname">cass</text><text x="${cx}" y="${cy + ring + 47}" text-anchor="middle" class="cv-store">one archive · one index</text></g>`;
  const heads = `<text x="104" y="22" text-anchor="middle" class="cv-head">${agents.length} agents</text><text x="${cx}" y="22" text-anchor="middle" class="cv-head">indexed locally</text><text x="${cx + 196}" y="22" text-anchor="middle" class="cv-head">read it as</text><path d="M24 34H186M${cx - 70} 34H${cx + 70}M${cx + 140} 34H${W - 8}" class="cv-rule"/>`;
  const more = `<text x="258" y="${H - 14}" text-anchor="middle" class="cv-store">+${rest.length} more connectors</text>`;
  return `<svg class="cv" viewBox="0 0 ${W} ${H}" role="img" aria-labelledby="cv-title"><title id="cv-title">Diagram: the sessions of ${agents.length} coding agents, among them ${named
    .slice(0, 5)
    .map(([s]) => agent(s).name)
    .join(", ")}, flow into one local cass index, which you read as a terminal UI, robot JSON, an MCP server or HTML exports.</title><defs><radialGradient id="cv-glow"><stop offset="0" stop-color="#7aa2f7" stop-opacity=".34"/><stop offset=".55" stop-color="#7aa2f7" stop-opacity=".08"/><stop offset="1" stop-color="#7aa2f7" stop-opacity="0"/></radialGradient></defs>${heads}<g class="cv-flows">${flows}</g><g class="cv-pulses" aria-hidden="true">${pulses}</g>${dots}${labeled}${hub}${ends}${more}</svg>`;
}

/* ---------- Overview card illustrations (decorative; the card text says what they show) ---------- */

const svg = (body: string, cls = "") => `<svg class="il ${cls}" viewBox="0 0 400 190" aria-hidden="true" focusable="false">${body}</svg>`;

/** Sessions in four storage formats, into one archive. */
export function ilArchive() {
  const rows: [string, string][] = [
    ["JSONL", agent("claude_code").color],
    ["SQLite", agent("cursor").color],
    ["JSON", agent("gemini").color],
    ["Markdown", agent("aider").color],
  ];
  const chips = rows
    .map(([label, c], i) => {
      const y = 30 + i * 38;
      return `<rect x="24" y="${y}" width="112" height="26" rx="8" class="il-chip"/><circle cx="40" cy="${y + 13}" r="4.5" fill="${c}"/><text x="52" y="${y + 17.5}" class="il-mono">${label}</text><path d="M140 ${y + 13}C200 ${y + 13} 196 95 252 95" stroke="${c}" class="il-flow"/>`;
    })
    .join("");
  const db = `<g class="il-db"><path d="M256 52v86c0 9 26 16 58 16s58-7 58-16V52"/><ellipse cx="314" cy="52" rx="58" ry="15"/><path d="M256 81c0 9 26 16 58 16s58-7 58-16M256 110c0 9 26 16 58 16s58-7 58-16" class="il-band"/></g><text x="314" y="178" text-anchor="middle" class="il-mono dim">one archive</text>`;
  return svg(chips + db);
}

/** The opening lines of a real robot-mode response. */
export function ilRobot() {
  const out = JSON.parse(captured.replay.search.out) as { query: string; count: number; total_matches: number; budget: { elapsed_ms: number } };
  const lines: [string, string][] = [
    ["query", `"${out.query}"`],
    ["count", String(out.count)],
    ["total_matches", String(out.total_matches)],
    ["elapsed_ms", String(out.budget.elapsed_ms)],
  ];
  const body = lines
    .map(([k, v], i) => `<text x="44" y="${58 + i * 26}" class="il-mono"><tspan class="il-k">"${k}"</tspan>: <tspan class="${v.startsWith('"') ? "il-s" : "il-n"}">${escape(v)}</tspan>,</text>`)
    .join("");
  return svg(
    `<text x="24" y="34" class="il-mono il-brace">{</text>${body}<text x="24" y="172" class="il-mono il-brace">}</text><g class="il-exit"><rect x="282" y="40" width="94" height="30" rx="15"/><text x="329" y="60" text-anchor="middle" class="il-mono">exit 0</text></g><g class="il-exit warn"><rect x="282" y="80" width="94" height="30" rx="15"/><text x="329" y="100" text-anchor="middle" class="il-mono">exit 3</text></g><g class="il-exit info"><rect x="282" y="120" width="94" height="30" rx="15"/><text x="329" y="140" text-anchor="middle" class="il-mono">exit 7</text></g>`,
  );
}

/** Three machines syncing over SSH into the archive. */
export function ilFleet() {
  const laptop = (x: number, y: number) => `<rect x="${x}" y="${y}" width="46" height="30" rx="4" class="il-dev"/><path d="M${x - 8} ${y + 36}h62" class="il-devline"/>`;
  const desk = (x: number, y: number) => `<rect x="${x}" y="${y}" width="50" height="32" rx="4" class="il-dev"/><path d="M${x + 25} ${y + 32}v8M${x + 12} ${y + 41}h26" class="il-devline"/>`;
  const server = (x: number, y: number) => `<rect x="${x}" y="${y}" width="46" height="14" rx="3" class="il-dev"/><rect x="${x}" y="${y + 18}" width="46" height="14" rx="3" class="il-dev"/><circle cx="${x + 9}" cy="${y + 7}" r="2" class="il-led"/><circle cx="${x + 9}" cy="${y + 25}" r="2" class="il-led"/>`;
  const line = (x: number, y: number) => `<path d="M${x} ${y}C${x + 70} ${y} 220 95 270 95" class="il-ssh"/>`;
  return svg(
    `${laptop(34, 20)}${desk(32, 78)}${server(34, 138)}${line(96, 36)}${line(96, 96)}${line(96, 154)}<text x="176" y="58" class="il-mono dim">ssh · rsync</text><circle cx="306" cy="95" r="40" class="il-hub"/><text x="306" y="91" text-anchor="middle" class="il-mono">laptop</text><text x="306" y="107" text-anchor="middle" class="il-mono">desk · ci</text>`,
  );
}

/** Credentials replaced before anything reaches the index. */
export function ilRedact() {
  const rows: [string, number][] = [
    ["AWS key", 120],
    ["GitHub token", 96],
    ["Bearer header", 136],
  ];
  return svg(
    rows
      .map(([label, w], i) => {
        const y = 30 + i * 50;
        return `<text x="24" y="${y + 12}" class="il-mono dim">${label}</text><rect x="24" y="${y + 20}" width="${w}" height="10" rx="5" class="il-text"/><rect x="${32 + w}" y="${y + 14}" width="104" height="22" rx="6" class="il-red"/><text x="${84 + w}" y="${y + 29.5}" text-anchor="middle" class="il-mono il-redtext">[REDACTED]</text>`;
      })
      .join("") + `<g class="il-lock" transform="translate(330 70)"><rect x="0" y="22" width="44" height="36" rx="8"/><path d="M9 22v-8a13 13 0 0 1 26 0v8"/></g>`,
  );
}

/** The archive as the one thing that must survive; indexes rebuild from it. */
export function ilEngine() {
  return svg(
    `<rect x="40" y="22" width="200" height="34" rx="9" class="il-derived"/><text x="140" y="44" text-anchor="middle" class="il-mono">lexical index</text><rect x="40" y="66" width="200" height="34" rx="9" class="il-derived"/><text x="140" y="88" text-anchor="middle" class="il-mono">vectors</text><rect x="24" y="122" width="232" height="44" rx="10" class="il-source"/><text x="140" y="149" text-anchor="middle" class="il-mono il-strong">archive · SQLite</text><path d="M262 144c62 0 72-36 72-62s-14-50-86-56" class="il-rebuild"/><path d="m252 19-8 7 9 6" class="il-rebuild"/><text x="300" y="166" class="il-mono dim">rebuild</text>`,
  );
}
