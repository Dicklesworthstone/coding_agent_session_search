/** The home page's behavior: entrances, the chapter marker, tabs, zoom, and figures that load as they come near. */

const live = () => import("../figures/live");
const figures: Record<string, () => Promise<{ default: (root: HTMLElement) => void }>> = {
  // cass's engine in a worker: the hero's search and the query-language figure.
  live,
  grammar: live,
  formats: () => import("../figures/formats"),
  fusion: () => import("../figures/fusion"),
  replay: () => import("../figures/replay"),
  forgive: () => import("../figures/forgive"),
  pack: () => import("../figures/pack"),
  ranking: () => import("../figures/ranking"),
  mapping: () => import("../figures/mapping"),
  redact: () => import("../figures/redact"),
  recovery: () => import("../figures/recovery"),
};

async function mount(el: HTMLElement) {
  const load = figures[el.dataset.fig!];
  if (!load) return;
  try {
    (await load()).default(el);
    el.dataset.ready = "";
  } catch (error) {
    console.error(`Figure ${el.dataset.fig} did not start`, error);
    const note = document.createElement("p");
    note.className = "noscript";
    note.textContent = "This figure didn’t start. Reloading the page usually brings it back.";
    el.append(note);
  }
}

const near = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      near.unobserve(e.target);
      void mount(e.target as HTMLElement);
    }
  },
  { rootMargin: "900px 0px" },
);
for (const el of document.querySelectorAll<HTMLElement>("[data-fig]")) near.observe(el);

// On a slow network a fling outruns the browser's lazy-load distance (about 1250 px) and a screenshot
// shows its empty frame for up to a second. Once the reader scrolls, each one starts six screens ahead
// instead: the same srcset choice, fetched earlier. Readers who never scroll fetch nothing more.
const ahead = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      ahead.unobserve(e.target);
      (e.target as HTMLImageElement).loading = "eager";
    }
  },
  { rootMargin: "600% 0px" },
);
addEventListener("scroll", () => document.querySelectorAll("main img[loading=lazy]").forEach((img) => ahead.observe(img)), { once: true, passive: true });

const shown = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      shown.unobserve(e.target);
      e.target.classList.add("seen");
    }
  },
  { rootMargin: "0px 0px -6% 0px", threshold: 0.02 },
);
for (const el of document.querySelectorAll(".reveal, .fig")) shown.observe(el);

// The overview's diagram and the tour's pins animate forever; they pause while well off screen so they cost
// nothing there. The margin resumes them before any part comes into view.
const offscreen = new IntersectionObserver(
  (entries) => {
    for (const e of entries) e.target.toggleAttribute("data-offscreen", !e.isIntersecting);
  },
  { rootMargin: "50% 0px" },
);
for (const el of document.querySelectorAll(".ov-map, .tour-shot")) offscreen.observe(el);

// Marks the chapter being read in the header: the first one that straddles 42 % of the viewport height.
// No handler runs on scroll frames. Observers wake it when a chapter edge crosses 38 % or 46 % of the
// viewport; their roots reach far past the screen, so an edge that jumps past a line still counts. While
// an edge is within 8 % of the 42 % line it follows every scroll frame, so the exact test below decides
// there and observer rounding never does.
const spies = [...document.querySelectorAll<HTMLElement>("[data-spy]")];
const chapters = [...document.querySelectorAll<HTMLElement>("[data-chapter]")];
let current = "";
let queued = 0;
let following = false;
const wake = () => (queued ||= requestAnimationFrame(spy));
const spy = () => {
  queued = 0;
  const line = innerHeight * 0.42;
  const band = innerHeight * 0.08;
  let hit: HTMLElement | undefined;
  let close = false;
  for (const c of chapters) {
    const box = c.getBoundingClientRect();
    if (!hit && box.top <= line && box.bottom > line) hit = c;
    close ||= Math.abs(box.top - line) < band || Math.abs(box.bottom - line) < band;
  }
  if (close !== following) {
    following = close;
    if (following) addEventListener("scroll", wake, { passive: true });
    else removeEventListener("scroll", wake);
  }
  const id = hit?.dataset.chapter ?? "";
  if (id === current) return;
  current = id;
  for (const a of spies) {
    if (a.dataset.spy === id) a.setAttribute("aria-current", "true");
    else a.removeAttribute("aria-current");
  }
};
// A chapter enters or leaves a root that ends at a line as its top crosses it, one that starts there as its bottom does.
for (const at of [38, 46])
  for (const rootMargin of [`1000000px 0px ${at - 100}% 0px`, `${-at}% 0px 1000000px 0px`]) {
    const lines = new IntersectionObserver(wake, { rootMargin });
    for (const c of chapters) lines.observe(c);
  }
