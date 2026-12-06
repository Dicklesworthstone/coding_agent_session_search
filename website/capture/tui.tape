# Real screenshots of the cass TUI on the sample archive, taken by vhs
# (https://github.com/charmbracelet/vhs). capture.ts fills in {{HOME}} and {{CASS}}.
Output tui.gif
Set Shell "bash"
Set FontFamily "MesloLGS NF"
Set FontSize 17
Set Width 1600
Set Height 940
Set Padding 0
Set Margin 0
Set WindowBar ""
Set TypingSpeed 60ms
Set Theme { "name": "cass", "black": "#15161e", "red": "#f7768e", "green": "#9ece6a", "yellow": "#e0af68", "blue": "#7aa2f7", "magenta": "#bb9af7", "cyan": "#7dcfff", "white": "#a9b1d6", "brightBlack": "#414868", "brightRed": "#f7768e", "brightGreen": "#9ece6a", "brightYellow": "#e0af68", "brightBlue": "#7aa2f7", "brightMagenta": "#bb9af7", "brightCyan": "#7dcfff", "brightWhite": "#c0caf5", "background": "#1a1b26", "foreground": "#c0caf5", "selection": "#33467c", "cursor": "#c0caf5" }
Env HOME "{{HOME}}"
Env CASS_AUTO_REFRESH "0"
Env CODING_AGENT_SEARCH_NO_UPDATE_PROMPT "1"
Env COLORTERM "truecolor"
Hide
# Run from inside the sample home with a minimal PATH, as capture.ts does, so no .env from a parent
# directory is read. (vhs itself needs the full PATH to find ttyd, so it is narrowed in the shell.)
Type "cd '{{HOME}}' && export PATH=/usr/bin:/bin && clear && {{CASS}}"
Enter
Sleep 4s
# A new archive opens on the Quick Start help; Esc closes it. (Show first: a Screenshot taken while
# hidden does not show the current screen.)
Show
Sleep 1s
Screenshot tui-help.png
Escape
Sleep 1s
# The first query of a session loads the MiniLM model. Someone at the screen has usually searched for
# something already, so run one first; the shot then shows how fast a search is once cass is open.
Type "deploy"
Sleep 4s
Ctrl+L
Type "lock"
Sleep 5s
Screenshot tui-search.png
Enter
Sleep 2s
Screenshot tui-detail.png
Escape
Sleep 1s
Ctrl+L
Type "token refresh"
Sleep 5s
Screenshot tui-search-2.png
# The analytics dashboard, from the command palette (vhs's Alt does not reach the TUI as Alt).
Ctrl+P
Sleep 1s
Type "analytics dashboard"
Sleep 1s
Enter
Sleep 3s
Screenshot tui-analytics.png
Escape
Sleep 1s
Ctrl+C
Sleep 1s
