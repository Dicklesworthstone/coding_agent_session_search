const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];

function el(tag, attributes = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes))
    if (value !== undefined && value !== false) node.setAttribute(name, value === true ? "" : value);
  node.append(...children.filter((c) => c !== undefined));
  return node;
}
const SEARCH_ICON =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.6-3.6"/></svg>';
const COPY_ICON =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3"/></svg>';

/* ---------- Header ---------- */
const bar = $(".progress i");
// With scroll timelines the compositor moves the bar from the scroll offset (same fraction, and the
// timeline is inactive, so the bar stays at 0, when the page can't scroll); elsewhere scrolled() does.
const timed = !!bar && typeof ScrollTimeline === "function";
if (timed) bar.animate({ transform: ["scaleX(0)", "scaleX(1)"] }, { timeline: new ScrollTimeline({ source: document.documentElement }), fill: "both" });

/**
 * Calls `update` whenever scrolling may have changed what it shows, without a handler on every scroll
 * frame. Observers with the given root margins wake it as a target's edge crosses a line; the roots reach
 * far past the screen, so an edge that jumps past a line still counts. While `update` reports an edge near
 * its own line (between the observers' lines), it follows every scroll frame, so its exact test decides
 * there and observer rounding never does. It runs in an animation frame, as the scroll handlers did.
 */
function follow(update, targets, rootMargins) {
  let queued = 0;
  let near = false;
  const wake = () => (queued ||= requestAnimationFrame(run));
  function run() {
    queued = 0;
    const close = update();
    if (close === near) return;
    near = close;
    if (near) addEventListener("scroll", wake, { passive: true });
    else removeEventListener("scroll", wake);
  }
  for (const rootMargin of rootMargins) {
    const lines = new IntersectionObserver(wake, { rootMargin });
    for (const t of targets) lines.observe(t);
  }
  run();
}

if (bar && !timed) {
  // Without scroll timelines the bar is written on every scroll frame, and the header state with it.
  let queued = 0;
  const scrolled = () => {
    queued = 0;
    document.body.classList.toggle("scrolled", scrollY > 24);
    const room = document.documentElement.scrollHeight - innerHeight;
    bar.style.transform = `scaleX(${room > 0 ? Math.min(1, scrollY / room) : 0})`;
  };
  addEventListener("scroll", () => (queued ||= requestAnimationFrame(scrolled)), { passive: true });
  scrolled();
} else {
  // The page's top edge enters a root ending 20 % of a viewport above the screen once that much is scrolled;
  // above twice that, scroll frames decide.
  follow(() => (document.body.classList.toggle("scrolled", scrollY > 24), scrollY < innerHeight * 0.4), [document.documentElement], ["1000000px 0px -120% 0px"]);
}

const menu = $(".menu");
if (menu) {
  addEventListener("click", (event) => {
    if (menu.open && (!menu.contains(event.target) || event.target.closest("a"))) menu.open = false;
  });
  addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || !menu.open) return;
    menu.open = false;
    $("summary", menu).focus();
  });
}

/* ---------- Copy buttons ---------- */
async function copyText(button, text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const area = el("textarea", { readonly: true, style: "position:fixed;opacity:0" });
    area.value = text;
    document.body.append(area);
    area.select();
    document.execCommand("copy");
    area.remove();
  }
  const label = $("span", button);
  const before = label?.textContent;
  button.classList.add("done");
  if (label) label.textContent = "Copied";
  setTimeout(() => {
    button.classList.remove("done");
    if (label) label.textContent = before;
  }, 1600);
}
document.addEventListener("click", (event) => {
  const button = event.target.closest("[data-copy], [data-copy-target]");
  if (!button) return;
  const source = button.dataset.copyTarget ? $(button.dataset.copyTarget) : button.closest(".cmd, .code")?.querySelector("pre");
  if (source) copyText(button, source.textContent.replace(/\n$/, ""));
});
// Code blocks in the docs get a copy button too.
for (const block of $$(".code")) {
  const button = el("button", { type: "button", class: "copy", "aria-label": "Copy code", "data-copy": true });
  button.innerHTML = `${COPY_ICON}<span>Copy</span>`;
  block.append(button);
}

/* ---------- Docs: the section being read, in the table of contents ---------- */
const tocLinks = $$(".docs-toc .toc a");
if (tocLinks.length) {
  const targets = tocLinks.map((a) => document.getElementById(decodeURIComponent(a.hash.slice(1)))).filter(Boolean);
  // The last heading above 30 % of the viewport; observer lines at 26 % and 34 %.
  const mark = () => {
    let current = targets[0];
    let near = false;
    for (const t of targets) {
      const top = t.getBoundingClientRect().top;
      if (top < innerHeight * 0.3) current = t;
      near ||= Math.abs(top - innerHeight * 0.3) < innerHeight * 0.08;
    }
    for (const a of tocLinks) a.classList.toggle("on", a.hash === `#${current?.id}`);
    return near;
  };
  follow(mark, targets, ["1000000px 0px -74% 0px", "1000000px 0px -66% 0px"]);
}