spy();

// Install tabs: arrow keys move between them, as the ARIA tabs pattern expects.
for (const root of document.querySelectorAll<HTMLElement>("[data-tabs]")) {
  const tabs = [...root.querySelectorAll<HTMLButtonElement>("[role=tab]")];
  const select = (tab: HTMLButtonElement, focus = false) => {
    for (const t of tabs) {
      const on = t === tab;
      t.setAttribute("aria-selected", String(on));
      t.tabIndex = on ? 0 : -1;
      document.getElementById(t.getAttribute("aria-controls")!)!.toggleAttribute("data-hidden", !on);
    }
    if (focus) tab.focus();
  };
  for (const t of tabs) {
    t.addEventListener("click", () => select(t));
    t.addEventListener("keydown", (e) => {
      const i = tabs.indexOf(t);
      const to = e.key === "ArrowRight" ? i + 1 : e.key === "ArrowLeft" ? i - 1 : e.key === "Home" ? 0 : e.key === "End" ? tabs.length - 1 : null;
      if (to === null) return;
      e.preventDefault();
      select(tabs[(to + tabs.length) % tabs.length]!, true);
    });
  }
  // Show the tab for the reader's platform first.
  const p = navigator.platform.toLowerCase();
  if (p.startsWith("win")) select(tabs.find((t) => t.id === "tab-windows") ?? tabs[0]!);
}

// On a phone, lists of cards become rows that scroll sideways (home.css). A row a keyboard could not
// otherwise reach into takes focus itself, so arrow keys scroll it; on wider screens it is a grid again.
const phone = matchMedia("(max-width: 639px)");
const swipeRows = [...document.querySelectorAll<HTMLElement>(".tour-key, .mcards, .keep, .fr, .nw2-gates, .pl, .ct")];
const markRows = () => {
  for (const row of swipeRows) {
    if (phone.matches) row.tabIndex = 0;
    else row.removeAttribute("tabindex");
  }
};
phone.addEventListener("change", markRows);
markRows();

// Screenshots open full size in a dialog; without scripts the link opens the image.
let viewer: HTMLDialogElement | undefined;
for (const a of document.querySelectorAll<HTMLAnchorElement>("[data-zoom]")) {
  a.addEventListener("click", (e) => {
    if (e.metaKey || e.ctrlKey || e.shiftKey || typeof HTMLDialogElement === "undefined") return;
    e.preventDefault();
    if (!viewer) {
      viewer = document.createElement("dialog");
      viewer.className = "viewer";
      // On a phone the image opens at a readable scale and pans (home.css sizes it from --nw, its own width).
      viewer.innerHTML = `<button type="button" class="viewer-close" aria-label="Close">Close</button><img alt=""><p class="viewer-hint" aria-hidden="true">Swipe to pan</p>`;
      viewer.addEventListener("click", (ev) => {
        if (ev.target === viewer || (ev.target as HTMLElement).closest(".viewer-close")) viewer!.close();
      });
      viewer.querySelector("img")!.addEventListener("load", (ev) => {
        const loaded = ev.target as HTMLImageElement;
        loaded.style.setProperty("--nw", `${loaded.naturalWidth}px`);
      });
      document.body.append(viewer);
    }
    const img = viewer.querySelector("img")!;
    img.src = a.href;
    // A cropped preview names its full image's contents separately.
    img.alt = a.dataset.alt ?? a.querySelector("img")?.alt ?? "";
    viewer.showModal();
    viewer.scrollTo(0, 0);
  });
}
