//! FAD probes can identify an installation from a credential file or a whole
//! application directory. An SSH source is copied recursively, so probe the
//! actual history subdirectory before offering it as a transfer source.

enum Selection {
    Exact,
    ProbeChildren(&'static [&'static str]),
    Skip,
}

fn classify(agent: &str, path: &str) -> Selection {
    if matches!(
        agent,
        "grok_bot" | "grok-bot" | "zcode" | "mcode" | "alma" | "maka"
    ) || path.chars().any(char::is_control)
    {
        return Selection::Skip;
    }
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let parts: Vec<_> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.contains(&"..")
        || parts.contains(&".zcode")
        || parts.contains(&".minimax")
        || parts
            .windows(2)
            .any(|p| p == [".config", "muse"] || p == [".config", "maka"])
        || parts.windows(3).any(|p| {
            p == ["library", "application support", "grok bot"]
                || p == ["library", "application support", "alma"]
                || p == ["library", "application support", "maka"]
                || p == ["appdata", "roaming", "maka"]
        })
    {
        return Selection::Skip;
    }
    for len in 1..=parts.len() {
        let histories: &'static [&'static str] = match &parts[..len] {
            [
                ..,
                ".grok" | ".continue" | ".factory" | ".clawdbot" | ".kimi" | ".kimi-code" | ".dsh",
            ] => &["sessions"],
            [.., ".kiro"] => &["sessions/cli"],
            [.., ".vibe"] => &["logs/session"],
            // Windsurf keeps extensions and settings beside its transcripts.
            [.., ".windsurf"] => &["transcripts"],
            [.., ".config", "windsurf"] => return Selection::Skip,
            // Installation hints with no session layout in the Factory connector.
            [.., ".factory-droid"] | [.., ".config", "factory-droid"] => return Selection::Skip,
            [.., ".codex"] => &["sessions", "archived_sessions"],
            [.., ".claude"] | [.., ".config", "claude" | "claude-code"] => &["projects"],
            // Antigravity's explicit probes have their own provider and layout.
            [.., ".gemini"]
                if matches!(
                    parts.get(len).copied(),
                    Some("antigravity" | "antigravity-cli")
                ) =>
            {
                return Selection::Exact;
            }
            [.., ".gemini"] => &["tmp"],
            [.., ".config", "gemini"] => &["tmp"],
            [.., ".local", "share", "amp"]
            | [.., "library", "application support", "amp"]
            | [.., "appdata", "roaming", "amp"] => &["threads"],
            _ => continue,
        };
        let suffix = &parts[len..];
        if suffix.is_empty() {
            return Selection::ProbeChildren(histories);
        }
        // Compare complete path components: Vibe's logs/session and the
        // unrelated logs/session-debug must never have the same authority.
        let admitted = histories.iter().any(|history| {
            let mut actual = suffix.iter().copied();
            history
                .split('/')
                .all(|component| actual.next() == Some(component))
        });
        // Once the outer store is selected, nested project names do not
        // reinterpret its provider. This also preserves explicit file scopes.
        return if admitted {
            Selection::Exact
        } else {
            Selection::Skip
        };
    }
    Selection::Exact
}

pub(crate) fn remote_probe_source_allowed(agent: &str, path: &str) -> bool {
    // An older report confirming only a parent doesn't establish that its
    // intended session child exists. Only a fresh probe may select the child.
    matches!(classify(agent, path), Selection::Exact)
}

