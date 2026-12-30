/**
 * The 42 connectors cass registers at runtime (src/connectors/mod.rs, from
 * franken_agent_detection), with where each looks by default and what it reads.
 * Colors and glyphs follow the TUI (src/ui/app.rs legacy_agent_color and
 * src/ui/components/theme.rs agent_icon) where the TUI defines one.
 */
export interface Agent {
  slug: string;
  name: string;
  /** Default location, as the README documents it. */
  where: string;
  format: string;
  color: string;
  glyph: string;
}

export const agents: Agent[] = [
  { slug: "claude_code", name: "Claude Code", where: "~/.claude/projects", format: "Session JSONL", color: "#cc7722", glyph: "●" },
  { slug: "codex", name: "Codex", where: "~/.codex/sessions", format: "Rollout JSONL, plain or zstd", color: "#00c896", glyph: "◆" },
  { slug: "cursor", name: "Cursor", where: "Cursor/User workspace storage", format: "SQLite (state.vscdb)", color: "#9370db", glyph: "◈" },
  { slug: "gemini", name: "Gemini CLI", where: "~/.gemini/tmp", format: "Chat JSON", color: "#4285f4", glyph: "◇" },
  { slug: "aider", name: "Aider", where: "~/.aider.chat.history.md", format: "Markdown", color: "#ffa500", glyph: "▼" },
  { slug: "chatgpt", name: "ChatGPT desktop", where: "Application Support/com.openai.chat", format: "JSON (unencrypted v1)", color: "#10a37f", glyph: "○" },
  { slug: "cline", name: "Cline", where: "VS Code global storage", format: "Task directories", color: "#8a2be2", glyph: "■" },
  { slug: "opencode", name: "OpenCode", where: "OpenCode storage", format: "SQLite", color: "#32cd32", glyph: "□" },
  { slug: "amp", name: "Amp", where: "~/.local/share/amp", format: "Thread JSON", color: "#ff6347", glyph: "▲" },
  { slug: "copilot", name: "Copilot Chat", where: "VS Code github.copilot-chat", format: "JSON", color: "#5cc878", glyph: "◐" },
  { slug: "copilot_cli", name: "Copilot CLI", where: "~/.copilot/session-state", format: "JSONL", color: "#50aae6", glyph: "◑" },
  { slug: "pi_agent", name: "Pi-Agent", where: "~/.pi/agent/sessions", format: "Session JSONL or SQLite", color: "#ff8c00", glyph: "△" },
  { slug: "pi_durable", name: "Pi Durable", where: "~/.pi/agent/experimental", format: "SQLite stores", color: "#f59e42", glyph: "▵" },
  { slug: "bonsai", name: "Bonsai", where: "<config dir>/Bonsai/config/agent/sessions", format: "Pi durable SQLite", color: "#6b8e23", glyph: "B" },
  { slug: "prime_agent", name: "Prime Agent", where: "~/.prime/agent/sessions", format: "Session JSONL", color: "#6366f1", glyph: "▹" },
  { slug: "omp", name: "Oh My Pi", where: "~/.omp/agent/sessions", format: "Session JSONL", color: "#f59e42", glyph: "◉" },
  { slug: "openclaw", name: "OpenClaw", where: "~/.openclaw/agents", format: "SQLite and JSONL", color: "#82bed2", glyph: "⬡" },
  { slug: "clawdbot", name: "Clawdbot", where: "~/.clawdbot/sessions", format: "Session JSONL", color: "#8c82f0", glyph: "⬢" },
  { slug: "vibe", name: "Vibe (Mistral)", where: "~/.vibe/logs/session", format: "Session JSONL", color: "#dc64a0", glyph: "✦" },
  { slug: "crush", name: "Crush", where: "~/.crush/crush.db", format: "SQLite", color: "#ff7850", glyph: "✚" },
  { slug: "goose", name: "Goose", where: "~/.local/share/goose/sessions", format: "SQLite or JSONL", color: "#d2aa6e", glyph: "◍" },
  { slug: "hermes", name: "Hermes", where: "~/.hermes/state.db", format: "SQLite, per profile", color: "#f0c864", glyph: "▽" },
  { slug: "kimi", name: "Kimi Code", where: "~/.kimi-code/sessions", format: "Wire JSONL", color: "#bedc50", glyph: "✧" },
  { slug: "muse", name: "Muse Code", where: "~/.local/share/muse/sessions", format: "Session JSONL", color: "#e08ad0", glyph: "♪" },
  { slug: "qwen", name: "Qwen Code", where: "~/.qwen/tmp", format: "Chat JSON", color: "#50d2b4", glyph: "◒" },
  { slug: "factory", name: "Factory (Droid)", where: "~/.factory/sessions", format: "Session JSONL", color: "#e6b03c", glyph: "▣" },
  { slug: "antigravity", name: "Antigravity", where: "~/.gemini/antigravity", format: "JSONL and SQLite", color: "#9678ff", glyph: "★" },
  { slug: "openhands", name: "OpenHands", where: "~/.openhands/conversations", format: "JSON event stream", color: "#f4b860", glyph: "✋" },
  { slug: "grok", name: "Grok Build", where: "~/.grok/sessions", format: "ACP update JSONL", color: "#c0c6d8", glyph: "⊕" },
  { slug: "grok_bot", name: "Grok Bot", where: "Desktop app data", format: "Local chat replica", color: "#a4abc0", glyph: "⊗" },
  { slug: "codebuff", name: "Codebuff / Freebuff", where: "~/.config/manicode/projects", format: "Chat JSON", color: "#6fd08c", glyph: "⌘" },
  { slug: "devin", name: "Devin CLI", where: "~/.local/share/devin/cli", format: "SQLite", color: "#38bdf8", glyph: "◭" },
  { slug: "shelley", name: "Shelley", where: "~/.config/shelley/shelley.db", format: "SQLite", color: "#d6a2e8", glyph: "§" },
  { slug: "kiro", name: "Kiro CLI", where: "~/.kiro/sessions/cli", format: "Event JSONL and snapshot", color: "#b48cff", glyph: "◮" },
  { slug: "continue", name: "Continue", where: "~/.continue/sessions", format: "JSON snapshots", color: "#7dcfff", glyph: "▷" },
  { slug: "craft_agent", name: "Craft Agents", where: "~/.craft-agent/workspaces", format: "Session JSONL", color: "#40c4d0", glyph: "◧" },
  { slug: "dsh", name: "DeepSeek Harness", where: "~/.dsh/sessions", format: "Session JSONL, plain or zstd", color: "#4d6bfe", glyph: "◎" },
  { slug: "mcode", name: "MiniMax Code", where: "~/.minimax/v2/sessions", format: "Session JSONL", color: "#e84878", glyph: "M" },
  { slug: "windsurf", name: "Windsurf Cascade", where: "~/.windsurf/transcripts", format: "Hook transcript JSONL", color: "#00bed9", glyph: "W" },
  { slug: "alma", name: "Alma", where: "~/Library/Application Support/alma", format: "SQLite", color: "#fabe96", glyph: "◬" },
  { slug: "maka", name: "Apache Maka", where: "Maka/workspaces", format: "SQLite", color: "#a0e68c", glyph: "◩" },
  { slug: "zcode", name: "ZCode", where: "~/.zcode/cli/db/db.sqlite", format: "SQLite", color: "#78b4ff", glyph: "Z" },
];

if (agents.length !== 42) throw new Error(`Expected 42 connectors, listed ${agents.length}`);
export const bySlug = new Map(agents.map((a) => [a.slug, a]));
export const agent = (slug: string) => {
  const a = bySlug.get(slug);
  if (!a) throw new Error(`Unknown agent ${slug}`);
  return a;
};