/* ---------- Search engine (Pagefind) ---------- */
let engine;
let attempts = 0;
function pagefind() {
  engine ??= import(`/pagefind/pagefind.js${attempts ? `?r=${attempts}` : ""}`).then(async (module) => {
    await module.options({ excerptLength: 22 });
    await module.init();
    return module;
  });
  return engine;
}
async function find(term) {
  try {
    const module = await pagefind();
    const response = await module.search(term);
    return response.results;
  } catch (error) {
    engine = undefined;
    attempts++;
    throw error;
  }
}
async function load(results, from, to) {
  try {
    return await Promise.all(results.slice(from, to).map((r) => r.data()));
  } catch (error) {
    engine = undefined;
    attempts++;
    throw error;
  }
}
let headings;
const jumps = () =>
  (headings ??= fetch("/jump.json")
    .then((r) => (r.ok ? r.json() : Promise.reject(Error(r.statusText))))
    .catch(() => {
      headings = undefined;
      return { sections: [] };
    }));
/** Docs pages and sections whose titles contain the term. */
async function direct(term, limit) {
  const { sections } = await jumps();
  const clean = term.toLowerCase().trim();
  if (clean.length < 2) return [];
  const scored = [];
  for (const [where, title, url] of sections) {
    const t = title.toLowerCase();
    const score = t === clean ? 4 : t.startsWith(clean) ? 3 : t.split(/\W+/).some((w) => w.startsWith(clean)) ? 2 : t.includes(clean) ? 1 : 0;
    if (score) scored.push({ score: score + 1 / title.length + (url.includes("#") ? 0 : 0.5), where, title, url });
  }
  return scored.sort((a, b) => b.score - a.score).slice(0, limit);
}
function excerpt(html) {
  const fragment = document.createDocumentFragment();
  const decoder = document.createElement("textarea");
  let parent = fragment;
  for (const part of html.split(/(<\/?mark>)/i)) {
    if (part === "<mark>") {
      parent = document.createElement("mark");
      fragment.append(parent);
    } else if (part === "</mark>") parent = fragment;
    else {
      decoder.innerHTML = part.replaceAll("<", "&lt;").replaceAll(">", "&gt;");
      parent.append(document.createTextNode(decoder.value));
    }
  }
  return fragment;
}
/** The section of a page that matches best: one whose heading holds the words, else the one with the most matches. */
function bestSection(doc, term) {
  const subs = doc.sub_results ?? [];
  const words = term.toLowerCase().split(/\s+/).filter(Boolean);
  const titled = subs.find((s) => words.every((w) => s.title?.toLowerCase().includes(w)));
  return titled ?? [...subs].sort((a, b) => (b.locations?.length ?? 0) - (a.locations?.length ?? 0))[0];
}
function hit(doc, term = "") {
  const best = bestSection(doc, term);
  const heading = best?.title && best.title !== doc.meta.title ? best.title : doc.meta.title;
  const text = el("p");
  text.append(excerpt(best?.excerpt || doc.excerpt));
  const page = (doc.meta.title || "").replace(/ · cass$/, "");
  return el("a", { class: "hit", href: best?.url || doc.url }, el("span", { class: "where" }, el("b", {}, "Docs"), el("span", {}, page)), el("strong", {}, heading.replace(/ · cass$/, "")), text);
}
const jump = (j) => el("a", { class: "hit", href: j.url }, el("span", { class: "where" }, el("b", {}, "Section"), el("span", {}, j.where)), el("strong", {}, j.title));
/** Direct section jumps first, then full-text hits that do not point at a section already listed. */
function merge(sections, docs, term) {
  const seen = new Set(sections.map((s) => s.url));
  const rest = docs.map((d) => hit(d, term)).filter((a) => !seen.has(new URL(a.href).pathname + new URL(a.href).hash));
  return [...sections.map(jump), ...rest];
}
function failure(retry) {
  const again = el("button", { type: "button", class: "btn sm go" }, "Try again");
  again.addEventListener("click", retry);
  return el("div", { class: "note" }, el("p", {}, "The search index could not be loaded."), el("div", { class: "btnrow" }, again));
}

