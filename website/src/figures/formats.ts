/**
 * The connectors figure: pick an agent and see its session file as written beside the conversation cass's
 * connector made of it. For every agent whose connector runs in the page's engine, the conversation is parsed
 * again in the reader's browser (client/runtime.ts), and the file can be edited to watch the connector re-read
 * it. Codex and OpenCode show what cass stored at capture time.
 *
 * The page arrives with the first agent drawn by the build's engine (figures/live-prerender.ts). When the
 * engine starts it parses that file again; equal markup leaves the figure exactly as it is.
 */
import type { ParseReply } from "../../wasm/engine";
import { call, start, warmOn, warmWhenIdle, watch } from "../client/runtime";
import { escape } from "../parts";
import { conversationHtml, fileHtml, formatsReadout, sampleHtml, signature, type FormatSample, type SampleFile } from "./formats-data";
import { $, $$, calm, press } from "./lib";
import { fmtMs } from "./live-data";

/** Replaced by src/build.ts (Bun.build `define`) with the samples' fingerprinted address. */
declare const CASS_FORMAT_SAMPLES: string | undefined;
const SAMPLES = typeof CASS_FORMAT_SAMPLES === "string" ? CASS_FORMAT_SAMPLES : "";

export default function mount(root: HTMLElement) {
  const box = $("[data-fmx]", root);
  const panel = $("[data-fmx-panel]", box);
  const read = $("[data-fmx-read]", box);
  const msText = $("[data-ms-text]", box);
  const status = $("[data-status]", box);
  const tabs = $$<HTMLButtonElement>(".fmx-tabs [data-agent]", box);
  const version = box.dataset.version ?? "cass";
  let agent = box.dataset.agent!;
  /** The signature of the conversation on screen: the build's to begin with. */
  let shown = box.dataset.sig ?? "";
  let live = false;
  /** The files as the reader left them, by agent: edits survive switching tabs. */
  const edited = new Map<string, SampleFile[]>();
  let samples: Promise<Record<string, FormatSample>> | undefined;
  const load = () =>
    (samples ??= fetch(SAMPLES).then((r) => {
      if (!r.ok) throw new Error(`${SAMPLES}: HTTP ${r.status}`);
      return r.json() as Promise<Record<string, FormatSample>>;
    }));

  const say = (text: string) => (status.textContent = text);

  function showConversation(html: string) {
    const sig = signature(html);
    if (sig === shown) return;
    const nc = $(".nc", panel);
    nc.innerHTML = html;
    shown = sig;
    // A brief glow says the record was just rebuilt (after an edit, or a new agent's parse).
    if (!calm()) nc.animate([{ boxShadow: "inset 0 0 0 2px rgba(158, 206, 106, 0.55)" }, { boxShadow: "inset 0 0 0 2px rgba(158, 206, 106, 0)" }], { duration: 700, easing: "ease-out" });
  }

  /** Parses the agent's files in the reader's engine and draws what its connector made of them. */
  let pending = 0;
  async function parse(s: FormatSample) {
    if (s.source !== "live") return;
    if (!live) {
      void start().catch(() => {});
      return;
    }
    const files = edited.get(s.slug) ?? s.files;
    const ticket = ++pending;
    let r: ParseReply;
    try {
      r = await call("parse", files);
    } catch (error) {
      console.warn("parse failed", error);
      return;
    }
    if (ticket !== pending || agent !== s.slug) return;
    const found = r.conversations.filter((c) => c.agent === s.slug);
    const c = found[0];
    showConversation(
      c
        ? conversationHtml(c)
        : `<p class="nc-empty">The <code>${escape(s.connector ?? s.slug)}</code> connector found no conversation in ${files.length === 1 ? "this file" : "these files"}. Each record it cannot read is skipped, as cass skips it.</p>`,
    );
    read.innerHTML = c ? formatsReadout({ ...s, files, conversation: c }) : `<span><b>${files.length}</b> ${files.length === 1 ? "file" : "files"} in</span><span><b>0</b> conversations out</span>`;
    const ms = r.connectors.find((x) => x.slug === s.connector)?.ms ?? r.ms.total;
    msText.innerHTML = `<code>${escape(s.connector ?? s.slug)}</code> read it in <b>${fmtMs(ms)}</b>`;
    say(c ? `${s.connector} connector: ${c.messages.length} messages` : `${s.connector} connector: no conversation`);
  }

  /** Switches to an agent's sample: the build's drawing first, then the reader's engine. */
  async function pick(slug: string) {
    if (slug === agent) return;
    agent = slug;
    box.dataset.agent = slug;
    press(tabs, tabs.find((t) => t.dataset.agent === slug));
    let all: Record<string, FormatSample>;
    try {
      all = await load();
    } catch (error) {
      console.warn("samples did not load", error);
      return;
    }
    if (agent !== slug) return;
    const s = all[slug]!;
    const files = edited.get(slug);
    panel.innerHTML = sampleHtml(files ? { ...s, files } : s, version);
    shown = signature(conversationHtml(s.conversation));
    read.innerHTML = formatsReadout(s);
    msText.textContent = s.source === "live" ? (live ? "Parsing…" : "Live on first pick") : `Stored by ${version}`;
    if (files) void parse(s);
    else if (s.source === "live") void parse(s);
    else say(`${s.slug}: as ${version} stored it`);
  }

  for (const t of tabs) t.addEventListener("click", () => void pick(t.dataset.agent!));
  // The overview above the figure links its sample agents here.
  for (const a of document.querySelectorAll<HTMLAnchorElement>("[data-pick-agent]")) a.addEventListener("click", () => void pick(a.dataset.pickAgent!));

  /** Editing: the first file becomes plain, editable text; every change is parsed again. */
  let typing = 0;
  panel.addEventListener("click", async (e) => {
    const button = (e.target as HTMLElement).closest<HTMLButtonElement>("[data-edit]");
    if (!button) return;
    const s = (await load())[agent]!;
    const files = edited.get(agent) ?? s.files;
    const code = $<HTMLElement>(".fp-files .fd code", panel);
    const editing = button.getAttribute("aria-pressed") !== "true";
    button.setAttribute("aria-pressed", String(editing));
    button.textContent = editing ? "Done" : "Edit the file";
    const details = code.closest("details")!;
    details.open = true;
    if (editing) {
      code.textContent = files[0]!.text;
      code.setAttribute("contenteditable", "plaintext-only");
      code.setAttribute("spellcheck", "false");
      code.setAttribute("aria-label", `${files[0]!.path}, editable`);
      code.focus();
      void start().catch(() => {});
    } else {
      // Back to the coloured view of whatever the reader wrote.
      details.outerHTML = fileHtml(files[0]!, true, files.length > 1);
    }
  });
  panel.addEventListener("input", (e) => {
    const code = (e.target as HTMLElement).closest<HTMLElement>("code[contenteditable]");
    if (!code) return;
    clearTimeout(typing);
    typing = window.setTimeout(async () => {
      const s = (await load())[agent]!;
      const files = [...(edited.get(agent) ?? s.files)];
      files[0] = { path: files[0]!.path, text: code.textContent ?? "" };
      edited.set(agent, files);
      void parse(s);
    }, 120);
  });

  watch((state) => {
    box.dataset.state = state;
    if (state === "loading") msText.textContent = "Starting cass…";
    if (state === "failed") msText.textContent = "Needs a newer browser";
    if (state === "live" && !live) {
      live = true;
      // The build's drawing, parsed again: the figure stays as it is, and the timing is the reader's own.
      void load().then((all) => parse(all[agent]!), () => {});
    }
  });
  warmOn(box);
  warmWhenIdle();
}
