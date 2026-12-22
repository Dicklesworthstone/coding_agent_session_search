//! Publish parent proofs without joining the entire message archive.
//!
//! FrankenSQLite's generic multi-table LEFT JOIN can materialize inputs before
//! applying a keyset predicate or LIMIT. Page the message rowid directly, then
//! seek only the parent and dimension rows referenced by that page.

use super::*;

const PAGE_SIZE: usize = 1024;
const MAX_CACHED_PARENTS: usize = 4096;
const MAX_CACHED_DIMENSIONS: usize = 4096;
const FIRST_PAGE: &str =
    "SELECT id, conversation_id, idx, created_at, role FROM messages ORDER BY id LIMIT ?1";
const NEXT_PAGE: &str = "SELECT id, conversation_id, idx, created_at, role FROM messages WHERE id > ?1 ORDER BY id LIMIT ?2";
const CONVERSATION: &str = "SELECT started_at, source_path, external_id, title, agent_id, workspace_id, source_id, origin_host FROM conversations WHERE id = ?1";
const AGENT: &str = "SELECT slug FROM agents WHERE id = ?1";
const WORKSPACE: &str = "SELECT path FROM workspaces WHERE id = ?1";
const SOURCE: &str = "SELECT kind, host_label, machine_id FROM sources WHERE id = ?1";
const EXTRAS: &str = "SELECT extra_json, extra_bin FROM messages WHERE id = ?1";

#[derive(Default)]
struct DimensionCache {
    agents: HashMap<i64, Option<FrankenRow>>,
    workspaces: HashMap<i64, Option<FrankenRow>>,
    sources: HashMap<String, Option<FrankenRow>>,
}

impl DimensionCache {
    fn read_int_dimension(
        connection: &FrankenConnection,
        sql: &str,
        key: &SqliteValue,
        cache: &mut HashMap<i64, Option<FrankenRow>>,
    ) -> Result<Option<FrankenRow>> {
        if key.is_null() {
            return Ok(None);
        }
        if let SqliteValue::Integer(id) = key {
            if let Some(hit) = cache.get(id) {
                return Ok(hit.clone());
            }
            let row = connection
                .query_row_with_params(sql, std::slice::from_ref(key))
                .optional()?;
            if cache.len() >= MAX_CACHED_DIMENSIONS {
                cache.clear();
            }
            cache.insert(*id, row.clone());
            return Ok(row);
        }
        Ok(connection
            .query_row_with_params(sql, std::slice::from_ref(key))
            .optional()?)
    }

    fn read_text_dimension(
        connection: &FrankenConnection,
        sql: &str,
        key: &SqliteValue,
        cache: &mut HashMap<String, Option<FrankenRow>>,
    ) -> Result<Option<FrankenRow>> {
        if key.is_null() {
            return Ok(None);
        }
        if let SqliteValue::Text(id) = key {
            let id_str: &str = id.as_ref();
            if let Some(hit) = cache.get(id_str) {
                return Ok(hit.clone());
            }
            let row = connection
                .query_row_with_params(sql, std::slice::from_ref(key))
                .optional()?;
            if cache.len() >= MAX_CACHED_DIMENSIONS {
                cache.clear();
            }
            cache.insert(id_str.to_owned(), row.clone());
            return Ok(row);
        }
        Ok(connection
            .query_row_with_params(sql, std::slice::from_ref(key))
            .optional()?)
    }
}

struct Parent {
    conversation: FrankenRow,
    agent: Option<FrankenRow>,
    workspace: Option<FrankenRow>,
    source: Option<FrankenRow>,
}

fn nullable(row: Option<&FrankenRow>, column: usize) -> &SqliteValue {
    row.map_or(&SqliteValue::Null, |r| &r.values()[column])
}

impl Parent {
    fn read(
        connection: &FrankenConnection,
        id: i64,
        dimensions: &mut DimensionCache,
    ) -> Result<Option<Self>> {
        let Some(conversation) = connection
            .query_row_with_params(CONVERSATION, &[id.into()])
            .optional()?
        else {
            // The reader's inner join excludes messages without a parent.
            return Ok(None);
        };
        let agent_key = conversation.get(4).context("missing agent dimension key")?;
        let workspace_key = conversation
            .get(5)
            .context("missing workspace dimension key")?;
        let source_key = conversation
            .get(6)
            .context("missing source dimension key")?;
        let agent = DimensionCache::read_int_dimension(
            connection,
            AGENT,
            agent_key,
            &mut dimensions.agents,
        )?;
        let workspace = DimensionCache::read_int_dimension(
            connection,
            WORKSPACE,
            workspace_key,
            &mut dimensions.workspaces,
        )?;
        let source = DimensionCache::read_text_dimension(
            connection,
            SOURCE,
            source_key,
            &mut dimensions.sources,
        )?;
        Ok(Some(Self {
            agent,
            workspace,
            source,
            conversation,
        }))
    }

