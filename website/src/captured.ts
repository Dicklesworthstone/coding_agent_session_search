/**
 * Real output of the cass binary, recorded by `bun run capture` (capture/capture.ts)
 * against a sample archive. Everything the site shows as terminal output comes from here.
 */
import data from "./captured.json";

/** One command as a reader would type it, and what cass printed. */
export interface Shot {
  cmd: string;
  out: string;
  exit: number;
}

interface Captured {
  version: string;
  captured: string;
  /** What the sample archive holds; `agents` counts its sessions by connector. */
  archive: { conversations: number; messages: number; agents: Record<string, number> };
  replay: Record<"triage" | "search" | "view" | "pack" | "error" | "capabilities", Shot>;
  fallback: Shot;
  semanticError: Shot;
  exportHtml: Shot;
  corrections: { label: string; cmd: string; notes: string[]; exit: number }[];
  formats: Record<string, { path: string; raw: string; stored: Shot }>;
}

export const captured = data as Captured;

/** The line every captured figure carries, so no one mistakes it for a mock-up. */
export const provenance = `Real output of ${captured.version}, captured ${captured.captured} on a sample archive of ${captured.archive.conversations} sessions from ${Object.keys(captured.archive.agents).length} coding agents, written for this site. The sample home directory shows as ~.`;
