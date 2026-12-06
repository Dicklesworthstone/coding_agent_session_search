/** Pieces of HTML that every page shares. */

export const escape = (s: string) =>
  s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");

/** Where a heading of the README is published: a slug of its title, resolved by the docs build. */
export type Refs = (slug: string) => string;

/** The small tag on a figure: whether it computes live in the page, or replays output captured from the cass binary. */
export type Kind = "live" | "real";
const KIND: Record<Kind, string> = { live: "Interactive", real: "Real output" };

const ICONS = {
  search: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.6-3.6"/>',
  down: '<path d="M12 5v14M6 13l6 6 6-6"/>',
  right: '<path d="M5 12h14M13 6l6 6-6 6"/>',
  left: '<path d="M19 12H5M11 6l-6 6 6 6"/>',
  out: '<path d="M8 6h10v10M18 6 6 18"/>',
  pause: '<path d="M9 5v14M15 5v14"/>',
  play: '<path d="M8 5.5v13l10.5-6.5z"/>',
  redo: '<path d="M4 12a8 8 0 1 0 2.6-5.9M4 4v5h5"/>',
  menu: '<path d="M4 8h16M4 16h16"/>',
  copy: '<rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3"/>',
  check: '<path d="m5 12.5 4.5 4.5L19 7.5"/>',
  star: '<path d="m12 3.6 2.6 5.3 5.8.8-4.2 4.1 1 5.8-5.2-2.7-5.2 2.7 1-5.8-4.2-4.1 5.8-.8z"/>',
  book: '<path d="M4 5a2 2 0 0 1 2-2h13v15H6a2 2 0 0 0-2 2zM4 19a2 2 0 0 0 2 2h13v-3"/>',
  terminal: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="m7 9 3 3-3 3M12 15h5"/>',
  archive: '<path d="M4 5h16v4H4zM5 9v10h14V9M10 13h4"/>',
  robot: '<rect x="5" y="8" width="14" height="11" rx="3"/><path d="M12 4v4M9 13h.01M15 13h.01M9 16.5h6"/>',
  fleet: '<rect x="3" y="4" width="8" height="6" rx="1.5"/><rect x="13" y="4" width="8" height="6" rx="1.5"/><rect x="8" y="14" width="8" height="6" rx="1.5"/><path d="M7 10v2h10v-2M12 12v2"/>',
  lock: '<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>',
  engine: '<circle cx="12" cy="12" r="3.2"/><path d="M12 3v3M12 18v3M3 12h3M18 12h3M5.6 5.6l2.1 2.1M16.3 16.3l2.1 2.1M18.4 5.6l-2.1 2.1M7.7 16.3l-2.1 2.1"/>',
  download: '<path d="M12 4v11M7 10l5 5 5-5M5 19h14"/>',
  zoom: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.6-3.6M11 8v6M8 11h6"/>',
  close: '<path d="M6 6l12 12M18 6 6 18"/>',
} as const;
export type IconName = keyof typeof ICONS;

// 16 × 16 unless a stylesheet sizes it: an icon with no rule must not grow to its container's width.
export const icon = (name: IconName) =>
  `<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICONS[name]}</svg>`;

/** A big number with its unit set small, so "< 60 ms" stays on one line: `< 60<small>ms</small>`. */
export const quantity = (v: string) => escape(v).replace(/ (ms|s|min|KiB|MB)$/, "<small>$1</small>");

/** A heading with one phrase picked out: `One index for *every machine*.` */
export const title = (s: string) => escape(s).replace(/\*(.+?)\*/g, '<em class="g">$1</em>');

/** Inline copy: `code`, **bold** and [links](url). Links to `#slug` resolve to the docs. */
export const copy = (s: string, ref?: Refs) =>
  escape(s)
    .replace(/`(.+?)`/g, "<code>$1</code>")
    .replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>")
    .replace(/\[(.+?)\]\((.+?)\)/g, (_, text, to: string) => {
      const href = to.startsWith("#") ? ref!(to.slice(1)) : to;
      return `<a class="txt" href="${href}">${text}</a>`;
    });

export interface Chapter {
  /** Its place on the home page, shown as the opener's numeral. */
  n: number;
  id: string;
  label: string;
  short: string;
  icon: IconName;
  colour: string;
  title: string;
  thesis: string;
  sections: [id: string, label: string][];
  /** Three or four numbers that sum the chapter up, shown under its opener. */
  glance: [value: string, label: string][];
}

export const chapterOpen = (c: Chapter) => `
<div class="chapter" data-chapter="${c.id}" style="--chapter:${c.colour}">
<section class="opener" aria-labelledby="${c.id}-title"><div class="wrap" id="${c.id}"><span class="numeral" aria-hidden="true">${String(c.n).padStart(2, "0")}</span><div class="reveal">
<p class="kick"><span class="dot on" aria-hidden="true"></span><span class="kick-n">${String(c.n).padStart(2, "0")}</span>${escape(c.label)}</p>
<h2 class="d2" id="${c.id}-title">${title(c.title)}</h2><p class="lede">${escape(c.thesis)}</p>
<ul class="opener-index">${c.sections.map(([id, label]) => `<li><a href="#${id}">${escape(label)}</a></li>`).join("")}</ul></div>
<dl class="glance reveal">${c.glance.map(([v, l]) => `<div><dt>${escape(l)}</dt><dd>${quantity(v)}</dd></div>`).join("")}</dl></div></section>`;
export const chapterClose = "</div>";

