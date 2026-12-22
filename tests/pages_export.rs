#[cfg(test)]
mod tests {
    use anyhow::{Result, anyhow};
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::franken_sync::{Connection, Row as FrankenRow, params as fparams};
    use coding_agent_search::pages::export::{
        ExportEngine, ExportFilter, PathMode, run_pages_export,
    };
    use coding_agent_search::pages::profiles::ShareProfile;
    use coding_agent_search::pages::verify::verify_bundle;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn setup_source_db(path: &Path) -> Result<()> {
        let conn = open_franken_db(path)?;

        conn.execute_batch(
            r#"
            CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                slug TEXT NOT NULL
            );

            CREATE TABLE workspaces (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL
            );

            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent_id INTEGER NOT NULL,
                workspace_id INTEGER,
                title TEXT,
                source_path TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                message_count INTEGER,
                metadata_json TEXT,
                FOREIGN KEY (agent_id) REFERENCES agents(id),
                FOREIGN KEY (workspace_id) REFERENCES workspaces(id)
            );

            CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                conversation_id INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER,
                updated_at INTEGER,
                model TEXT,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id)
            );
            "#,
        )?;

        // Agents + workspaces
        conn.execute("INSERT INTO agents (id, slug) VALUES (1, 'claude')")?;
        conn.execute("INSERT INTO agents (id, slug) VALUES (2, 'codex')")?;
        conn.execute("INSERT INTO workspaces (id, path) VALUES (1, '/home/user/proj1')")?;
        conn.execute("INSERT INTO workspaces (id, path) VALUES (2, '/home/user/proj2')")?;

        // Insert test data
        conn.execute(
            "INSERT INTO conversations (id, agent_id, workspace_id, title, source_path, started_at, message_count)
             VALUES (1, 1, 1, 'Test Conv 1', '/home/user/proj1/.claude/1.json', 1600000000000, 2)"
        )?;
        conn.execute(
            "INSERT INTO messages (conversation_id, idx, role, content, created_at)
             VALUES (1, 0, 'user', 'hello', 1600000000000)",
        )?;
        conn.execute(
            "INSERT INTO messages (conversation_id, idx, role, content, created_at)
             VALUES (1, 1, 'assistant', 'world', 1600000005000)",
        )?;

        conn.execute(
            "INSERT INTO conversations (id, agent_id, workspace_id, title, source_path, started_at, message_count)
             VALUES (2, 2, 2, 'Test Conv 2', '/home/user/proj2/.codex/session.json', 1700000000000, 1)"
        )?;
        conn.execute(
            "INSERT INTO messages (conversation_id, idx, role, content, created_at)
             VALUES (2, 0, 'user', 'rust code', 1700000000000)",
        )?;

        // 019i2: a snippet carrying an exact local code-file path sentinel.
        conn.execute_batch(
            r#"
            CREATE TABLE snippets (
                id INTEGER PRIMARY KEY,
                message_id INTEGER NOT NULL,
                file_path TEXT,
                start_line INTEGER,
                end_line INTEGER,
                language TEXT,
                snippet_text TEXT NOT NULL
            );
            "#,
        )?;
        conn.execute(
            "INSERT INTO snippets (message_id, file_path, start_line, end_line, language, snippet_text)
             VALUES (1, '/home/user/proj1/src/secret_module_sentinel.rs', 1, 3, 'rust', 'fn main() {}')",
        )?;

        Ok(())
    }

    /// Every cell of every user table in the export, cast to text and
    /// concatenated — the haystack for "no exact path survives anywhere".
    fn all_text_cells(conn: &Connection) -> Result<String> {
        let tables: Vec<String> = conn.query_map_collect(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            &[],
            |row: &FrankenRow| row.get_typed(0),
        )?;
        let mut haystack = String::new();
        for table in tables {
            if table.contains("_fts") {
                continue;
            }
            let columns: Vec<String> = conn.query_map_collect(
                &format!("PRAGMA table_info(\"{table}\")"),
                &[],
                |row: &FrankenRow| row.get_typed(1),
            )?;
            for column in columns {
                let cells: Vec<Option<String>> = conn.query_map_collect(
                    &format!("SELECT CAST(\"{column}\" AS TEXT) FROM \"{table}\""),
                    &[],
                    |row: &FrankenRow| row.get_typed(0),
                )?;
                for cell in cells.into_iter().flatten() {
                    haystack.push_str(&cell);
                    haystack.push('\n');
                }
            }
        }
        Ok(haystack)
    }

    fn open_franken_db(path: &Path) -> Result<Connection> {
        let path_str = path.to_string_lossy();
        Ok(Connection::open(path_str.as_ref())?)
    }

    fn query_i64(conn: &Connection, sql: &str) -> Result<i64> {
        Ok(conn.query_row_map(sql, &[], |row: &FrankenRow| row.get_typed(0))?)
    }

    fn query_string(conn: &Connection, sql: &str) -> Result<String> {
        Ok(conn.query_row_map(sql, &[], |row: &FrankenRow| row.get_typed(0))?)
    }

    fn setup_franken_source_db(path: &Path) -> Result<()> {
        let conn = open_franken_db(path)?;
        conn.execute_batch(
            r#"
            CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                slug TEXT NOT NULL
            );

            CREATE TABLE workspaces (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL
            );

            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent_id INTEGER NOT NULL,
                workspace_id INTEGER,
                title TEXT,
                source_path TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                message_count INTEGER,
                metadata_json TEXT
            );

            CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                conversation_id INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER,
                updated_at INTEGER,
                model TEXT,
                attachment_refs TEXT
            );
            "#,
        )?;

        conn.execute_compat(
            "INSERT INTO agents (id, slug) VALUES (?1, ?2)",
            fparams![1_i64, "codex"],
        )?;
        conn.execute_compat(
            "INSERT INTO workspaces (id, path) VALUES (?1, ?2)",
            fparams![1_i64, "/home/user/franken"],
        )?;
        conn.execute_compat(
            "INSERT INTO conversations (id, agent_id, workspace_id, title, source_path, started_at, message_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            fparams![
                1_i64,
                1_i64,
                1_i64,
                "Frankensqlite Export",
                "/home/user/franken/.codex/session.jsonl",
                1_700_000_000_000_i64,
                2_i64
            ],
        )?;
        conn.execute_compat(
            "INSERT INTO messages (id, conversation_id, idx, role, content, created_at, updated_at, model, attachment_refs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            fparams![
                10_i64,
                1_i64,
                0_i64,
                "user",
                "please verify frankensqlite pages export",
                1_700_000_000_000_i64,
                1_700_000_000_100_i64,
                "gpt-5",
                "[\"artifact-a\"]"
            ],
        )?;
        conn.execute_compat(
            "INSERT INTO messages (id, conversation_id, idx, role, content, created_at, updated_at, model, attachment_refs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            fparams![
                11_i64,
                1_i64,
                1_i64,
                "assistant",
                "frankensqlite export payload is queryable",
                1_700_000_000_500_i64,
                1_700_000_000_600_i64,
                "gpt-5",
                "[\"artifact-b\"]"
            ],
        )?;

        Ok(())
    }

    #[test]
    fn test_export_engine_basic() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        assert_eq!(stats.conversations_processed, 2);
        assert_eq!(stats.messages_processed, 3);

        // Verify output DB
        let conn = open_franken_db(&output_path)?;

        let count = query_i64(&conn, "SELECT COUNT(*) FROM conversations")?;
        assert_eq!(count, 2);

        let fts_exists = query_i64(
            &conn,
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'messages_fts'",
        )?;
        assert_eq!(fts_exists, 1);

        // Verify Path Transformation (Relative)
        let path = query_string(&conn, "SELECT source_path FROM conversations WHERE id=1")?;
        assert_eq!(path, ".claude/1.json"); // Stripped workspace prefix

        Ok(())
    }

    #[test]
    fn test_export_filter_agent() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: Some(vec!["claude".to_string()]),
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        assert_eq!(stats.conversations_processed, 1);

        let conn = open_franken_db(&output_path)?;
        let agent = query_string(&conn, "SELECT agent FROM conversations")?;
        assert_eq!(agent, "claude");

        Ok(())
    }

    #[test]
    fn test_export_engine_frankensqlite_source_and_output_are_queryable() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source-franken.db");
        let output_path = temp_dir.path().join("export-franken.db");

        setup_franken_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: Some(vec!["codex".to_string()]),
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        assert_eq!(stats.conversations_processed, 1);
        assert_eq!(stats.messages_processed, 2);

        let output_conn = open_franken_db(&output_path)?;
        let exported_messages: i64 = output_conn.query_row_map(
            "SELECT COUNT(*) FROM messages",
            &[],
            |row: &FrankenRow| row.get_typed(0),
        )?;
        assert_eq!(exported_messages, 2);

        let assistant_content: String = output_conn.query_row_map(
            "SELECT content FROM messages WHERE role = 'assistant'",
            &[],
            |row: &FrankenRow| row.get_typed(0),
        )?;
        assert_eq!(
            assistant_content,
            "frankensqlite export payload is queryable"
        );

        let fts_hits: i64 = output_conn.query_row_map(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'frankensqlite'",
            &[],
            |row: &FrankenRow| row.get_typed(0),
        )?;
        assert_eq!(fts_hits, 2);

        Ok(())
    }

    #[test]
    fn test_export_path_mode_hash() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Hash,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(|_, _| {}, None)?;

        let conn = open_franken_db(&output_path)?;
        let path = query_string(&conn, "SELECT source_path FROM conversations WHERE id=1")?;

        assert_eq!(path.len(), 16); // 16 chars hex
        assert_ne!(path, "/home/user/proj1/.claude/1.json");

        Ok(())
    }

    /// 019i2: `hide_metadata` (= `PathMode::Hash`) must hide EVERY exported
    /// path-bearing field — workspace and snippet file paths, not only
    /// `conversations.source_path` — while keeping workspace joins stable.
    #[test]
    fn hash_mode_hides_workspace_and_snippet_paths_everywhere() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");
        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Hash,
        };
        ExportEngine::new(&source_path, &output_path, filter).execute(|_, _| {}, None)?;

        let conn = open_franken_db(&output_path)?;
        let haystack = all_text_cells(&conn)?;
        for sentinel in [
            "/home/user/proj1",
            "/home/user/proj2",
            "secret_module_sentinel",
            ".claude/1.json",
            ".codex/session.json",
        ] {
            assert!(
                !haystack.contains(sentinel),
                "exact path fragment {sentinel:?} survived a hash-mode export:\n{haystack}"
            );
        }
        let workspace = query_string(&conn, "SELECT workspace FROM conversations WHERE id=1")?;
        assert_eq!(workspace.len(), 16, "workspace should be a 16-hex digest");
        let snippet_path =
            query_string(&conn, "SELECT file_path FROM snippets WHERE message_id=1")?;
        assert_eq!(
            snippet_path.len(),
            16,
            "snippet file_path should be a 16-hex digest"
        );
        let policy = query_string(&conn, "SELECT value FROM export_meta WHERE key='path_mode'")?;
        assert_eq!(policy, "hash");
        Ok(())
    }

    /// The explicit modes keep their documented behaviour: `Full` leaves
    /// workspace and snippet paths verbatim; `Relative` strips the workspace
    /// prefix from snippet paths but keeps the workspace itself.
    #[test]
    fn explicit_path_modes_keep_workspace_and_snippet_semantics() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        setup_source_db(&source_path)?;

        let full_out = temp_dir.path().join("full.db");
        ExportEngine::new(
            &source_path,
            &full_out,
            ExportFilter {
                agents: None,
                workspaces: None,
                since: None,
                until: None,
                path_mode: PathMode::Full,
            },
        )
        .execute(|_, _| {}, None)?;
        let conn = open_franken_db(&full_out)?;
        assert_eq!(
            query_string(&conn, "SELECT workspace FROM conversations WHERE id=1")?,
            "/home/user/proj1"
        );
        assert_eq!(
            query_string(&conn, "SELECT file_path FROM snippets WHERE message_id=1")?,
            "/home/user/proj1/src/secret_module_sentinel.rs"
        );
        assert_eq!(
            query_string(&conn, "SELECT value FROM export_meta WHERE key='path_mode'")?,
            "full"
        );

        let rel_out = temp_dir.path().join("relative.db");
        ExportEngine::new(
            &source_path,
            &rel_out,
            ExportFilter {
                agents: None,
                workspaces: None,
                since: None,
                until: None,
                path_mode: PathMode::Relative,
            },
        )
        .execute(|_, _| {}, None)?;
        let conn = open_franken_db(&rel_out)?;
        assert_eq!(
            query_string(&conn, "SELECT workspace FROM conversations WHERE id=1")?,
            "/home/user/proj1"
        );
        assert_eq!(
            query_string(&conn, "SELECT file_path FROM snippets WHERE message_id=1")?,
            "src/secret_module_sentinel.rs"
        );
        Ok(())
    }

    #[test]
    fn test_export_filter_multiple_agents() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        // Filter for both agents
        let filter = ExportFilter {
            agents: Some(vec!["claude".to_string(), "codex".to_string()]),
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        // Should get both conversations
        assert_eq!(stats.conversations_processed, 2);
        assert_eq!(stats.messages_processed, 3);

        Ok(())
    }

    #[test]
    fn test_export_filter_time_range() -> Result<()> {
        use chrono::{TimeZone, Utc};

        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        // Filter for conversations after first one's start time
        // Conv 1: started_at = 1600000000000 (Sep 2020)
        // Conv 2: started_at = 1700000000000 (Nov 2023)
        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: Some(
                Utc.timestamp_millis_opt(1_650_000_000_000)
                    .single()
                    .ok_or_else(|| anyhow!("invalid fixed pages export timestamp"))?,
            ), // ~Apr 2022
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        // Should only get conv 2 (codex)
        assert_eq!(stats.conversations_processed, 1);

        let conn = open_franken_db(&output_path)?;
        let agent = query_string(&conn, "SELECT agent FROM conversations")?;
        assert_eq!(agent, "codex");

        Ok(())
    }

    #[test]
    fn test_export_preserves_message_identity_and_optional_metadata() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let source_conn = open_franken_db(&source_path)?;
        source_conn.execute("ALTER TABLE messages ADD COLUMN attachment_refs TEXT")?;

        let source_message_id: i64 = source_conn.query_row_map(
            "SELECT id FROM messages WHERE conversation_id = 1 AND idx = 0",
            &[],
            |row: &FrankenRow| row.get_typed(0),
        )?;
        source_conn.execute_compat(
            "UPDATE messages SET updated_at = ?1, model = ?2, attachment_refs = ?3 WHERE id = ?4",
            fparams![
                1_600_000_123_000_i64,
                "claude-opus-4-6",
                "[\"blob-a\",\"blob-b\"]",
                source_message_id
            ],
        )?;
        drop(source_conn);

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(|_, _| {}, None)?;

        let output_conn = open_franken_db(&output_path)?;
        let exported = output_conn.query_row_map(
            "SELECT id, updated_at, model, attachment_refs FROM messages WHERE conversation_id = 1 AND idx = 0",
            &[],
            |row: &FrankenRow| {
                Ok((
                    row.get_typed::<i64>(0)?,
                    row.get_typed::<Option<i64>>(1)?,
                    row.get_typed::<Option<String>>(2)?,
                    row.get_typed::<Option<String>>(3)?,
                ))
            },
        )?;

        assert_eq!(exported.0, source_message_id);
        assert_eq!(exported.1, Some(1_600_000_123_000_i64));
        assert_eq!(exported.2.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(exported.3.as_deref(), Some("[\"blob-a\",\"blob-b\"]"));

        Ok(())
    }

    #[test]
    fn test_export_derives_model_from_extra_json_when_column_missing() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        let conn = open_franken_db(&source_path)?;
        conn.execute_batch(
            r#"
            CREATE TABLE agents (id INTEGER PRIMARY KEY, slug TEXT NOT NULL);
            CREATE TABLE workspaces (id INTEGER PRIMARY KEY, path TEXT NOT NULL);
            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent_id INTEGER NOT NULL,
                workspace_id INTEGER,
                title TEXT,
                source_path TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                message_count INTEGER,
                metadata_json TEXT
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                conversation_id INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER,
                extra_json TEXT
            );
            "#,
        )?;
        conn.execute("INSERT INTO agents (id, slug) VALUES (1, 'claude')")?;
        conn.execute("INSERT INTO workspaces (id, path) VALUES (1, '/home/user/proj1')")?;
        conn.execute(
            "INSERT INTO conversations (id, agent_id, workspace_id, title, source_path, started_at, message_count)
             VALUES (1, 1, 1, 'Extra JSON model', '/home/user/proj1/.claude/extra.jsonl', 1600000000000, 1)"
        )?;
        conn.execute_compat(
            "INSERT INTO messages (id, conversation_id, idx, role, content, created_at, extra_json)
             VALUES (101, 1, 0, 'assistant', 'hello', 1600000000000, ?1)",
            fparams![r#"{"message":{"model":"claude-sonnet-4"},"attachments":["blob-z"]}"#],
        )?;
        drop(conn);

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(|_, _| {}, None)?;

        let output_conn = open_franken_db(&output_path)?;
        let exported = output_conn.query_row_map(
            "SELECT id, model, attachment_refs FROM messages WHERE conversation_id = 1 AND idx = 0",
            &[],
            |row: &FrankenRow| {
                Ok((
                    row.get_typed::<i64>(0)?,
                    row.get_typed::<Option<String>>(1)?,
                    row.get_typed::<Option<String>>(2)?,
                ))
            },
        )?;

        assert_eq!(exported.0, 101);
        assert_eq!(exported.1.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(exported.2.as_deref(), Some("[\"blob-z\"]"));

        Ok(())
    }

    #[test]
    fn binary_archive_metadata_supersedes_legacy_shadows_in_pages() -> Result<()> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source.db");
        let output = temp.path().join("export.db");
        setup_source_db(&source)?;
        let conn = open_franken_db(&source)?;
        conn.execute_batch(
            r#"
            ALTER TABLE conversations ADD COLUMN metadata_bin BLOB;
            ALTER TABLE messages ADD COLUMN extra_json TEXT;
            ALTER TABLE messages ADD COLUMN extra_bin BLOB;
            UPDATE conversations SET metadata_json = '{"old":"stale-conversation"}' WHERE id = 1;
            UPDATE conversations SET metadata_bin = X'', metadata_json = '{"legacy":true,"cass":{"raw_mirror":{}}}' WHERE id = 2;
            UPDATE messages SET extra_json = '{"model":"stale-model","attachments":["stale-ref"]}';
            "#,
        )?;
        let metadata = serde_json::json!({
            "current": "alice@example.com",
            "cass": {"raw_mirror": {"blob_blake3": "a3d9fd443dc571954fe5854aa3f19dd7"}},
        });
        let extra = serde_json::json!({"model": "current-model", "attachments": ["current-ref"]});
        conn.execute_compat(
            "UPDATE conversations SET metadata_bin = ?1 WHERE id = 1",
            fparams![rmp_serde::to_vec_named(&metadata)?],
        )?;
        conn.execute_compat(
            "UPDATE messages SET extra_bin = ?1 WHERE id = 1",
            fparams![rmp_serde::to_vec_named(&extra)?],
        )?;
        conn.close()?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };
        let engine =
            ExportEngine::new(&source, &output, filter).with_share_profile(ShareProfile::Team);
        engine.execute(|_, _| {}, None)?;
        let exported = open_franken_db(&output)?;
        let current: serde_json::Value = serde_json::from_str(&query_string(
            &exported,
            "SELECT metadata_json FROM conversations WHERE id = 1",
        )?)?;
        assert_eq!(current, serde_json::json!({"current": "[EMAIL_REDACTED]"}));
        assert_eq!(
            query_string(
                &exported,
                "SELECT metadata_json FROM conversations WHERE id = 2"
            )?,
            r#"{"legacy":true}"#,
        );
        assert_eq!(
            query_string(&exported, "SELECT model FROM messages WHERE id = 1")?,
            "current-model",
        );
        assert_eq!(
            query_string(
                &exported,
                "SELECT attachment_refs FROM messages WHERE id = 1"
            )?,
            r#"["current-ref"]"#,
        );
        assert_eq!(
            query_string(&exported, "SELECT model FROM messages WHERE id = 2")?,
            "stale-model", // This row has only the legacy representation.
        );
        exported.close()?;

        // Neither a malformed conversation blob nor a message blob with
        // trailing data may publish the legacy shadow over a valid export.
        let before = std::fs::read(&output)?;
        for (sql, column) in [
            (
                "UPDATE conversations SET metadata_bin = X'c1' WHERE id = 1",
                "conversations.metadata_bin",
            ),
            (
                "UPDATE messages SET extra_bin = X'c0c0' WHERE id = 1",
                "messages.extra_bin",
            ),
        ] {
            let conn = open_franken_db(&source)?;
            conn.execute_compat(
                "UPDATE conversations SET metadata_bin = ?1 WHERE id = 1",
                fparams![rmp_serde::to_vec_named(&metadata)?],
            )?;
            conn.execute(sql)?;
            conn.close()?;
            let error = engine
                .execute(|_, _| {}, None)
                .expect_err("damaged source must refuse export");
            assert!(format!("{error:#}").contains(column), "{error:#}");
            assert_eq!(std::fs::read(&output)?, before);
        }
        Ok(())
    }

    #[test]
    fn test_export_filter_workspace() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: Some(vec![std::path::PathBuf::from("/home/user/proj1")]),
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        // Should only get conv 1 (claude in proj1)
        assert_eq!(stats.conversations_processed, 1);

        let conn = open_franken_db(&output_path)?;
        let agent = query_string(&conn, "SELECT agent FROM conversations")?;
        assert_eq!(agent, "claude");

        Ok(())
    }

    #[test]
    fn test_export_empty_result() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        // Filter for non-existent agent
        let filter = ExportFilter {
            agents: Some(vec!["nonexistent".to_string()]),
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        // Should get empty result
        assert_eq!(stats.conversations_processed, 0);
        assert_eq!(stats.messages_processed, 0);

        // Output DB should still exist with schema
        let conn = open_franken_db(&output_path)?;
        let count = query_i64(&conn, "SELECT COUNT(*) FROM conversations")?;
        assert_eq!(count, 0);

        // Schema should exist (FTS table)
        let fts_exists = query_i64(
            &conn,
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'messages_fts'",
        )?;
        assert_eq!(fts_exists, 1);

        Ok(())
    }

    #[test]
    fn test_export_path_mode_basename() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Basename,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(|_, _| {}, None)?;

        let conn = open_franken_db(&output_path)?;
        let path = query_string(&conn, "SELECT source_path FROM conversations WHERE id=1")?;

        // Should be just the filename
        assert_eq!(path, "1.json");

        Ok(())
    }

    #[test]
    fn test_export_path_mode_full() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(|_, _| {}, None)?;

        let conn = open_franken_db(&output_path)?;
        let path = query_string(&conn, "SELECT source_path FROM conversations WHERE id=1")?;

        // Should be full path unchanged
        assert_eq!(path, "/home/user/proj1/.claude/1.json");

        Ok(())
    }

    #[test]
    fn paged_export_preserves_tied_message_order_snippets_and_review_totals() -> Result<()> {
        use coding_agent_search::pages::summary::ExclusionSet;
        use std::cell::RefCell;

        let temp = TempDir::new()?;
        let source = temp.path().join("source.db");
        let output = temp.path().join("export.db");
        setup_source_db(&source)?;
        let conn = open_franken_db(&source)?;
        for n in 0..70_i64 {
            conn.execute_compat(
                "INSERT INTO conversations (id, agent_id, title, source_path)
                 VALUES (?1, 1, ?2, 'session.jsonl')",
                fparams![100 + n, if n % 2 == 0 { "omit me" } else { "keep me" }],
            )?;
            conn.execute_compat(
                "INSERT INTO messages (id, conversation_id, idx, role, content)
                 VALUES (?1, 1, ?2, 'tool', ?3)",
                fparams![
                    200 + n * 3,
                    if n < 48 { -1_i64 } else { 7 },
                    format!("row-{n}")
                ],
            )?;
            conn.execute_compat(
                "INSERT INTO snippets (id, message_id, snippet_text) VALUES (?1, 1, ?2)",
                fparams![400 + n * 5, format!("snippet-{n}")],
            )?;
        }
        conn.close()?;

        let mut exclusions = ExclusionSet::new();
        exclusions.add_pattern("^omit me$")?;
        let filter = ExportFilter {
            agents: Some(vec!["claude".to_string()]),
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };
        let progress = RefCell::new(Vec::new());
        let stats = ExportEngine::new(&source, &output, filter)
            .with_exclusions(exclusions)
            .execute(
                |done, total| progress.borrow_mut().push((done, total)),
                None,
            )?;
        assert_eq!(stats.conversations_processed, 36);
        assert_eq!(stats.messages_processed, 72);
        assert_eq!(
            progress.into_inner(),
            (1..=36).map(|n| (n, 36)).collect::<Vec<_>>()
        );

        let exported = open_franken_db(&output)?;
        let ids = exported.query_map_collect(
            "SELECT id FROM messages WHERE conversation_id = 1 ORDER BY idx, id",
            &[],
            |row| row.get_typed::<i64>(0),
        )?;
        let expected: Vec<_> = (0..48)
            .map(|n| 200 + 3 * n)
            .chain([1, 2])
            .chain((48..70).map(|n| 200 + 3 * n))
            .collect();
        assert_eq!(ids, expected);
        let snippet_texts = exported.query_map_collect(
            "SELECT snippet_text FROM snippets WHERE message_id = 1 ORDER BY id",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        assert_eq!(snippet_texts.len(), 71);
        assert_eq!(
            snippet_texts[1..],
            (0..70).map(|n| format!("snippet-{n}")).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn cancelled_export_after_the_last_progress_update_preserves_the_old_bundle() -> Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = TempDir::new()?;
        let source = temp.path().join("source.db");
        let output = temp.path().join("export.db");
        setup_source_db(&source)?;
        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };
        let engine = ExportEngine::new(&source, &output, filter);
        engine.execute(|_, _| {}, None)?;
        let before = std::fs::read(&output)?;
        let running = Arc::new(AtomicBool::new(true));
        let error = engine
            .execute(
                |done, total| {
                    if done == total {
                        running.store(false, Ordering::Relaxed);
                    }
                },
                Some(Arc::clone(&running)),
            )
            .expect_err("cancelled export must not be published");
        assert!(
            format!("{error:#}").contains("Export cancelled"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&output)?, before);
        Ok(())
    }

    #[test]
    fn test_export_progress_callback() -> Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let callback_count = Arc::new(AtomicUsize::new(0));
        let callback_count_clone = callback_count.clone();

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        engine.execute(
            move |current, total| {
                callback_count_clone.fetch_add(1, Ordering::SeqCst);
                assert!(current <= total);
            },
            None,
        )?;

        // Should have been called for each conversation (2)
        assert_eq!(callback_count.load(Ordering::SeqCst), 2);

        Ok(())
    }

    #[test]
    fn test_export_engine_creates_missing_output_parent_directories() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("nested/site/export.db");

        setup_source_db(&source_path)?;

        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Relative,
        };

        let engine = ExportEngine::new(&source_path, &output_path, filter);
        let stats = engine.execute(|_, _| {}, None)?;

        assert_eq!(stats.conversations_processed, 2);
        assert!(output_path.exists(), "export db should be created");

        let conn = open_franken_db(&output_path)?;
        let count = query_i64(&conn, "SELECT COUNT(*) FROM conversations")?;
        assert_eq!(count, 2);

        Ok(())
    }

    #[test]
    fn test_run_pages_export_rejects_invalid_since() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let err = run_pages_export(
            Some(source_path),
            output_path,
            None,
            None,
            Some("not-a-time".to_string()),
            None,
            PathMode::Relative,
            ShareProfile::Public,
            false,
        )
        .expect_err("invalid --since should fail");

        assert!(err.to_string().contains("Invalid --since value"));
        Ok(())
    }

    #[test]
    fn test_run_pages_export_rejects_reversed_time_range() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        let output_path = temp_dir.path().join("export.db");

        setup_source_db(&source_path)?;

        let err = run_pages_export(
            Some(source_path),
            output_path,
            None,
            None,
            Some("2025-01-02".to_string()),
            Some("2025-01-01".to_string()),
            PathMode::Relative,
            ShareProfile::Public,
            false,
        )
        .expect_err("reversed time range should fail");

        assert!(err.to_string().contains("Invalid time range"));
        Ok(())
    }

    /// A source archive whose workspace, title, source path, metadata,
    /// message body and snippet carry the running user's real home path, an
    /// email address and an internal hostname — the values share profiles
    /// exist to strip (2l1b0.60).
    fn setup_share_profile_source(path: &Path, home: &str) -> Result<()> {
        let conn = open_franken_db(path)?;
        conn.execute_batch(
            r#"
            CREATE TABLE agents (id INTEGER PRIMARY KEY, slug TEXT NOT NULL);
            CREATE TABLE workspaces (id INTEGER PRIMARY KEY, path TEXT NOT NULL);
            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent_id INTEGER NOT NULL,
                workspace_id INTEGER,
                title TEXT,
                source_path TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                message_count INTEGER,
                metadata_json TEXT
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                conversation_id INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER,
                updated_at INTEGER,
                model TEXT
            );
            CREATE TABLE snippets (
                id INTEGER PRIMARY KEY,
                message_id INTEGER NOT NULL,
                file_path TEXT,
                start_line INTEGER,
                end_line INTEGER,
                language TEXT,
                snippet_text TEXT NOT NULL
            );
            "#,
        )?;
        let project = format!("{home}/share-profile-project");
        let metadata = serde_json::json!({ "cwd": project, "owner": "alice@example.com" });
        conn.execute("INSERT INTO agents (id, slug) VALUES (1, 'claude')")?;
        conn.execute_compat(
            "INSERT INTO workspaces (id, path) VALUES (1, ?1)",
            fparams![project.as_str()],
        )?;
        conn.execute_compat(
            "INSERT INTO conversations (id, agent_id, workspace_id, title, source_path, started_at, message_count, metadata_json)
             VALUES (1, 1, 1, ?1, ?2, 1700000000000, 1, ?3)",
            fparams![
                format!("Deploy notes from {project}"),
                format!("{project}/.claude/session.jsonl"),
                metadata.to_string()
            ],
        )?;
        conn.execute_compat(
            "INSERT INTO messages (id, conversation_id, idx, role, content, created_at)
             VALUES (1, 1, 0, 'user', ?1, 1700000000000)",
            fparams![format!(
                "ssh to https://build.internal.example:8443/ci as alice@example.com, then edit {project}/src/main.rs"
            )],
        )?;
        conn.execute_compat(
            "INSERT INTO snippets (message_id, file_path, start_line, end_line, language, snippet_text)
             VALUES (1, ?1, 1, 1, 'rust', '// ask alice@example.com')",
            fparams![format!("{project}/src/main.rs")],
        )?;
        Ok(())
    }

    /// Every exported text, including both FTS indexes' stored content.
    fn exported_text(conn: &Connection) -> Result<String> {
        let mut haystack = all_text_cells(conn)?;
        for table in ["messages_fts", "messages_code_fts"] {
            let rows: Vec<String> = conn.query_map_collect(
                &format!("SELECT content FROM {table}"),
                &[],
                |row: &FrankenRow| row.get_typed(0),
            )?;
            for row in rows {
                haystack.push_str(&row);
                haystack.push('\n');
            }
        }
        Ok(haystack)
    }

    #[test]
    fn pages_share_omits_injected_records() -> Result<()> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source.db");
        setup_share_profile_source(&source, "/synthetic-home")?;
        let conn = open_franken_db(&source)?;
        conn.execute_batch(
            r#"
            ALTER TABLE messages ADD COLUMN extra_json TEXT;
            ALTER TABLE messages ADD COLUMN extra_bin BLOB;
            ALTER TABLE messages ADD COLUMN attachment_refs TEXT;
            UPDATE conversations SET title = 'CONFIDENTIAL generated title', metadata_json = '{"summary":"CONFIDENTIAL summary"}';
            UPDATE messages SET content = 'CONFIDENTIAL instructions', attachment_refs = '["CONFIDENTIAL attachment"]';
            UPDATE snippets SET snippet_text = 'CONFIDENTIAL fragment';
            INSERT INTO messages (id, conversation_id, idx, role, content) VALUES
                (2, 1, 1, 'user', 'Base directory for this skill: /skills/private'),
                (3, 1, 2, 'user', 'Keep this conversation about skills.'),
                (4, 1, 3, 'tool', 'CONFIDENTIAL legacy tool');
            UPDATE messages SET extra_json = '{"hook":"<system-reminder>"}' WHERE id = 4;
            UPDATE messages SET attachment_refs = '{"skillInjection\n: matchedSkills":"hook","details":"CONFIDENTIAL metadata"}' WHERE id = 3;
            "#,
        )?;
        conn.execute_compat(
            "UPDATE messages SET extra_bin = ?1 WHERE id = 1",
            fparams![rmp_serde::to_vec_named(&serde_json::json!({
                "skillInjection": {"matchedSkills": ["private"]}
            }))?],
        )?;
        conn.close()?;

        for profile in [
            ShareProfile::Public,
            ShareProfile::Team,
            ShareProfile::Personal,
        ] {
            let site = plaintext_site(&source, temp.path(), profile)?;
            let payload = site.join("payload/data.db");
            let conn = open_franken_db(&payload)?;
            let shared = profile != ShareProfile::Personal;
            let expected = if shared { 1 } else { 4 };
            assert_eq!(
                query_i64(&conn, "SELECT message_count FROM conversations")?,
                expected
            );
            for table in ["messages", "messages_fts", "messages_code_fts"] {
                assert_eq!(
                    query_i64(&conn, &format!("SELECT COUNT(*) FROM {table}"))?,
                    expected
                );
            }
            assert_eq!(
                query_i64(&conn, "SELECT idx FROM messages WHERE id = 3")?,
                2
            );
            let text = exported_text(&conn)?;
            assert!(text.contains("Keep this conversation about skills."));
            assert_eq!(text.contains("CONFIDENTIAL"), !shared, "{profile}");
            conn.close()?;
            if shared {
                // Check unused SQLite space as well as visible rows and indexes.
                let bytes = std::fs::read(&payload)?;
                let needle = b"CONFIDENTIAL";
                assert!(!bytes.windows(needle.len()).any(|window| window == needle));
                assert!(verify_bundle(&site, false)?.checks.share_profile.passed);
                tamper(
                    &site,
                    "INSERT INTO messages_code_fts (content) VALUES ('<system-reminder>private</system-reminder>')",
                )?;
                tamper(
                    &site,
                    r#"UPDATE messages SET attachment_refs = '{"skillInjection\n: matchedSkills":"hook","sibling":"hidden"}'"#,
                )?;
                let checked = verify_bundle(&site, false)?;
                assert!(!checked.checks.share_profile.passed);
                for surface in ["messages_code_fts.content", "messages.attachment_refs"] {
                    assert_eq!(checked.share_profile.residual.get(surface), Some(&1));
                }
            }
        }
        Ok(())
    }

    /// 2l1b0.60: each share profile removes exactly its preset's values from
    /// every exported surface, and export_meta records the profile with
    /// per-kind counts but no raw value. Negative control: before profiles
    /// were wired into the export, the public bundle kept the home path,
    /// the email address and the hostname verbatim.
    #[test]
    fn share_profiles_redact_every_exported_surface_by_preset() -> Result<()> {
        let home = directories::UserDirs::new()
            .map(|dirs| dirs.home_dir().to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("no home directory"))?;
        assert!(home.len() > 1, "the fixture needs a real home path: {home}");
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        setup_share_profile_source(&source_path, &home)?;

        // (profile, home path removed, email removed, hostname removed)
        for (profile, strips_home, strips_email, strips_host) in [
            (ShareProfile::Public, true, true, true),
            (ShareProfile::Team, true, true, false),
            (ShareProfile::Personal, false, false, false),
        ] {
            let output_path = temp_dir.path().join(format!("{}.db", profile.label()));
            let filter = ExportFilter {
                agents: None,
                workspaces: None,
                since: None,
                until: None,
                path_mode: PathMode::Full,
            };
            let stats = ExportEngine::new(&source_path, &output_path, filter)
                .with_share_profile(profile)
                .execute(|_, _| {}, None)?;
            assert_eq!(stats.messages_processed, 1);

            let conn = open_franken_db(&output_path)?;
            let text = exported_text(&conn)?;
            let label = profile.label();
            assert_eq!(
                !text.contains(&format!("{home}/share-profile-project")),
                strips_home,
                "{label}: home path"
            );
            assert_eq!(
                !text.contains("alice@example.com"),
                strips_email,
                "{label}: email"
            );
            assert_eq!(
                !text.contains("build.internal.example"),
                strips_host,
                "{label}: hostname"
            );

            assert_eq!(
                query_string(
                    &conn,
                    "SELECT value FROM export_meta WHERE key='share_profile'"
                )?,
                label
            );
            let counts: serde_json::Value = serde_json::from_str(&query_string(
                &conn,
                "SELECT value FROM export_meta WHERE key='share_redactions'",
            )?)?;
            for (kind, expected) in [
                ("home_path", strips_home),
                ("email", strips_email),
                ("hostname", strips_host),
            ] {
                assert_eq!(
                    counts
                        .get(kind)
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                        > 0,
                    expected,
                    "{label}: share_redactions.{kind} in {counts}"
                );
            }
            let meta = query_string(&conn, "SELECT group_concat(value, ' ') FROM export_meta")?;
            assert!(
                !meta.contains(&home) && !meta.contains("alice@"),
                "{label}: export_meta must hold counts, not values: {meta}"
            );
            // Metadata stays valid JSON after its string values are redacted.
            let metadata: serde_json::Value = serde_json::from_str(&query_string(
                &conn,
                "SELECT metadata_json FROM conversations WHERE id=1",
            )?)?;
            assert!(metadata["cwd"].is_string(), "{label}: {metadata}");
        }
        Ok(())
    }

    #[test]
    fn profile_covers_json_keys_and_provider_labels_and_detects_tampering() -> Result<()> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source.db");
        setup_share_profile_source(&source, "/synthetic-home")?;
        let conn = open_franken_db(&source)?;
        conn.execute_batch(
            r#"
            ALTER TABLE messages ADD COLUMN attachment_refs TEXT;
            UPDATE conversations SET metadata_json =
                '{"nested":[{"first@example.com":"first","second@example.com":"second","[EMAIL_REDACTED]":"original"}]}';
            UPDATE agents SET slug = 'agent@example.com';
            UPDATE messages SET role = 'role@example.com', model = 'model@example.com',
                attachment_refs = '{"owner@example.com":"blob-ref"}';
            UPDATE snippets SET language = 'lang@example.com';
            "#,
        )?;
        conn.close()?;

        let site = plaintext_site(&source, temp.path(), ShareProfile::Public)?;
        let payload = site.join("payload/data.db");
        let exported = open_franken_db(&payload)?;
        let text = exported_text(&exported)?;
        assert!(!text.contains("@example.com"));
        let metadata: serde_json::Value = serde_json::from_str(&query_string(
            &exported,
            "SELECT metadata_json FROM conversations",
        )?)?;
        let object = metadata["nested"][0]
            .as_object()
            .ok_or_else(|| anyhow!("missing nested metadata object"))?;
        assert_eq!(object.len(), 3);
        assert_eq!(object["[EMAIL_REDACTED]"], "original");
        assert!(object.values().any(|value| value == "first"));
        assert!(object.values().any(|value| value == "second"));
        exported.close()?;
        assert!(verify_bundle(&site, false)?.checks.share_profile.passed);

        tamper(
            &site,
            "UPDATE conversations SET agent = 'agent@example.com'",
        )?;
        tamper(
            &site,
            r#"UPDATE conversations SET metadata_json = '{"nested":{"first\u0040example.com":true}}'"#,
        )?;
        tamper(
            &site,
            r#"UPDATE messages SET model = 'model@example.com', role = 'role@example.com',
               attachment_refs = '{"ref":"hidden@example.com","ref":"innocent"}'"#,
        )?;
        tamper(&site, "UPDATE snippets SET language = 'lang@example.com'")?;
        let checked = verify_bundle(&site, false)?;
        assert!(!checked.checks.share_profile.passed);
        let labels: Vec<_> = checked
            .share_profile
            .residual
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            labels,
            [
                "conversations.agent",
                "conversations.metadata_json",
                "messages.attachment_refs",
                "messages.model",
                "messages.role",
                "snippets.language",
            ]
        );

        // A duplicate in the source must refuse publication, including when
        // only the earlier occurrence would have been redacted.
        let before = std::fs::read(&payload)?;
        let source_conn = open_franken_db(&source)?;
        source_conn.execute(
            r#"UPDATE conversations SET metadata_json = '{"k":"hidden@example.com","k":"public"}'"#,
        )?;
        source_conn.close()?;
        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };
        let error = ExportEngine::new(&source, &payload, filter)
            .with_share_profile(ShareProfile::Public)
            .execute(|_, _| {}, None)
            .expect_err("ambiguous metadata cannot be approved for sharing");
        assert!(format!("{error:#}").contains("duplicate keys"), "{error:#}");
        assert_eq!(std::fs::read(&payload)?, before);
        Ok(())
    }

    /// Export `source` under `profile` into a plaintext site directory that
    /// carries just the config and payload the share-profile check reads.
    fn plaintext_site(source: &Path, root: &Path, profile: ShareProfile) -> Result<PathBuf> {
        let site = root.join(format!("{}-site", profile.label()));
        std::fs::create_dir_all(site.join("payload"))?;
        let payload = site.join("payload/data.db");
        let filter = ExportFilter {
            agents: None,
            workspaces: None,
            since: None,
            until: None,
            path_mode: PathMode::Full,
        };
        ExportEngine::new(source, &payload, filter)
            .with_share_profile(profile)
            .execute(|_, _| {}, None)?;
        let config = serde_json::json!({
            "encrypted": false,
            "version": "1.0.0",
            "payload": {
                "path": "payload/data.db",
                "format": "sqlite",
                "size_bytes": std::fs::metadata(&payload)?.len(),
            },
        });
        std::fs::write(site.join("config.json"), config.to_string())?;
        Ok(site)
    }

    /// Write straight into the exported payload, as a hand edit would.
    fn tamper(site: &Path, sql: &str) -> Result<()> {
        let conn = open_franken_db(&site.join("payload/data.db"))?;
        conn.execute(sql)?;
        conn.close()?;
        Ok(())
    }

    /// 2l1b0.60: `cass pages --verify` reports the profile a plaintext archive
    /// declares and fails when a value that profile removes is present, on any
    /// surface including the FTS index. Negative controls: before this check,
    /// verification never opened the payload, so every tampered bundle below
    /// passed; and a value the declared profile keeps (a hostname under
    /// team) must not fail it.
    #[test]
    fn verify_rescans_a_plaintext_bundle_with_its_declared_share_profile() -> Result<()> {
        let home = directories::UserDirs::new()
            .map(|dirs| dirs.home_dir().to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("no home directory"))?;
        let temp_dir = TempDir::new()?;
        let source_path = temp_dir.path().join("source.db");
        setup_share_profile_source(&source_path, &home)?;

        let public = plaintext_site(&source_path, temp_dir.path(), ShareProfile::Public)?;
        let clean = verify_bundle(&public, false)?;
        assert!(
            clean.checks.share_profile.passed,
            "{:?}",
            clean.checks.share_profile
        );
        assert_eq!(clean.share_profile.declared.as_deref(), Some("public"));
        assert!(clean.share_profile.rescanned);
        assert!(clean.share_profile.residual.is_empty());

        tamper(
            &public,
            "UPDATE messages SET content = content || ' cc alice@example.com'",
        )?;
        tamper(
            &public,
            "INSERT INTO messages_code_fts (content) VALUES ('curl https://build.internal.example/x')",
        )?;
        let leaked = verify_bundle(&public, false)?;
        assert!(!leaked.checks.share_profile.passed);
        assert_eq!(
            leaked.share_profile.residual.keys().collect::<Vec<_>>(),
            ["messages.content", "messages_code_fts.content"],
            "{:?}",
            leaked.share_profile
        );
        let details = leaked.checks.share_profile.details.unwrap_or_default();
        assert!(
            details.contains("'public'") && !details.contains("alice@"),
            "the failure names surfaces and counts, never values: {details}"
        );

        // Team keeps hostnames but removes email addresses.
        let team = plaintext_site(&source_path, temp_dir.path(), ShareProfile::Team)?;
        tamper(
            &team,
            "UPDATE messages SET content = content || ' via https://build.internal.example'",
        )?;
        let kept = verify_bundle(&team, false)?;
        assert!(kept.checks.share_profile.passed, "{:?}", kept.share_profile);
        tamper(
            &team,
            "UPDATE conversations SET title = title || ' (alice@example.com)'",
        )?;
        let removed = verify_bundle(&team, false)?;
        assert_eq!(
            removed.share_profile.residual.keys().collect::<Vec<_>>(),
            ["conversations.title"]
        );

        // A profile verification cannot check fails; no profile only warns.
        tamper(
            &team,
            "UPDATE export_meta SET value = 'custom' WHERE key = 'share_profile'",
        )?;
        let unknown = verify_bundle(&team, false)?;
        assert!(!unknown.checks.share_profile.passed);
        assert!(!unknown.share_profile.rescanned);
        tamper(&team, "DELETE FROM export_meta WHERE key = 'share_profile'")?;
        let undeclared = verify_bundle(&team, false)?;
        assert!(undeclared.checks.share_profile.passed);
        assert_eq!(undeclared.share_profile.declared, None);
        assert!(
            undeclared
                .warnings
                .iter()
                .any(|warning| warning.contains("records no share profile")),
            "{:?}",
            undeclared.warnings
        );
        Ok(())
    }

    #[test]
    fn unchosen_share_profile_defaults_to_strictest_for_plaintext() {
        assert_eq!(ShareProfile::default_for(false), ShareProfile::Public);
        assert_eq!(ShareProfile::default_for(true), ShareProfile::Team);
    }
}
