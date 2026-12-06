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
/** How long the recorded search took, as cass reported it. */
const searchMs = (JSON.parse(r.search.out) as { budget: { elapsed_ms: number } }).budget.elapsed_ms;
export const steps: Step[] = [
  {
    ...r.triage,
    title: "Check readiness",
    why: "One read-only call reports the archive's health and the commands it recommends next, so the agent knows where it stands before it searches.",
  },
  {
    ...r.search,
    title: "Search",
    why: `Answered in ${searchMs} ms. Minimal fields return only what the next command needs: the file, the line, the agent and the conversation. total_matches says how many more there are.`,
  },
  {
    ...r.view,
    title: "Read around a hit",
    why: "view reads the messages around a hit from cass's own archive, so it works even after the agent that wrote the session has pruned its log.",
  },
  {
    ...r.pack,
    title: "Build a handoff",
    why: "A pack is a token-bounded set of cited excerpts. The search mode it ran, what it left out, trust tiers and warnings all come back as fields an agent can branch on.",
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
