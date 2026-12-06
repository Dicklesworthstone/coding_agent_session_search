/**
 * What cass does in each failure, as the README's recovery tables describe it.
 * Where the sample archive can reproduce the case, the output shown is real
 * (capture/capture.ts); elsewhere the figure states the documented result in words.
 */
import { captured, type Shot } from "../captured";
import { escape, terminal } from "../parts";

export interface Scenario {
  id: string;
  label: string;
  detect: string;
  does: string[];
  /** Real output for this case, when it was captured. */
  shot?: Shot;
  /** Otherwise, what the caller gets, in words. */
  says?: string;
}

export const scenarios: Scenario[] = [
  {
    id: "first",
    label: "First run",
    detect: "No archive and no index in the data directory.",
    does: [
      "The TUI starts a detached, low-priority cass index --full and shows its progress in the status line.",
      "Search goes live as soon as the first index is published, without a restart.",
      "A robot search gets an error that names the fix.",
    ],
    shot: captured.replay.error,
  },
  {
    id: "small",
    label: "Index gone, small archive",
    detect: "No usable lexical index, and the database plus WAL is under 1 GiB.",
    does: ["The search rebuilds the index from SQLite inline, then answers.", "Nothing in the archive changes: the index is derived data."],
    says: "Ordinary results, exit 0, after a short wait.",
  },
  {
    id: "large",
    label: "Index gone, large archive",
    detect: "No usable lexical index, and the archive is over the inline repair budget.",
    does: [
      "The search hands the rebuild to a detached cass index --full --background in its own process group, out of reach of the caller's timeout.",
      "It answers at once, and the hint names the rebuild's pid, so the agent waits for it instead of starting another.",
      "The next search after the publish gets ordinary results.",
    ],
    says: "Exit 5, kind maintenance-required, retryable, with the background rebuild's pid in the hint.",
  },
  {
    id: "busy",
    label: "Rebuild in progress",
    detect: "A rebuild holds index-run.lock and no searchable generation exists yet.",
    does: ["Robot callers get an immediate busy answer instead of a hang.", "A person running cass search waits up to 30 seconds for the new index to publish."],
    says: "Exit 7, kind index-busy, retryable, with how many conversations the rebuild has processed so far.",
  },
  {
    id: "schema",
    label: "Upgrade changed the schema",
    detect: "The index's schema_hash.json differs from the running build.",
    does: ["The old index is set aside and a new one is built from SQLite in scratch space.", "It is published with one atomic swap; readers see the old index or the new one, never a mix."],
    says: "cass status --json reports the rebuild and its recommended action until the new index is published.",
  },
  {
    id: "model",
    label: "No semantic model",
    detect: "MiniLM files or vectors are missing, or still catching up.",
    does: [
      "Hybrid search answers with lexical results and records the fallback in _meta.",
      "Explicit --mode semantic returns exit 15 with the fix in its hint, so a caller always knows which mode ran.",
      "cass models install downloads the model when you choose, then cass index --semantic builds the vectors.",
    ],
    shot: captured.fallback,
  },
  {
    id: "crash",
    label: "Crash during a publish",
    detect: "A publish sidecar is left between the swap and the retain step.",
    does: ["The next publish or rebuild finds the sidecar and finishes the retain step first.", "The previous generation stays on disk for a one-step rollback."],
    says: "Nothing to handle: the next cass index finishes the interrupted step before its own swap.",
  },
];

export function scenarioDetail(s: Scenario) {
  const sees = s.shot
    ? `${terminal(s.shot, "cass")}<p class="rc-note">Real output of ${escape(captured.version)}.</p>`
    : `<p class="rc-says">${escape(s.says ?? "")}</p>`;
  return `<div class="rc-grid"><div><p class="micro">Detected when</p><p class="rc-detect">${escape(s.detect)}</p><p class="micro">What cass does</p><ol class="rc-does">${s.does.map((d) => `<li>${escape(d)}</li>`).join("")}</ol></div><div><p class="micro">What the caller gets</p>${sees}</div></div>`;
}