    fn digest(
        &self,
        connection: &FrankenConnection,
        message: &FrankenRow,
    ) -> Result<(i64, [u8; 32])> {
        // The publication and lookup sides feed the same raw fields into the
        // versioned digest. Missing LEFT JOIN rows contribute NULL, including
        // when a non-null foreign key has no matching dimension.
        let [id, parent, idx, created_at, role] = message.values() else {
            bail!("unexpected semantic proof message projection");
        };
        let [
            start,
            path,
            external_id,
            title,
            agent_id,
            workspace_id,
            source_id,
            origin_host,
        ] = self.conversation.values()
        else {
            bail!("unexpected semantic proof conversation projection");
        };
        semantic_parent_digest(
            [id, parent, idx, start, created_at, agent_id, workspace_id],
            [
                path,
                external_id,
                title,
                nullable(self.agent.as_ref(), 0),
                nullable(self.workspace.as_ref(), 0),
                source_id,
                origin_host,
                nullable(self.source.as_ref(), 0),
                nullable(self.source.as_ref(), 1),
                nullable(self.source.as_ref(), 2),
                role,
            ],
            || {
                let row = connection.query_row_with_params(EXTRAS, std::slice::from_ref(id))?;
                Ok(franken_read_message_extra_compat(&row, 0, 1))
            },
        )
    }
}

