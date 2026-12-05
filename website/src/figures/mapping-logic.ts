/**
 * Path mappings, ported from franken_agent_detection's `PathMapping::apply` and
 * cass's `rewrite_path_for_agent`: the longest `from` prefix that applies to the
 * agent wins, and a prefix must end on a path separator.
 */
export interface Mapping {
  from: string;
  to: string;
  agents?: string[];
}

const sep = (s: string) => s.endsWith("/") || s.endsWith("\\");
const agentMatches = (allowed: string, actual: string) => {
  const norm = (v: string) => v.trim().toLowerCase().replaceAll("-", "_");
  return norm(allowed) === norm(actual);
};

export function apply(m: Mapping, path: string): string | null {
  if (!m.from) return null;
  if (path === m.from) return m.to;
  if (!path.startsWith(m.from)) return null;
  const rest = path.slice(m.from.length);
  const restSep = rest.startsWith("/") || rest.startsWith("\\");
  // The match must land on a separator, or /a would rewrite /ab.
  if (!sep(m.from) && !restSep) return null;
  const toSep = sep(m.to);
  if (toSep && restSep) return m.to + rest.slice(1);
  if (toSep || restSep) return m.to + rest;
  // Neither side has a separator, so `from` ended with one (the boundary check): reuse its kind.
  return `${m.to}${m.from.endsWith("\\") ? "\\" : "/"}${rest}`;
}

export function rewrite(mappings: Mapping[], path: string, agent?: string) {
  const eligible = mappings
    .map((m, i) => ({ m, i }))
    .filter(({ m }) => !m.agents || !agent || m.agents.some((a) => agentMatches(a, agent)))
    .sort((a, b) => b.m.from.length - a.m.from.length);
  for (const { m, i } of eligible) {
    const out = apply(m, path);
    if (out !== null) return { path: out, rule: i };
  }
  return { path, rule: -1 };
}

/* ---------- View ---------- */
import { escape } from "../parts";

export const defaultMappings: Mapping[] = [
  { from: "/home/dev/projects", to: "/Users/me/projects" },
  { from: "/home/dev/projects/legacy", to: "/Volumes/Archive/legacy", agents: ["codex"] },
];
export const defaultPath = "/home/dev/projects/api/src/auth/refresh.ts";

export function mappingResult(mappings: Mapping[], path: string, agent: string) {
  const r = rewrite(mappings, path, agent);
  const why =
    r.rule < 0
      ? "No rule applies, so the path stays as recorded. A prefix must end on a path separator: /home/dev/projects does not rewrite /home/dev/projectsX."
      : `Rule ${r.rule + 1} wins: the longest prefix that matches${mappings[r.rule]!.agents ? ` and applies to ${agent}` : ""}.`;
  return { html: `<code>${escape(r.path)}</code>`, why, rule: r.rule };
}
