//! Read a few rows and what they refer to, one table per statement.
//!
//! FrankenSQLite answers a join of several tables by loading every one of them
//! completely, whatever rows its IN list names. Joined to `messages`, a search
//! for ten hits read the whole archive. A list of keys on a single table is a
//! seek per key, so search looks rows up here and puts them together itself.
use super::*;
use crate::search::query::sql_rowid_literal_list;

const KEYS_PER_STATEMENT: usize = 256;

/// The rows of `select` whose integer key is one of `ids`. The key has to be
/// the first selected column. Unknown IDs have no entry.
pub(crate) fn rows_by_id(
    query: &mut impl FnMut(&str, &[SqliteValue]) -> Result<Vec<FrankenRow>>,
    select: &str,
    key: &str,
    ids: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, FrankenRow>> {
    let mut ids: Vec<i64> = ids.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut found = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(KEYS_PER_STATEMENT) {
        let sql = format!(
            "{select} WHERE {key} IN ({})",
            sql_rowid_literal_list(chunk)
        );
        for row in query(&sql, &[])? {
            found.insert(row.get_typed(0)?, row);
        }
    }
    Ok(found)
}

pub(crate) fn integer(row: &FrankenRow, column: usize) -> Option<i64> {
    match row.get(column) {
        Some(SqliteValue::Integer(value)) => Some(*value),
        _ => None,
    }
}

fn text(row: &FrankenRow, column: usize) -> Option<&str> {
    match row.get(column) {
        Some(SqliteValue::Text(value)) => Some(value.as_ref()),
        _ => None,
    }
}

/// The agents, workspaces and sources that conversation rows refer to. A
/// reference without a row reads as `None`, like the NULL of a LEFT JOIN.
#[derive(Default)]
pub(crate) struct Dimensions {
    agents: HashMap<i64, Option<FrankenRow>>,
    workspaces: HashMap<i64, Option<FrankenRow>>,
    sources: HashMap<String, Option<FrankenRow>>,
}

/// Where a conversation row holds its agent, workspace and source ID. Names
/// that are not wanted are not read.
#[derive(Clone, Copy)]
pub(crate) struct DimensionColumns {
    pub(crate) agent: Option<usize>,
    pub(crate) workspace: Option<usize>,
    pub(crate) source: usize,
}

impl Dimensions {
    /// Read what `conversations` refer to and was not read before. `source`
    /// lists the wanted columns of `sources` after its ID.
    pub(crate) fn load<'row>(
        &mut self,
        query: &mut impl FnMut(&str, &[SqliteValue]) -> Result<Vec<FrankenRow>>,
        conversations: impl IntoIterator<Item = &'row FrankenRow>,
        columns: DimensionColumns,
        source: &str,
    ) -> Result<()> {
        let mut agents = HashSet::new();
        let mut workspaces = HashSet::new();
        for row in conversations {
            agents.extend(columns.agent.and_then(|column| integer(row, column)));
            workspaces.extend(columns.workspace.and_then(|column| integer(row, column)));
            // Their IDs are text, and an archive has only a few.
            if let Some(id) = text(row, columns.source)
                && !self.sources.contains_key(id)
            {
                let sql = format!("SELECT id, {source} FROM sources WHERE id = ?1");
                let found = query(&sql, &[SqliteValue::from(id)])?.into_iter().next();
                self.sources.insert(id.to_owned(), found);
            }
        }
        for (wanted, known, select) in [
            (agents, &mut self.agents, "SELECT id, slug FROM agents"),
            (
                workspaces,
                &mut self.workspaces,
                "SELECT id, path FROM workspaces",
            ),
        ] {
            let missing = wanted
                .into_iter()
                .filter(|id| !known.contains_key(id))
                .collect::<Vec<_>>();
            let mut found = rows_by_id(query, select, "id", missing.iter().copied())?;
            known.extend(missing.into_iter().map(|id| (id, found.remove(&id))));
        }
        Ok(())
    }

    pub(crate) fn agent(&self, id: Option<i64>) -> Option<&SqliteValue> {
        self.agents.get(&id?)?.as_ref()?.get(1)
    }

    pub(crate) fn workspace(&self, id: Option<i64>) -> Option<&SqliteValue> {
        self.workspaces.get(&id?)?.as_ref()?.get(1)
    }

    /// Column `column` of the list given to `load`, for the source that
    /// `conversation` names.
    pub(crate) fn source(
        &self,
        conversation: &FrankenRow,
        columns: DimensionColumns,
        column: usize,
    ) -> Option<&SqliteValue> {
        self.sources
            .get(text(conversation, columns.source)?)?
            .as_ref()?
            .get(column + 1)
    }
}

