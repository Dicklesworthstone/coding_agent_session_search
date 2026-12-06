/**
 * The connectors figure shows real files and what cass's own code made of them: the files are the ones the
 * site's capture read, the page carries the engine's parse of the first one, a fresh engine (the browser's
 * path) parses every sample to exactly what the page draws, and what the page's connectors produce matches
 * what the cass binary stored from the same files.
 */
import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { loadEngine, type ConversationIn, type Engine } from "../../wasm/engine";
import { captured } from "../captured";
import { home } from "../home";
import { conversationHtml, FIRST, SAMPLE_ORDER, signature, type FormatSample } from "./formats-data";
import { live } from "./live-prerender";

const web = resolve(import.meta.dir, "../..");
let fresh: Engine;
const samples = live.formats.samples;
const corpus = JSON.parse(readFileSync(join(web, "src/demo-corpus.json"), "utf8")) as ConversationIn[];

beforeAll(async () => {
  fresh = await loadEngine(readFileSync(join(web, "wasm/pkg/engine.wasm")));
});

describe("the samples", () => {
  test("one per tab, eight parsed in the page and two as cass stored them", () => {
    expect(Object.keys(samples).sort()).toEqual([...SAMPLE_ORDER].sort());
    expect(SAMPLE_ORDER.filter((s) => samples[s]!.source === "captured").sort()).toEqual(["codex", "opencode"]);
  });

  test("are the files the site's capture read, byte for byte", () => {
    for (const [slug, shot] of Object.entries(captured.formats)) {
      const s = samples[slug]!;
      expect(`~/${s.files[0]!.path}`).toBe(shot.path);
      expect(s.files[0]!.text.trimEnd()).toBe(shot.raw);
    }
  });

  test("OpenCode's session is every file OpenCode wrote for it", () => {
    const s = samples.opencode!;
    const id = s.files[0]!.path.split("/").at(-1)!.replace(".json", "");
    // One file per message (cass stored each one), and the parts that hold their text and tool calls.
    expect(s.files.filter((f) => f.path.includes("/message/")).length).toBe(s.conversation.messages.length);
    expect(s.files.filter((f) => f.path.includes("/part/")).length).toBeGreaterThanOrEqual(s.conversation.messages.length);
    for (const f of s.files.slice(1)) expect(JSON.parse(f.text).sessionID).toBe(id);
  });

  test("what the page fetches is what it drew", () => {
    expect(JSON.parse(live.formats.json)).toEqual(JSON.parse(JSON.stringify(samples)));
  });
});

describe("parsed in the page", () => {
  const parsed = (s: FormatSample) => fresh.parse(s.files).conversations.filter((c) => c.agent === s.slug);

  test("a fresh engine draws every sample exactly as the build did", () => {
    for (const slug of SAMPLE_ORDER) {
      const s = samples[slug]!;
      if (s.source !== "live") continue;
      const found = parsed(s);
      expect(found).toHaveLength(1);
      expect(conversationHtml(found[0]!)).toBe(conversationHtml(s.conversation));
    }
  });

  test("the home page carries the first sample, with its signature", () => {
    const page = home((slug) => `/docs/#${slug}`);
    expect(page).toContain(`data-agent="${FIRST}" data-sig="${live.formats.first.sig}"`);
    expect(page).toContain(`<div class="nc" tabindex="0">${live.formats.first.html}</div>`);
    expect(live.formats.first.sig).toBe(signature(conversationHtml(samples[FIRST]!.conversation)));
  });

  test("the page's connectors produce the messages the cass binary stored from the same file", () => {
    for (const [slug, shot] of Object.entries(captured.formats)) {
      const s = samples[slug]!;
      if (s.source !== "live") continue;
      const stored = JSON.parse(shot.stored.out) as { message_index: number; role: string; content: string }[];
      const messages = parsed(s)[0]!.messages;
      expect(stored.map((m) => [m.role, m.content])).toEqual(messages.slice(0, stored.length).map((m) => [m.role, m.text]));
    }
  });

  test("an edited file is read again: the connector takes the new text", () => {
    const s = samples.claude_code!;
    const text = s.files[0]!.text.replace("Sync hangs forever", "Edited: sync hangs forever");
    const c = fresh.parse([{ path: s.files[0]!.path, text }]).conversations[0]!;
    expect(c.messages[0]!.text.startsWith("Edited: sync hangs forever")).toBe(true);
    expect(c.title?.startsWith("Edited:")).toBe(true);
  });
});

describe("as cass stored them", () => {
  test("Codex and OpenCode show cass's own export of those sessions", () => {
    for (const slug of ["codex", "opencode"]) {
      const s = samples[slug]!;
      const exported = corpus.find((c) => c.source_path === `~/${s.files[0]!.path}`)!;
      expect(s.conversation).toEqual(exported);
      expect(s.conversation.agent).toBe(slug);
    }
  });
});
