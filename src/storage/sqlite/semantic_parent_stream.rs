//! Publish parent proofs without joining the entire message archive.
//!
//! FrankenSQLite's generic multi-table LEFT JOIN can materialize inputs before
//! applying a keyset predicate or LIMIT. Page the message rowid directly, then
//! seek only the parent and dimension rows referenced by that page.

use super::*;

const PAGE_SIZE: usize = 1024;
const FIRST_PAGE: &str =
    "SELECT id, conversation_id, idx, created_at, role FROM messages ORDER BY id LIMIT ?1";
const NEXT_PAGE: &str = "SELECT id, conversation_id, idx, created_at, role FROM messages WHERE id > ?1 ORDER BY id LIMIT ?2";
const CONVERSATION: &str = "SELECT started_at, source_path, external_id, title, agent_id, workspace_id, source_id, origin_host FROM conversations WHERE id = ?1";
const AGENT: &str = "SELECT slug FROM agents WHERE id = ?1";
const WORKSPACE: &str = "SELECT path FROM workspaces WHERE id = ?1";
const SOURCE: &str = "SELECT kind, host_label, machine_id FROM sources WHERE id = ?1";
const EXTRAS: &str = "SELECT extra_json, extra_bin FROM messages WHERE id = ?1";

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
    fn read(connection: &FrankenConnection, id: i64) -> Result<Option<Self>> {
        let Some(conversation) = connection
            .query_row_with_params(CONVERSATION, &[id.into()])
            .optional()?
        else {
            // The reader's inner join excludes messages without a parent.
            return Ok(None);
        };
        let dimension = |sql: &str, column| -> Result<Option<FrankenRow>> {
            let key = conversation.get(column).context("missing dimension key")?;
            if key.is_null() {
                return Ok(None);
            }
            Ok(connection
                .query_row_with_params(sql, std::slice::from_ref(key))
                .optional()?)
        };
        Ok(Some(Self {
            agent: dimension(AGENT, 4)?,
            workspace: dimension(WORKSPACE, 5)?,
            source: dimension(SOURCE, 6)?,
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
    loop {
        let rows = match after {
            None => connection.query_with_params(FIRST_PAGE, &[(PAGE_SIZE as i64).into()])?,
            Some(last) => connection.query_with_params(
                NEXT_PAGE,
                &[SqliteValue::from(last), (PAGE_SIZE as i64).into()],
            )?,
        };
        let exhausted = rows.len() < PAGE_SIZE;
        let mut parents = HashMap::new();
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
            let parent = match parents.entry(parent_id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Parent::read(connection, parent_id)?)
                }
            };
            if let Some(parent) = parent {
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
}