/* ---------- Palette ---------- */
let palette;
function buildPalette() {
  const input = el("input", {
    type: "search",
    "aria-label": "Search the docs",
    role: "combobox",
    "aria-expanded": "true",
    "aria-controls": "palette-hits",
    "aria-autocomplete": "list",
    placeholder: "Search the docs: exit codes, path mappings, --robot-meta…",
    autocomplete: "off",
    spellcheck: "false",
    maxlength: "240",
  });
  const hits = el("div", { class: "hits", id: "palette-hits", role: "listbox", "aria-label": "Results" });
  const q = el("div", { class: "q" });
  q.innerHTML = SEARCH_ICON;
  q.append(input);
  const close = el("button", { type: "button", class: "esc", "aria-label": "Close search" }, matchMedia("(hover: none)").matches ? "Close" : "Esc");
  q.append(close);
  const key = (k, what) => el("span", {}, el("kbd", {}, k), ` ${what}`);
  const all = el("a", { href: "/search/" }, "All results");
  const dialog = el("dialog", { class: "palette", "aria-label": "Search the docs" }, q, hits, el("div", { class: "keys" }, key("↑ ↓", "choose"), key("↵", "open"), all));
  document.body.append(dialog);
  let revision = 0;
  let timer = 0;
  let active = -1;
  const options = () => $$(".hit", hits);
  const choose = (i) => {
    const list = options();
    if (!list.length) return;
    active = (i + list.length) % list.length;
    list.forEach((o, j) => o.setAttribute("aria-selected", String(j === active)));
    input.setAttribute("aria-activedescendant", list[active].id);
    list[active].scrollIntoView({ block: "nearest" });
  };
  const show = (nodes) => {
    hits.replaceChildren(...nodes);
    options().forEach((o, i) => {
      o.id = `hit-${i}`;
      o.setAttribute("role", "option");
    });
    active = -1;
    input.removeAttribute("aria-activedescendant");
    if (options().length) choose(0);
  };
  const run = async () => {
    const term = input.value.trim();
    const mine = ++revision;
    all.href = term ? `/search/?q=${encodeURIComponent(term)}` : "/search/";
    if (!term) return show([el("p", { class: "note" }, "Search every page of the cass documentation.")]);
    try {
      const [sections, results] = await Promise.all([direct(term, 3), find(term)]);
      const docs = await load(results, 0, 7);
      if (mine !== revision) return;
      const nodes = merge(sections, docs, term);
      show(nodes.length ? nodes : [el("p", { class: "note" }, `Nothing matches “${term}”.`)]);
    } catch {
      if (mine === revision) show([failure(run)]);
    }
  };
  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(run, 90);
  });
  input.addEventListener("keydown", (event) => {
    // A search field spends the first Escape on clearing itself; here Escape always closes.
    if (event.key === "Escape") (event.preventDefault(), dialog.close());
    else if (event.key === "ArrowDown") (event.preventDefault(), choose(active + 1));
    else if (event.key === "ArrowUp") (event.preventDefault(), choose(active - 1));
    else if (event.key === "Enter") {
      const target = options()[active];
      if (target) (event.preventDefault(), (location.href = target.href), dialog.close());
    }
  });
  close.addEventListener("click", () => dialog.close());
  dialog.addEventListener("click", (event) => {
    if (event.target === dialog) dialog.close();
    if (event.target.closest(".hit")) dialog.close();
  });
  return { dialog, input, run };
}
function openPalette() {
  palette ??= buildPalette();
  palette.dialog.showModal();
  palette.input.select();
  void palette.run();
}
for (const trigger of $$("[data-palette]"))
  trigger.addEventListener("click", (event) => {
    // Without <dialog> support, the link goes to the search page as it would without scripts.
    if (event.metaKey || event.ctrlKey || event.shiftKey || typeof HTMLDialogElement === "undefined") return;
    event.preventDefault();
    openPalette();
  });
addEventListener("keydown", (event) => {
  const typing = event.target.closest?.("input, textarea, select, [contenteditable]");
  if (typing || event.metaKey || event.ctrlKey || event.altKey) return;
  if (event.key !== "/" || palette?.dialog.open) return;
  event.preventDefault();
  // The search page has its own box; elsewhere open the palette, or go to the search page without <dialog>.
  const box = $("[data-searchpage] input");
  if (box) box.focus();
  else if (typeof HTMLDialogElement === "undefined") location.href = "/search/";
  else openPalette();
});

/* ---------- Search page ---------- */
const form = $("[data-searchpage]");
if (form) {
  const input = $("input", form);
  const out = $("[data-results]");
  let revision = 0;
  let timer = 0;
  const run = async () => {
    const term = input.value.trim();
    const mine = ++revision;
    history.replaceState(null, "", term ? `?q=${encodeURIComponent(term)}` : location.pathname);
    if (!term) return out.replaceChildren(el("p", { class: "muted" }, "Type to search every page of the docs."));
    try {
      const [sections, results] = await Promise.all([direct(term, 5), find(term)]);
      const docs = await load(results, 0, 20);
      if (mine !== revision) return;
      const nodes = merge(sections, docs, term);
      out.replaceChildren(...(nodes.length ? nodes : [el("p", { class: "muted" }, `Nothing matches “${term}”.`)]));
    } catch {
      if (mine === revision) out.replaceChildren(failure(run));
    }
  };
  form.addEventListener("submit", (event) => (event.preventDefault(), run()));
  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(run, 120);
  });
  const initial = new URLSearchParams(location.search).get("q");
  if (initial) input.value = initial;
  input.focus();
  void run();
}
