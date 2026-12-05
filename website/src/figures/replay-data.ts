/**
 * An agent's session with cass, step by step. Every command and output is real,
 * recorded by capture/capture.ts; only the titles and explanations are written here.
 */
import { captured, type Shot } from "../captured";

export interface Step extends Shot {
  title: string;
  why: string;
}

const r = captured.replay;
export const steps: Step[] = [
  {
    ...r.triage,
    title: "Check readiness",
    why: "One read-only call says whether the index is ready and what to run next. This archive has no semantic model, so cass suggests lexical search while it stays optional.",
  },
  {
    ...r.search,
    title: "Search",
    why: "Minimal fields return only what the next command needs: the file, the line, the agent and the conversation. total_matches says how many more there are.",
  },
  {
    ...r.view,
    title: "Read around a hit",
    why: "view fetches the messages around a hit from the archive, so it still works after the agent that wrote the session has pruned its log.",
  },
  {
    ...r.pack,
    title: "Build a handoff",
    why: "A pack is a bounded set of cited excerpts. Its realized mode, omissions, trust tiers and warnings come back as fields an agent can branch on.",
  },
  {
    ...r.error,
    title: "Recover from an error",
    why: "On a machine with no index yet, the error is one JSON envelope on stderr: a code, a stable kebab-case kind, a hint naming the fix, and whether a retry can help.",
  },
  {
    ...r.capabilities,
    title: "Learn the rest",
    why: "cass describes itself. capabilities lists the commands, workflows, exit codes, settings and connectors, so an agent never has to read a web page to use it.",
  },
];