pub(super) fn collect_probe_dirs(probe_paths: Vec<(&'static str, Vec<String>)>) -> Vec<String> {
    let mut paths = Vec::new();
    for (agent, candidates) in probe_paths {
        for candidate in candidates {
            match classify(agent, &candidate) {
                Selection::Exact => paths.push(candidate),
                Selection::ProbeChildren(children) => {
                    let parent = candidate.trim_end_matches(['/', '\\']);
                    paths.extend(children.iter().map(|child| format!("{parent}/{child}")));
                }
                Selection::Skip => {}
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_probes_select_only_native_session_children() {
        let inputs = vec![
            (
                "claude",
                vec![
                    "~/.claude".into(),
                    "~/.claude/projects".into(),
                    "~/.config/claude".into(),
                ],
            ),
            (
                "grok",
                vec![
                    "~/.grok".into(),
                    "~/.grok/sessions".into(),
                    "~/.grok/auth.json".into(),
                ],
            ),
            (
                "amp",
                vec![
                    "~/.local/share/amp".into(),
                    "~/Library/Application Support/amp".into(),
                    "~/AppData/Roaming/amp".into(),
                ],
            ),
            (
                "gemini",
                vec![
                    "~/.gemini".into(),
                    "~/.gemini/tmp".into(),
                    "~/.config/gemini".into(),
                ],
            ),
            (
                "antigravity",
                vec!["~/.gemini/antigravity-cli/conversations".into()],
            ),
        ];
        assert_eq!(
            collect_probe_dirs(inputs),
            [
                "~/.claude/projects",
                "~/.config/claude/projects",
                "~/.config/gemini/tmp",
                "~/.gemini/antigravity-cli/conversations",
                "~/.gemini/tmp",
                "~/.grok/sessions",
                "~/.local/share/amp/threads",
                "~/AppData/Roaming/amp/threads",
                "~/Library/Application Support/amp/threads",
            ]
        );
    }

    #[test]
    fn stale_reports_cannot_select_private_files_or_mixed_parents() {
        for path in [
            "~/.grok",
            "~/.grok/auth.json",
            r"C:\Users\me\.GROK\AUTH.JSON",
            "~/.claude/.credentials.json",
            "~/.claude/skills",
            "~/.gemini/oauth_creds.json",
            "~/.local/share/amp/secrets.json",
            "~/.config/claude/",
            "~/.config/gemini",
            "~/.grok/sessions/../auth.json",
            "/home/me/.config/muse/auth.json",
            "/home/me/.zcode/cli/db",
            "~/.minimax",
            "/home/me/.minimax/v2/sessions",
            "~/Library/Application Support/Grok Bot/db",
            "~/Library/Application Support/alma",
            "/Users/me/Library/Application Support/alma/chat_threads.db",
            "~/Library/Application Support/Maka/workspaces",
            "/home/me/.config/maka/workspaces/w/runtime.sqlite",
            r"C:\Users\me\AppData\Roaming\Maka\workspaces",
        ] {
            assert!(!remote_probe_source_allowed("unknown", path), "{path}");
        }
        // Neither desktop store is ever copied from a remote host, whatever
        // folder its probe reports (GH #572, #570).
        for agent in ["alma", "maka"] {
            assert!(
                !remote_probe_source_allowed(agent, "/srv/history"),
                "{agent}"
            );
            assert!(collect_probe_dirs(vec![(agent, vec!["/srv/history".into()])]).is_empty());
        }
        for path in [
            "~/.grok/sessions",
            "~/.grok-backup",
            "~/.claude/projects/app",
            "~/.gemini/antigravity/brain",
            "~/.local/share/amp/threads",
            "~/.config/Code/User/globalStorage/sourcegraph.amp",
            "~/Library/Application Support/alma-notes",
            "~/projects/maka",
        ] {
            assert!(remote_probe_source_allowed("unknown", path), "{path}");
        }
    }

    #[test]
    fn old_codex_reports_preserve_session_stores_without_enrolling_the_whole_home() {
        assert_eq!(
            collect_probe_dirs(vec![("codex", vec!["~/.codex".into()])]),
            ["~/.codex/archived_sessions", "~/.codex/sessions"]
        );
        assert!(!remote_probe_source_allowed("codex", "~/.codex"));
        assert!(!remote_probe_source_allowed(
            "unknown",
            "~/.codex/auth.json"
        ));
        for path in [
            "~/.codex/archived_sessions",
            "~/.codex/sessions",
            "~/.codex/sessions/project/.claude",
        ] {
            assert!(remote_probe_source_allowed("codex", path));
        }
    }

    #[test]
    fn directory_backed_mirrors_keep_precise_discovery_and_cached_report_scope() {
        for (root, child, private) in [
            ("~/.clawdbot", "sessions", "credentials"),
            ("~/.kimi", "sessions", "config.toml"),
            ("~/.kimi-code", "sessions", "config.toml"),
            ("~/.kiro", "sessions/cli", "sessions/ide"),
            ("~/.continue", "sessions", "config.yaml"),
            ("~/.factory", "sessions", "auth.json"),
            ("~/.dsh", "sessions", ".credentials.yaml"),
            ("~/.vibe", "logs/session", "logs/debug"),
            ("~/.windsurf", "transcripts", "extensions"),
        ] {
            let selected = format!("{root}/{child}");
            assert_eq!(
                collect_probe_dirs(vec![(
                    "unknown",
                    vec![root.into(), selected.clone(), format!("{root}/{private}")]
                )]),
                std::slice::from_ref(&selected)
            );
            assert!(!remote_probe_source_allowed("unknown", root));
            assert!(!remote_probe_source_allowed(
                "unknown",
                &format!("{root}/{private}")
            ));
            assert!(!remote_probe_source_allowed(
                "unknown",
                &format!("{selected}-backup")
            ));
            assert!(remote_probe_source_allowed("unknown", &selected));
            assert!(remote_probe_source_allowed(
                "unknown",
                &format!("{selected}/project/session.json")
            ));
        }
        for path in ["~/.factory-droid", "~/.config/factory-droid"] {
            assert!(collect_probe_dirs(vec![("factory", vec![path.into()])]).is_empty());
            assert!(!remote_probe_source_allowed("unknown", path));
            assert!(!remote_probe_source_allowed(
                "unknown",
                &format!("{path}/auth.json")
            ));
        }
        // Windsurf's configuration folder holds no Cascade transcripts.
        assert!(
            collect_probe_dirs(vec![("windsurf", vec!["~/.config/windsurf".into()])]).is_empty()
        );
        assert!(!remote_probe_source_allowed(
            "windsurf",
            "~/.config/windsurf"
        ));
        assert!(!remote_probe_source_allowed("vibe", "~/.vibe/logs"));
        assert!(remote_probe_source_allowed(
            "vibe",
            r"C:\Users\dev\.Vibe\logs\session"
        ));
    }
}