/// The text of a dimension, or `None` where a join would have given NULL.
pub(crate) fn dimension_text(value: Option<&SqliteValue>) -> Option<String> {
    match value {
        Some(SqliteValue::Text(text)) => Some(text.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which steps of a program a run can get to. After an index lookup the
    /// engine still writes out a full scan, behind a jump that always skips it.
    /// Any opcode not known to be free of jumps counts as one, so this can only
    /// report too many steps.
    fn steps_that_can_run(program: &[(String, i64, i64)]) -> Vec<bool> {
        const NO_JUMP: [&str; 10] = [
            "Close",
            "Column",
            "IdxRowid",
            "Integer",
            "MakeRecord",
            "Null",
            "OpenRead",
            "ResultRow",
            "Rowid",
            "Transaction",
        ];
        let mut runs = vec![false; program.len()];
        let mut open = vec![0];
        while let Some(at) = open.pop() {
            let Some((op, _, target)) = program.get(at) else {
                continue;
            };
            if std::mem::replace(&mut runs[at], true) {
                continue;
            }
            if !NO_JUMP.contains(&op.as_str())
                && let Ok(target) = usize::try_from(*target)
            {
                open.push(target);
            }
            if op != "Goto" && op != "Halt" {
                open.push(at + 1);
            }
        }
        runs
    }

    #[test]
    fn a_scan_behind_a_jump_that_always_skips_it_does_not_run() {
        let program = |skip: i64| {
            [
                ("Init", 0, 9),
                ("SeekGE", 1, 4),
                ("SeekRowid", 0, 4),
                ("Next", 1, 2),
                ("Goto", 0, skip),
                ("Rewind", 0, 7),
                ("Next", 0, 6),
                ("Halt", 0, 0),
            ]
            .map(|(op, p1, p2)| (op.to_string(), p1, p2))
        };
        assert!(!steps_that_can_run(&program(7))[5]);
        assert!(steps_that_can_run(&program(5))[5]);
    }

    /// A seek per key is the reason for this module. The compiled program
    /// decides: EXPLAIN QUERY PLAN can say SCAN where the engine seeks.
    #[test]
    fn keyed_reads_never_walk_a_table() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&directory.path().join("archive.db"))?;
        for (table, sql) in [
            (
                "messages",
                "SELECT id, content FROM messages WHERE id IN (3,99,100000)",
            ),
            (
                "messages",
                "SELECT id, content FROM messages WHERE conversation_id = 3 AND idx IN (4,9)",
            ),
            (
                "conversations",
                "SELECT c.id, c.title FROM conversations c WHERE c.id IN (3,99)",
            ),
            (
                "conversations",
                "SELECT c.id, substr(c.title, 1, 512), COALESCE(c.source_path, ''), NULL
                 FROM conversations c WHERE c.id IN (3,99)",
            ),
            ("agents", "SELECT id, slug FROM agents WHERE id IN (3,99)"),
            (
                "workspaces",
                "SELECT id, path FROM workspaces WHERE id IN (3,99)",
            ),
            (
                "semantic_conversation_changes",
                "SELECT conversation_id, invalidation_seq FROM semantic_conversation_changes
                 WHERE conversation_id IN (3,99)",
            ),
            ("sources", "SELECT id, kind FROM sources WHERE id = 'local'"),
        ] {
            let program: Vec<(String, i64, i64)> =
                storage
                    .raw()
                    .query_map_collect(&format!("EXPLAIN {sql}"), fparams![], |row| {
                        Ok((row.get_typed(1)?, row.get_typed(2)?, row.get_typed(3)?))
                    })?;
            let root: i64 = storage.raw().query_row_map(
                "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = ?1",
                fparams![table],
                |row| row.get_typed(0),
            )?;
            let cursor = program
                .iter()
                .find_map(|(op, p1, p2)| (op == "OpenRead" && *p2 == root).then_some(*p1))
                .with_context(|| format!("{sql} does not open {table}: {program:?}"))?;
            let on_table: Vec<&str> = program
                .iter()
                .zip(steps_that_can_run(&program))
                .filter(|((_, p1, _), runs)| *p1 == cursor && *runs)
                .map(|((op, _, _), _)| op.as_str())
                .collect();
            assert!(
                on_table
                    .iter()
                    .any(|op| op.starts_with("Seek") || *op == "NotExists"),
                "{sql}: {program:?}"
            );
            assert!(
                !on_table.contains(&"Rewind") && !on_table.contains(&"Last"),
                "{sql}: {program:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn keyed_reads_split_long_lists_and_skip_unknown_rows() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&directory.path().join("archive.db"))?;
        let connection = storage.raw();
        for start in [1_i64, 301] {
            let tuples = (start..start + 300)
                .map(|id| format!("({id}, '/work/{id}')"))
                .collect::<Vec<_>>();
            connection.execute(&format!(
                "INSERT INTO workspaces(id, path) VALUES {}",
                tuples.join(",")
            ))?;
        }
        let mut statements = 0;
        let mut query = |sql: &str, values: &[SqliteValue]| {
            statements += 1;
            Ok(connection.query_with_params(sql, values)?)
        };
        let found = rows_by_id(
            &mut query,
            "SELECT id, path FROM workspaces",
            "id",
            (1..=600).chain([7, 9000]),
        )?;
        assert_eq!(found.len(), 600);
        assert_eq!(found[&257].get_typed::<String>(1)?, "/work/257");
        assert!(rows_by_id(&mut query, "SELECT id FROM workspaces", "id", [])?.is_empty());
        assert_eq!(statements, 3);
        Ok(())
    }
}