export function section(o: {
  id: string;
  eyebrow: string;
  title: string;
  kicker?: string;
  /** A link into the docs: what it says, and the README heading it opens. */
  more?: [text: string, slug: string];
  body: string;
  layout?: "wide" | "split";
  ref: Refs;
}) {
  const head = `<p class="kick small"><span class="dot on" aria-hidden="true"></span>${escape(o.eyebrow)}</p><h3 class="d3" id="${o.id}-title">${title(o.title)}</h3>`;
  const more = o.more ? `<a class="more" href="${o.ref(o.more[1])}">${escape(o.more[0])}${icon("right")}</a>` : "";
  const kicker = o.kicker ? `<p class="kicker">${copy(o.kicker, o.ref)}</p>` : "";
  return o.layout === "split"
    ? `<section class="sec split" id="${o.id}" aria-labelledby="${o.id}-title"><div class="wrap split-grid"><div class="sec-head reveal">${head}${kicker}${more}</div><div class="sec-body">${o.body}</div></div></section>`
    : `<section class="sec" id="${o.id}" aria-labelledby="${o.id}-title"><div class="wrap"><div class="sec-head wide reveal"><div>${head}${kicker}</div>${more}</div><div class="sec-body">${o.body}</div></div></section>`;
}

/** A row of short facts: a value, set large, over what it measures. */
export const specs = (items: [value: string, label: string][]) =>
  `<dl class="specs reveal">${items.map(([v, l]) => `<div><dt>${escape(l)}</dt><dd>${quantity(v)}</dd></div>`).join("")}</dl>`;

/** Short labels in a row, such as the kinds of credential a rule covers. */
export const chips = (items: string[], label?: string) =>
  `<ul class="chips reveal"${label ? ` aria-label="${escape(label)}"` : ""}>${items.map((t) => `<li>${escape(t)}</li>`).join("")}</ul>`;

/**
 * A figure: one line saying what to do with it, the thing itself, and a footnote where one helps.
 * `badge` replaces the kind's tag, e.g. with the live engine's badge (figures/live-prerender.ts).
 */
export function figure(o: { name: string; todo: string; kind?: Kind; badge?: string; note?: string; body: string; className?: string; ref?: Refs }) {
  const tag = o.badge ?? (o.kind ? `<span class="tagged ${o.kind}">${KIND[o.kind]}</span>` : "");
  return `<figure class="fig reveal ${o.className ?? ""}" id="fig-${o.name}" data-fig="${o.name}">
<header class="fig-head"><p class="todo">${escape(o.todo)}</p>${tag}</header>
<div class="fig-body">${o.body}</div>${o.note ? `<figcaption class="fig-foot">${copy(o.note, o.ref)}</figcaption>` : ""}</figure>`;
}

export const seg = (name: string, label: string, options: [value: string, text: string][], on: string) =>
  `<div class="seg" role="group" aria-label="${escape(label)}" data-seg="${name}">${options
    .map(([v, text]) => `<button type="button" data-v="${escape(v)}" aria-pressed="${v === on}">${escape(text)}</button>`)
    .join("")}</div>`;

export const range = (name: string, label: string, min: number, max: number, step: number, value: number, shown: string) =>
  `<label class="range" data-range="${name}"><span><b>${escape(label)}</b><output>${escape(shown)}</output></span><input type="range" min="${min}" max="${max}" step="${step}" value="${value}" style="--p:${((value - min) / (max - min)) * 100}%"></label>`;

export const toggle = (name: string, label: string, on = false) =>
  `<button type="button" class="toggle" data-toggle="${name}" aria-pressed="${on}"><i aria-hidden="true"></i>${escape(label)}</button>`;

/** A command and its real output (see captured.ts), as a terminal shows them. */
export const terminal = (s: { cmd: string; out: string; exit: number }, label = "terminal") =>
  `<div class="term"><div class="term-bar"><span>${escape(label)}</span><span class="exit${s.exit ? " bad" : ""}" data-exit>exit ${s.exit}</span></div><pre class="term-body" tabindex="0" data-term>${termBody(s.cmd, s.out)}</pre></div>`;
/** The inside of a terminal: the prompt and command, then the output. */
export const termBody = (cmd: string, out: string) =>
  `<span class="ps">$</span> <span class="cmd-text">${escape(cmd)}</span>\n<span class="out">${escape(out)}</span>`;

/** A command a reader may want to paste, with a copy button that site.js wires up. */
export const cmd = (text: string, label?: string) =>
  `<div class="cmd">${label ? `<span class="cmd-label">${escape(label)}</span>` : ""}<pre tabindex="0"><code>${escape(text)}</code></pre><button type="button" class="copy" data-copy aria-label="Copy command">${icon("copy")}<span>Copy</span></button></div>`;

const ONES = "zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen".split(" ");
const TENS = "twenty thirty forty fifty sixty seventy eighty ninety".split(" ");
/** 35 as "thirty-five", so counts read from the repository can open a heading. */
export function spell(n: number, capital = false) {
  if (!Number.isInteger(n) || n < 0 || n > 99) return String(n);
  const s = n < 20 ? ONES[n]! : `${TENS[Math.floor(n / 10) - 2]}${n % 10 ? `-${ONES[n % 10]}` : ""}`;
  return capital ? s[0]!.toUpperCase() + s.slice(1) : s;
}