/// Visit parent proofs in ascending message-ID order. The caller owns the
/// committed read snapshot for all component reads and the entire visit.
pub fn visit_semantic_parent_identities(
    connection: &FrankenConnection,
    mut visit: impl FnMut(i64, [u8; 32]) -> Result<()>,
) -> Result<()> {
    let mut after = None;
    let mut dimensions = DimensionCache::default();
    let mut parents: HashMap<i64, Option<Parent>> = HashMap::new();
    loop {
        let rows = match after {
            None => connection.query_with_params(FIRST_PAGE, &[(PAGE_SIZE as i64).into()])?,
            Some(last) => connection.query_with_params(
                NEXT_PAGE,
                &[SqliteValue::from(last), (PAGE_SIZE as i64).into()],
            )?,
        };
        let exhausted = rows.len() < PAGE_SIZE;
        for message in rows {
            let id: i64 = message.get_typed(0)?;
            anyhow::ensure!(
                after.is_none_or(|last| id > last),
                "semantic parent stream is not ordered"
            );
            after = Some(id);
            let Some(parent_id) = message.get_typed::<Option<i64>>(1)? else {
                continue;
            };
            if !parents.contains_key(&parent_id) {
                if parents.len() >= MAX_CACHED_PARENTS {
                    parents.clear();
                }
                let loaded = Parent::read(connection, parent_id, &mut dimensions)?;
                parents.insert(parent_id, loaded);
            }
            if let Some(Some(parent)) = parents.get(&parent_id) {
                let (message_id, proof) = parent.digest(connection, &message)?;
                visit(message_id, proof)?;
            }
        }
        if exhausted {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_proof_page_seeks_and_never_sorts_the_archive() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&directory.path().join("archive.db"))?;
        let ops = storage.raw().query_map_collect(
            &format!("EXPLAIN {NEXT_PAGE}"),
            fparams![1000_i64, 1024_i64],
            |row| row.get_typed::<String>(1),
        )?;
        assert!(ops.iter().any(|op| op == "SeekGT"), "{ops:?}");
        assert!(
            !ops.iter().any(|op| matches!(
                op.as_str(),
                "Rewind" | "SorterOpen" | "OpenEphemeral" | "OpenAutoindex"
            )),
            "{ops:?}"
        );
        // Source ids are text primary keys. Check the index and rowid seeks
        // together, since parent hydration must not scan all remote sources.
        let source_ops = storage.raw().query_map_collect(
            &format!("EXPLAIN {SOURCE}"),
            fparams![LOCAL_SOURCE_ID],
            |row| row.get_typed::<String>(1),
        )?;
        for seek in ["SeekGE", "SeekRowid"] {
            assert!(source_ops.iter().any(|op| op == seek), "{source_ops:?}");
        }
        Ok(())
    }

    #[test]
    fn gh565_parent_proof_pages_preserve_sparse_rows_and_missing_dimensions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&directory.path().join("archive.db"))?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace = storage.ensure_workspace(Path::new("/fixture/東京"), None)?;
        let connection = storage.raw();
        // Older archives can carry unresolved foreign keys. Keep the real
        // canonical schema and exercise its reader contract for those rows.
        connection.execute("PRAGMA foreign_keys = OFF")?;
        connection.execute_with_params(
            "INSERT INTO conversations
             (id, agent_id, workspace_id, source_id, external_id, title,
              source_path, started_at, origin_host)
             VALUES
             (10, ?1, ?2, 'local', 'full-parent', 'café 東京', '/fixture/full.jsonl', 1000, 'host-a'),
             (20, ?1, NULL, 'local', NULL, NULL, '/fixture/nullable.jsonl', NULL, NULL),
             (30, 900001, 900002, 'missing-source', 'missing-dimensions', '', '/fixture/missing.jsonl', 0, '')",
            &[agent.into(), workspace.into()],
        )?;
        let ordinals = (1_i64..=1030).collect::<Vec<_>>();
        for chunk in ordinals.chunks(64) {
            let mut values = Vec::with_capacity(chunk.len() * 5);
            let mut tuples = Vec::with_capacity(chunk.len());
            for (position, &ordinal) in chunk.iter().enumerate() {
                // Skip a missing parent on both sides of the production page
                // boundary. Sparse IDs must remain rowid cursors, not offsets.
                let parent = if matches!(ordinal, 1024 | 1025) {
                    900003_i64
                } else {
                    [10_i64, 20, 30][(ordinal % 3) as usize]
                };
                let first = position * 5 + 1;
                tuples.push(format!(
                    "(?{}, ?{}, ?{}, ?{}, ?{}, 'canonical body')",
                    first,
                    first + 1,
                    first + 2,
                    first + 3,
                    first + 4
                ));
                values.extend([
                    SqliteValue::from(ordinal * 11),
                    SqliteValue::from(parent),
                    SqliteValue::from(ordinal),
                    SqliteValue::from(if ordinal % 2 == 0 {
                        "assistant"
                    } else {
                        "user"
                    }),
                    if ordinal % 2 == 0 {
                        SqliteValue::from(0_i64)
                    } else {
                        SqliteValue::Null
                    },
                ]);
            }
            let mut write = connection.transaction()?;
            write.execute_with_params(
                &format!(
                    "INSERT INTO messages (id, conversation_id, idx, role, created_at, content) VALUES {}",
                    tuples.join(",")
                ),
                &values,
            )?;
            write.commit()?;
        }
        connection.execute("PRAGMA foreign_keys = ON")?;

        let mut read = connection.transaction()?;
        let ids = ordinals
            .iter()
            .map(|ordinal| ordinal * 11)
            .collect::<Vec<_>>();
        let oracle = joined_semantic_parent_identities(connection, &ids)?;
        assert_eq!(
            lookup_semantic_parent_identities_in_connection(connection, &ids)?,
            oracle
        );
        assert_eq!(oracle.len(), 1028);
        for orphan in [1024 * 11, 1025 * 11] {
            assert!(!oracle.contains_key(&orphan));
        }
        let expected = ids
            .iter()
            .filter_map(|id| oracle.get(id).map(|digest| (*id, *digest)))
            .collect::<Vec<_>>();
        let mut streamed = Vec::new();
        visit_semantic_parent_identities(connection, |id, digest| {
            streamed.push((id, digest));
            Ok(())
        })?;
        assert_eq!(streamed, expected);

        let stop_at = 1027 * 11;
        let mut delivered = Vec::new();
        let error = visit_semantic_parent_identities(connection, |id, _| {
            delivered.push(id);
            if id == stop_at {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "stop parent proof after the page boundary",
                )
                .into());
            }
            Ok(())
        })
        .expect_err("the consumer's failure must abort publication");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::Interrupted)
        );
        assert_eq!(
            delivered,
            expected
                .iter()
                .map(|(id, _)| *id)
                .take_while(|id| *id <= stop_at)
                .collect::<Vec<_>>()
        );
        let mut retried = Vec::new();
        visit_semantic_parent_identities(connection, |id, digest| {
            retried.push((id, digest));
            Ok(())
        })?;
        assert_eq!(retried, expected);
        read.rollback()?;
        drop(read);
        storage.close_without_checkpoint()?;
        Ok(())
    }
}
