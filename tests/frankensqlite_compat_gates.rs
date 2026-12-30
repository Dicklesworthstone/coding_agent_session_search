//! Frankensqlite Compatibility Gate Tests
//!
//! These tests verify that frankensqlite (pure-Rust SQLite) can handle the
//! critical features cass depends on. This is a BLOCKING RISK GATE for the
//! frankensqlite migration (Track 3).
//!
//! Gate 1: FTS5 full-text search (CREATE VIRTUAL TABLE, MATCH, highlight, etc.)
//! Gate 2: Existing C SQLite database file compatibility (read rusqlite-created DBs)

use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::Connection as FrankenConnection;
use coding_agent_search::franken_sync::compat::RowExt;
use fsqlite_types::value::SqliteValue;
use std::fmt::Write as _;

use coding_agent_search::storage::sqlite::{CURRENT_SCHEMA_VERSION, FrankenStorage, SqliteStorage};

#[test]
fn rusqlite_is_dev_dependency_only() {
    let manifest: toml::Table =
        toml::from_str(include_str!("../Cargo.toml")).expect("parse Cargo.toml");
    let dependencies = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .expect("Cargo.toml dependencies table");
    assert!(
        !dependencies.contains_key("rusqlite"),
        "rusqlite must not ship as a normal production dependency; \
         keep C-SQLite interop coverage in dev-dependencies only"
    );

    let dev_dependencies = manifest
        .get("dev-dependencies")
        .and_then(toml::Value::as_table)
        .expect("Cargo.toml dev-dependencies table");
    assert!(
        dev_dependencies.contains_key("rusqlite"),
        "rusqlite should remain available to tests that build legacy \
         C-SQLite fixture databases"
    );
}

/// The fsqlite engine family resolves from exact published package versions
/// for every direct and transitive consumer (registry-only since the 0.3.14
/// pin, 5acc0dc6 — no git source, no patch redirect; build.rs rejects
/// fsqlite-family registry patches and duplicate family resolution).
/// Freeze the complete source identity across the manifest, lockfile,
/// build-time validator, and dependency contract so a partial bump cannot
/// silently bifurcate the engine family.
#[test]
fn frankensqlite_registry_source_identity_is_exact_and_coherent() {
    const FACADE_REQUIREMENT: &str = "=0.5.1";
    const TYPES_REQUIREMENT: &str = "=0.5.1";
    const EXPECTED_FACADE_FEATURES: &[&str] = &["fts5", "async-api"];

    let manifest: toml::Table =
        toml::from_str(include_str!("../Cargo.toml")).expect("parse Cargo.toml");
    for (table_name, dependency_name, package_name, requirement) in [
        (
            "dependencies",
            "frankensqlite",
            "fsqlite",
            FACADE_REQUIREMENT,
        ),
        (
            "dependencies",
            "fsqlite-types",
            "fsqlite-types",
            TYPES_REQUIREMENT,
        ),
        (
            "dev-dependencies",
            "fsqlite-types",
            "fsqlite-types",
            TYPES_REQUIREMENT,
        ),
    ] {
        let dependency = manifest
            .get(table_name)
            .and_then(toml::Value::as_table)
            .and_then(|table| table.get(dependency_name))
            .and_then(toml::Value::as_table)
            .expect("missing structured dependency entry");
        assert_eq!(
            dependency.get("package").and_then(toml::Value::as_str),
            Some(package_name),
            "{dependency_name} package identity drifted in [{table_name}]"
        );
        assert_eq!(
            dependency.get("version").and_then(toml::Value::as_str),
            Some(requirement),
            "{dependency_name} declared version drifted in [{table_name}]"
        );
        assert!(
            dependency.get("git").is_none()
                && dependency.get("rev").is_none()
                && dependency.get("path").is_none()
                && dependency.get("branch").is_none()
                && dependency.get("tag").is_none(),
            "{dependency_name} in [{table_name}] must resolve from the exact \
             crates.io release, not a source override"
        );
    }

    // The facade keeps its reviewed feature set.
    let facade = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("frankensqlite"))
        .and_then(toml::Value::as_table)
        .expect("missing frankensqlite facade entry");
    let features: Vec<&str> = facade
        .get("features")
        .and_then(toml::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(toml::Value::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert_eq!(
        features, EXPECTED_FACADE_FEATURES,
        "fsqlite facade feature set drifted"
    );

    // No [patch] section may redirect the fsqlite family (build.rs rejects
    // fsqlite-family registry patches too).
    assert!(
        manifest.get("patch").is_none(),
        "a [patch] section bifurcates the fsqlite family; the family must \
         resolve from crates.io"
    );

    let lockfile: toml::Value =
        toml::from_str(include_str!("../Cargo.lock")).expect("parse Cargo.lock");
    let packages = lockfile
        .get("package")
        .and_then(toml::Value::as_array)
        .expect("Cargo.lock package array");
    let resolved_fsqlite: Vec<_> = packages
        .iter()
        .filter(|package| {
            package
                .get("name")
                .and_then(toml::Value::as_str)
                .is_some_and(|name| name == "fsqlite" || name.starts_with("fsqlite-"))
        })
        .collect();
    assert!(
        !resolved_fsqlite.is_empty(),
        "Cargo.lock must contain the FrankenSQLite package family"
    );
    let mut seen_names = std::collections::BTreeSet::new();
    for package in resolved_fsqlite {
        let name = package["name"].as_str().expect("locked package name");
        let expected_version = "0.5.1";
        assert!(
            seen_names.insert(name.to_string()),
            "Cargo.lock resolves more than one version of {name}"
        );
        assert_eq!(
            package.get("version").and_then(toml::Value::as_str),
            Some(expected_version),
            "{name} resolved at a different version than the published 0.5.1 family contract"
        );
        let source = package
            .get("source")
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        assert_eq!(
            source, "registry+https://github.com/rust-lang/crates.io-index",
            "{name} resolved away from the pinned crates.io release"
        );
    }

    let build_contract = include_str!("../build.rs");
    assert!(
        build_contract.contains("expected_version: \"0.5.1\"")
            && !build_contract.contains("expected_version: \"0.4.12\"")
            && !build_contract.contains("expected_version: \"0.4.9\"")
            && !build_contract.contains("expected_version: \"0.4.7\"")
            && !build_contract.contains("expected_version: \"0.4.6\"")
            && !build_contract.contains("expected_version: \"0.4.4\"")
            && !build_contract.contains("expected_version: \"0.4.2\"")
            && !build_contract.contains("expected_version: \"0.4.0\"")
            && build_contract.contains("expected_features: &[\"fts5\", \"async-api\"]"),
        "build.rs must validate the exact FrankenSQLite crates.io identity"
    );
    let readme = include_str!("../README.md");
    assert!(
        readme.contains(FACADE_REQUIREMENT) && readme.contains(TYPES_REQUIREMENT),
        "README must document both exact fsqlite facade and shared-types pins"
    );
}

/// Exercise the exact API that disappeared from the same-version registry
/// archive. A missing database must remain missing, while an existing database
/// must reopen without schema initialization and retain its rows.
#[test]
fn frankensqlite_existing_schema_only_open_never_creates_and_reopens_exact_data() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let missing_path = dir.path().join("must-remain-missing.db");
    let missing = missing_path.to_string_lossy();
    let error = match FrankenConnection::open_existing_schema_only(missing.as_ref()) {
        Err(error) => error,
        Ok(_) => unreachable!("existing-only open must reject a missing database"),
    };
    assert!(
        !missing_path.exists(),
        "existing-only open must not create or zero-initialize a missing path"
    );
    assert!(
        !error.to_string().trim().is_empty(),
        "missing-path rejection must be actionable"
    );

    let database_path = dir.path().join("existing.db");
    {
        let path = database_path.to_string_lossy();
        let conn = FrankenConnection::open(path.as_ref()).expect("create fixture database");
        conn.execute("CREATE TABLE exact_rows(id INTEGER PRIMARY KEY, value TEXT NOT NULL)")
            .expect("create exact_rows");
        conn.execute("INSERT INTO exact_rows(id, value) VALUES (7, 'preserved')")
            .expect("insert exact row");
    }
    let size_before = std::fs::metadata(&database_path)
        .expect("fixture database metadata")
        .len();
    {
        let path = database_path.to_string_lossy();
        let reopened = FrankenConnection::open_existing_schema_only(path.as_ref())
            .expect("reopen existing database without schema initialization");
        let rows = reopened
            .query("SELECT id, value FROM exact_rows")
            .expect("query exact preserved row");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get(0), Some(&SqliteValue::Integer(7)));
        assert_eq!(rows[0].get(1), Some(&SqliteValue::Text("preserved".into())));
    }
    assert_eq!(
        std::fs::metadata(&database_path)
            .expect("reopened database metadata")
            .len(),
        size_before,
        "schema-only reopen must not replace or truncate the database"
    );
}

/// Exercise the existing-only contract beyond a toy single-page fixture. The
/// durable database/WAL bundle spans thousands of pages so an implementation
/// that accidentally recreates, truncates, or only partially reopens the
/// archive cannot satisfy the count, sentinel, and artifact checks.
#[test]
fn frankensqlite_existing_schema_only_reopens_large_archive_without_truncation() {
    const ROW_COUNT: i64 = 2_048;
    const PAYLOAD_BYTES: usize = 4_096;
    const MINIMUM_DATABASE_BYTES: u64 = 8 * 1024 * 1024;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let database_path = dir.path().join("large-existing.db");
    {
        let path = database_path.to_string_lossy();
        let conn = FrankenConnection::open(path.as_ref()).expect("create large fixture database");
        conn.execute(
            "CREATE TABLE archive_rows(
                id INTEGER PRIMARY KEY,
                payload TEXT NOT NULL
            )",
        )
        .expect("create archive_rows");
        conn.execute("BEGIN")
            .expect("begin large fixture transaction");
        for id in 0..ROW_COUNT {
            let payload = format!("{id:08}:{}", "x".repeat(PAYLOAD_BYTES.saturating_sub(9)));
            conn.execute_with_params(
                "INSERT INTO archive_rows(id, payload) VALUES (?1, ?2)",
                &[SqliteValue::Integer(id), SqliteValue::Text(payload.into())],
            )
            .expect("insert large fixture row");
        }
        conn.execute("COMMIT")
            .expect("commit large fixture transaction");
    }

    let suffixed_path = |suffix: &str| {
        let mut path = database_path.as_os_str().to_owned();
        path.push(suffix);
        std::path::PathBuf::from(path)
    };
    let durable_artifact_paths = [
        database_path.clone(),
        suffixed_path("-journal"),
        suffixed_path("-wal"),
        suffixed_path("-wal-fec"),
    ];
    let snapshot_durable_artifacts = || -> std::io::Result<Vec<Option<Vec<u8>>>> {
        durable_artifact_paths
            .iter()
            .map(|artifact_path| match std::fs::read(artifact_path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(std::io::Error::new(
                    error.kind(),
                    format!(
                        "snapshot durable artifact {}: {error}",
                        artifact_path.display()
                    ),
                )),
            })
            .collect()
    };
    let durable_before =
        snapshot_durable_artifacts().expect("snapshot durable artifacts before reopen");
    let size_before = durable_before
        .iter()
        .filter_map(|artifact| artifact.as_ref())
        .map(Vec::len)
        .sum::<usize>();
    assert!(
        size_before
            >= usize::try_from(MINIMUM_DATABASE_BYTES).expect("minimum database size fits usize"),
        "large reopen fixture's durable database/WAL bundle must span at least \
         {MINIMUM_DATABASE_BYTES} bytes, got {size_before}"
    );

    {
        let path = database_path.to_string_lossy();
        let reopened = FrankenConnection::open_existing_schema_only(path.as_ref())
            .expect("reopen large database without schema initialization");
        let count = reopened
            .query("SELECT COUNT(*) FROM archive_rows")
            .expect("count reopened large archive rows");
        assert_eq!(
            count.first().and_then(|row| row.get(0)),
            Some(&SqliteValue::Integer(ROW_COUNT)),
            "existing-only reopen lost archive rows"
        );

        for id in [0, ROW_COUNT / 2, ROW_COUNT - 1] {
            let rows = reopened
                .query_with_params(
                    "SELECT payload FROM archive_rows WHERE id = ?1",
                    &[SqliteValue::Integer(id)],
                )
                .expect("query reopened large archive sentinel");
            assert_eq!(rows.len(), 1, "missing sentinel row {id}");
            let expected = SqliteValue::Text(
                format!("{id:08}:{}", "x".repeat(PAYLOAD_BYTES.saturating_sub(9))).into(),
            );
            assert_eq!(
                rows.first().and_then(|row| row.get(0)),
                Some(&expected),
                "sentinel payload changed for row {id}"
            );
        }
    }

    assert_eq!(
        snapshot_durable_artifacts().expect("snapshot durable artifacts after reopen"),
        durable_before,
        "existing-only large-archive reopen must not replace, truncate, or rewrite \
         the database's durable main/journal/WAL artifact bundle"
    );
}

/// GH462: an already-applied CASS v15 migration still commits a writable
/// transaction. The reserved page must be repaired through that actual open
/// path, without losing either canonical rows or legal freelist entries.
#[test]
fn cass_v15_open_repairs_sparse_wal_reserved_freelist_without_losing_rows() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::Path;

    const PAGE_SIZE: u64 = 4096;
    const RESERVED_PAGE: u32 = 262_145;
    const PAGE_COUNT: u32 = RESERVED_PAGE + 1;
    const LEAVES_PER_TRUNK: usize = 1022;
    const ROW_QUERY: &str =
        "SELECT m.id, m.conversation_id, m.idx, m.role, m.content, c.title, a.slug
         FROM messages m JOIN conversations c ON c.id = m.conversation_id
         JOIN agents a ON a.id = c.agent_id ORDER BY m.id";

    fn read_freelist(path: &Path) -> Vec<u32> {
        let mut file = std::fs::File::open(path).expect("open durable fixture");
        let mut header = [0_u8; 100];
        file.read_exact(&mut header).expect("read durable header");
        let mut trunk = u32::from_be_bytes(header[32..36].try_into().expect("freelist head"));
        let count = u32::from_be_bytes(header[36..40].try_into().expect("freelist count"));
        let mut seen = std::collections::BTreeSet::new();
        while trunk != 0 {
            assert!((2..=PAGE_COUNT).contains(&trunk), "invalid trunk {trunk}");
            assert!(seen.insert(trunk), "duplicate or cyclic trunk {trunk}");
            let mut page = [0_u8; 4096];
            file.seek(SeekFrom::Start(u64::from(trunk - 1) * PAGE_SIZE))
                .expect("seek durable trunk");
            file.read_exact(&mut page).expect("read durable trunk");
            let leaves = u32::from_be_bytes(page[4..8].try_into().expect("leaf count"));
            let leaves = usize::try_from(leaves).expect("leaf count fits usize");
            assert!(leaves <= LEAVES_PER_TRUNK, "invalid trunk leaf count");
            for index in 0..leaves {
                let offset = 8 + index * 4;
                let leaf = u32::from_be_bytes(
                    page[offset..offset + 4]
                        .try_into()
                        .expect("leaf page number"),
                );
                assert!((2..=PAGE_COUNT).contains(&leaf), "invalid leaf {leaf}");
                assert!(seen.insert(leaf), "duplicate free page {leaf}");
            }
            assert!(seen.len() <= usize::try_from(count).expect("count fits usize"));
            trunk = u32::from_be_bytes(page[..4].try_into().expect("next trunk"));
        }
        assert_eq!(
            seen.len(),
            usize::try_from(count).expect("count fits usize")
        );
        seen.into_iter().collect()
    }

    for reserved_is_leaf in [false, true] {
        let dir = tempfile::TempDir::new().expect("isolated sparse fixture");
        let database_path = dir.path().join("cass-gh462.db");
        let seed = FrankenStorage::open(&database_path).expect("create actual CASS schema");
        seed.raw()
            .execute_batch(
                "INSERT INTO agents(id, slug, name, kind, created_at, updated_at)
                 VALUES (462, 'gh462', 'WAL regression', 'cli', 1, 1);
                 INSERT INTO conversations(id, agent_id, title, source_path)
                 VALUES (4621, 462, 'first archive conversation', 'fixture/first.jsonl'),
                        (4622, 462, 'second archive conversation', 'fixture/second.jsonl');
                 INSERT INTO messages(id, conversation_id, idx, role, content)
                 VALUES (46211, 4621, 0, 'user', 'preserve first question'),
                        (46212, 4621, 1, 'assistant', 'preserve first answer'),
                        (46221, 4622, 0, 'user', 'preserve second question');",
            )
            .expect("seed canonical conversations and messages");
        let expected_rows: Vec<_> = seed
            .raw()
            .query(ROW_QUERY)
            .expect("read seeded canonical rows")
            .into_iter()
            .map(|row| row.values().to_vec())
            .collect();
        assert_eq!(expected_rows.len(), 3);
        let migrations: Vec<_> = seed
            .raw()
            .query("SELECT version, name FROM _schema_migrations ORDER BY version")
            .expect("read seeded migrations")
            .into_iter()
            .map(|row| row.values().to_vec())
            .collect();
        assert!(migrations.iter().any(|row| {
            row == &vec![
                SqliteValue::Integer(15),
                SqliteValue::Text("conversation_tail_state_cache".into()),
            ]
        }));
        let checkpoint = seed
            .raw()
            .query("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint seed before editing its closed file");
        assert_eq!(checkpoint.len(), 1);
        assert_eq!(checkpoint[0].get(0), Some(&SqliteValue::Integer(0)));
        let journal = seed
            .raw()
            .query("PRAGMA journal_mode=DELETE")
            .expect("retire the seed WAL through the engine before sparse extension");
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].get(0), Some(&SqliteValue::Text("delete".into())));
        seed.close().expect("close every seed storage handle");

        let mut free = read_freelist(&database_path);
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&database_path)
            .expect("open isolated closed seed for sparse extension");
        let mut header = [0_u8; 100];
        file.read_exact(&mut header).expect("read seed header");
        assert_eq!(&header[..16], b"SQLite format 3\0");
        assert_eq!(u16::from_be_bytes([header[16], header[17]]), 4096);
        let seed_pages = u32::from_be_bytes(header[28..32].try_into().expect("seed pages"));
        assert!((2..RESERVED_PAGE).contains(&seed_pages));
        assert!(free.iter().all(|page| *page <= seed_pages));
        free.extend(seed_pages + 1..=PAGE_COUNT);
        free.sort_unstable_by(|left, right| right.cmp(left));
        if reserved_is_leaf {
            let last = free.len() - 1;
            assert_eq!(free[1], RESERVED_PAGE);
            free.swap(1, last);
        }
        let trunk_count = free.len().div_ceil(LEAVES_PER_TRUNK + 1);
        let trunks = &free[..trunk_count];
        assert_eq!(trunks.contains(&RESERVED_PAGE), !reserved_is_leaf);
        file.set_len(u64::from(PAGE_COUNT) * PAGE_SIZE)
            .expect("extend only the synthetic fixture past the reserved page");
        header[18] = 2;
        header[19] = 2;
        header[28..32].copy_from_slice(&PAGE_COUNT.to_be_bytes());
        header[32..36].copy_from_slice(&trunks[0].to_be_bytes());
        let free_count = u32::try_from(free.len()).expect("free count fits u32");
        header[36..40].copy_from_slice(&free_count.to_be_bytes());
        let counter = u32::from_be_bytes(header[24..28].try_into().expect("change counter"))
            .checked_add(1)
            .expect("fixture change counter does not overflow");
        header[24..28].copy_from_slice(&counter.to_be_bytes());
        header[92..96].copy_from_slice(&counter.to_be_bytes());
        file.seek(SeekFrom::Start(0)).expect("seek fixture header");
        file.write_all(&header).expect("write WAL fixture header");
        let mut leaf_index = trunk_count;
        for (index, trunk) in trunks.iter().enumerate() {
            let next = trunks.get(index + 1).copied().unwrap_or(0);
            let take = (free.len() - leaf_index).min(LEAVES_PER_TRUNK);
            let mut page = [0_u8; 4096];
            page[..4].copy_from_slice(&next.to_be_bytes());
            page[4..8].copy_from_slice(&u32::try_from(take).expect("leaf count").to_be_bytes());
            for offset in 0..take {
                let start = 8 + offset * 4;
                page[start..start + 4].copy_from_slice(&free[leaf_index + offset].to_be_bytes());
            }
            leaf_index += take;
            file.seek(SeekFrom::Start(u64::from(*trunk - 1) * PAGE_SIZE))
                .expect("seek synthetic trunk");
            file.write_all(&page).expect("write synthetic trunk");
        }
        assert_eq!(leaf_index, free.len());
        file.sync_all().expect("persist sparse fixture");
        drop(file);
        let damaged_free = read_freelist(&database_path);
        assert!(damaged_free.contains(&RESERVED_PAGE));
        let expected_free: Vec<_> = damaged_free
            .into_iter()
            .filter(|page| *page != RESERVED_PAGE)
            .collect();

        for reopen in 0..2 {
            let storage = FrankenStorage::open(&database_path)
                .expect("CASS v15 existing-archive open must publish WAL freelist repair");
            if reopen == 0 {
                let wal = database_path.with_file_name("cass-gh462.db-wal");
                assert!(
                    std::fs::metadata(wal).expect("real repair WAL").len() > 32,
                    "the repair must publish through the real WAL path"
                );
            }
            assert_eq!(storage.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
            let conn = storage.raw();
            let actual_rows: Vec<_> = conn
                .query(ROW_QUERY)
                .expect("read canonical rows after CASS migration")
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect();
            assert_eq!(
                actual_rows, expected_rows,
                "canonical rows changed on reopen {reopen}"
            );
            let actual_migrations: Vec<_> = conn
                .query("SELECT version, name FROM _schema_migrations ORDER BY version")
                .expect("read migration identities after reopen")
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect();
            assert_eq!(
                actual_migrations, migrations,
                "already-applied v15 must stay idempotent"
            );
            let integrity = conn
                .query("PRAGMA integrity_check")
                .expect("full fixture integrity");
            assert_eq!(integrity.len(), 1);
            assert_eq!(integrity[0].get(0), Some(&SqliteValue::Text("ok".into())));
            assert_eq!(
                conn.query("PRAGMA journal_mode").unwrap()[0].get(0),
                Some(&SqliteValue::Text("wal".into()))
            );
            storage
                .close()
                .expect("checkpoint and close repaired CASS archive");
            assert_eq!(read_freelist(&database_path), expected_free);
            assert_eq!(
                std::fs::metadata(&database_path).unwrap().len(),
                u64::from(PAGE_COUNT) * PAGE_SIZE,
                "repair must not truncate the archive"
            );
        }
    }
}

/// GH#415/cass#382: bound rowids must seek and retain exact hydration results.
/// Include duplicate, missing, NULL and non-integral values so a fast plan
/// cannot pass by returning a different set of messages.
#[test]
fn frankensqlite_parameterized_rowid_hydration_seeks_and_preserves_exact_rows() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE messages(id INTEGER PRIMARY KEY, content TEXT NOT NULL)")
        .expect("create hydration fixture");
    // A stored row 2 makes truncating the bound 2.5 a visible wrong result.
    conn.execute(
        "INSERT INTO messages VALUES (2, 'must not match 2.5'), (3, 'three'), (7, 'seven'), (99, 'ninety-nine')",
    )
    .expect("insert hydration rows");
    let params = [
        SqliteValue::Integer(99),
        SqliteValue::Integer(3),
        SqliteValue::Integer(3),
        SqliteValue::Null,
        SqliteValue::Integer(100_000),
        SqliteValue::Text("7".into()),
        SqliteValue::Float(2.5),
    ];
    for key in ["id", "rowid"] {
        let sql = format!(
            "SELECT id, content FROM messages WHERE {key} IN (?1, ?2, ?3, ?4, ?5, ?6, ?7) ORDER BY id"
        );
        let plan = conn
            .query_with_params(&format!("EXPLAIN QUERY PLAN {sql}"), &params)
            .expect("explain parameterized hydration");
        let details = plan
            .iter()
            .map(|row| row.get_typed::<String>(3).expect("query plan detail"))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            details.contains("SEARCH")
                && details.contains("INTEGER PRIMARY KEY")
                && !details.contains("SCAN"),
            "bound {key} hydration must seek instead of scanning: {details}"
        );
        let rows = conn
            .query_with_params(&sql, &params)
            .expect("execute parameterized hydration");
        let actual = rows
            .iter()
            .map(|row| {
                (
                    row.get_typed::<i64>(0).expect("hydrated id"),
                    row.get_typed::<String>(1).expect("hydrated content"),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                (3, "three".to_owned()),
                (7, "seven".to_owned()),
                (99, "ninety-nine".to_owned()),
            ],
            "bound {key} hydration must preserve exact ordered, unique rows"
        );
        let missing = vec![SqliteValue::Null; params.len()];
        assert!(
            conn.query_with_params(&sql, &missing)
                .expect("hydrate all-NULL rowids")
                .is_empty(),
            "a new execution must not reuse the previous bound rowid set"
        );
    }
}

// ============================================================================
// GATE 1: FTS5 Compatibility
// ============================================================================

#[test]
fn gate1_fts5_create_virtual_table() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .expect("GATE 1.1 FAIL: Cannot create FTS5 virtual table");
}

#[test]
fn gate1_fts5_create_with_trigram_tokenizer() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    // Trigram tokenizer is critical for cass substring search
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content, tokenize='trigram')")
        .expect("GATE 1.1b FAIL: Cannot create FTS5 table with trigram tokenizer");
}

#[test]
fn gate1_fts5_create_with_porter_tokenizer() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content, tokenize='porter')")
        .expect("GATE 1.1c FAIL: Cannot create FTS5 table with porter tokenizer");
}

#[test]
fn gate1_fts5_insert() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();

    conn.execute("INSERT INTO test_fts(content) VALUES ('hello world')")
        .expect("GATE 1.2 FAIL: Cannot insert into FTS5 table");
    conn.execute("INSERT INTO test_fts(content) VALUES ('rust programming language')")
        .expect("GATE 1.2 FAIL: Cannot insert second row");
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello rust developers')")
        .expect("GATE 1.2 FAIL: Cannot insert third row");
}

#[test]
fn gate1_fts5_match_query() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello world')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('goodbye world')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello rust')")
        .unwrap();

    let rows = conn
        .query("SELECT content FROM test_fts WHERE test_fts MATCH 'hello'")
        .expect("GATE 1.3 FAIL: FTS5 MATCH query failed");

    assert_eq!(
        rows.len(),
        2,
        "GATE 1.3 FAIL: Expected 2 matches for 'hello', got {}",
        rows.len()
    );
}

#[test]
fn gate1_fts5_trigram_substring_match() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content, tokenize='trigram')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello world')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('say hello there')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('nothing here')")
        .unwrap();

    // Trigram search for substring 'llo' should match rows containing 'hello'
    let rows = conn
        .query("SELECT content FROM test_fts WHERE test_fts MATCH 'llo'")
        .expect("GATE 1.3b FAIL: Trigram substring search failed");

    assert_eq!(
        rows.len(),
        2,
        "GATE 1.3b FAIL: Expected 2 trigram matches for 'llo', got {}",
        rows.len()
    );
}

#[test]
fn gate1_fts5_prefix_match() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('authentication error')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('authorize user')")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('something else')")
        .unwrap();

    // Prefix match with *
    let rows = conn
        .query("SELECT content FROM test_fts WHERE test_fts MATCH 'auth*'")
        .expect("GATE 1.4 FAIL: FTS5 prefix matching failed");

    assert_eq!(
        rows.len(),
        2,
        "GATE 1.4 FAIL: Expected 2 prefix matches for 'auth*', got {}",
        rows.len()
    );
}

#[test]
fn gate1_fts5_highlight_function() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello world')")
        .unwrap();

    let rows = conn
        .query(
            "SELECT highlight(test_fts, 0, '<b>', '</b>') FROM test_fts WHERE test_fts MATCH 'hello'",
        )
        .expect("GATE 1.5 FAIL: FTS5 highlight() function failed");

    assert_eq!(rows.len(), 1, "GATE 1.5 FAIL: Expected 1 highlighted row");
    let val = rows[0].get(0).expect("column 0");
    if let SqliteValue::Text(s) = val {
        assert!(
            s.contains("<b>hello</b>"),
            "GATE 1.5 FAIL: highlight() should wrap 'hello' in <b> tags, got: {s}"
        );
    } else {
        panic!("GATE 1.5 FAIL: highlight() should return text, got: {val:?}");
    }
}

#[test]
fn gate1_fts5_rebuild_command() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('test data')")
        .unwrap();

    conn.execute("INSERT INTO test_fts(test_fts) VALUES('rebuild')")
        .expect("GATE 1.6 FAIL: FTS5 rebuild command failed");
}

#[test]
fn gate1_fts5_optimize_command() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('optimize me')")
        .unwrap();

    conn.execute("INSERT INTO test_fts(test_fts) VALUES('optimize')")
        .expect("GATE 1.6b FAIL: FTS5 optimize command failed");
}

#[test]
fn gate1_fts5_multi_column() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(title, body)")
        .unwrap();
    conn.execute(
        "INSERT INTO test_fts(title, body) VALUES ('Rust Guide', 'Learn systems programming')",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO test_fts(title, body) VALUES ('Python Intro', 'Learn dynamic programming')",
    )
    .unwrap();

    // Search in body column only
    let rows = conn
        .query("SELECT title FROM test_fts WHERE test_fts MATCH 'body:systems'")
        .expect("GATE 1.7 FAIL: Multi-column FTS5 column filter failed");

    assert_eq!(
        rows.len(),
        1,
        "GATE 1.7 FAIL: Expected 1 match for body:systems"
    );
}

#[test]
fn gate1_fts5_bm25_rank_function() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('rust rust rust')") // high relevance
        .unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('hello rust')") // low relevance
        .unwrap();

    // cass ranks FTS fallback queries through explicit bm25(table) calls. The
    // SQLite hidden `rank` column is useful compatibility coverage, but it is
    // not part of cass's required query surface.
    let rows = conn
        .query(
            "SELECT content, bm25(test_fts) AS rank \
             FROM test_fts WHERE test_fts MATCH 'rust' ORDER BY rank",
        )
        .expect("GATE 1.8 FAIL: FTS5 bm25 rank function failed");

    assert_eq!(rows.len(), 2, "GATE 1.8 FAIL: Expected 2 ranked results");
    // rank is a negative BM25 score (more negative = better match)
    let rank0 = rows[0].get(1).expect("rank col");
    let rank1 = rows[1].get(1).expect("rank col");
    if let (SqliteValue::Float(r0), SqliteValue::Float(r1)) = (rank0, rank1) {
        assert!(
            r0 <= r1,
            "GATE 1.8 FAIL: rank should be ordered (more negative first), got {r0} vs {r1}"
        );
    } else {
        panic!("GATE 1.8 FAIL: bm25() should return float scores, got {rank0:?} and {rank1:?}");
    }
}

#[test]
fn gate1_fts5_within_transaction() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();

    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('in transaction')")
        .expect("GATE 1.9 FAIL: FTS5 insert within transaction failed");
    conn.execute("COMMIT").unwrap();

    let rows = conn
        .query("SELECT content FROM test_fts WHERE test_fts MATCH 'transaction'")
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "GATE 1.9 FAIL: FTS5 data not visible after commit"
    );
}

#[test]
fn gate1_fts5_transaction_rollback() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE test_fts USING fts5(content)")
        .unwrap();

    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO test_fts(content) VALUES ('will be rolled back')")
        .unwrap();
    conn.execute("ROLLBACK").unwrap();

    let rows = conn.query("SELECT COUNT(*) FROM test_fts").unwrap();
    let count = rows[0].get(0).unwrap();
    assert_eq!(
        count,
        &SqliteValue::Integer(0),
        "GATE 1.9b FAIL: FTS5 data visible after rollback"
    );
}

#[test]
fn gate1_fts5_multiple_tables_coexist() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE fts_a USING fts5(content)")
        .unwrap();
    conn.execute("CREATE VIRTUAL TABLE fts_b USING fts5(content)")
        .unwrap();

    conn.execute("INSERT INTO fts_a(content) VALUES ('alpha search')")
        .unwrap();
    conn.execute("INSERT INTO fts_b(content) VALUES ('beta search')")
        .unwrap();

    let rows_a = conn
        .query("SELECT content FROM fts_a WHERE fts_a MATCH 'alpha'")
        .unwrap();
    let rows_b = conn
        .query("SELECT content FROM fts_b WHERE fts_b MATCH 'beta'")
        .unwrap();

    assert_eq!(
        rows_a.len(),
        1,
        "GATE 1.10 FAIL: Multiple FTS5 tables - first table query failed"
    );
    assert_eq!(
        rows_b.len(),
        1,
        "GATE 1.10 FAIL: Multiple FTS5 tables - second table query failed"
    );
}

#[test]
fn gate1_fts5_bulk_insert_performance() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE VIRTUAL TABLE perf_fts USING fts5(content)")
        .unwrap();

    // Insert 1000 rows
    conn.execute("BEGIN").unwrap();
    for i in 0..1000 {
        conn.execute_with_params(
            "INSERT INTO perf_fts(content) VALUES (?1)",
            &[SqliteValue::Text(
                format!("document number {i} with searchable content about rust programming")
                    .into(),
            )],
        )
        .unwrap();
    }
    conn.execute("COMMIT").unwrap();

    // Verify count
    let rows = conn.query("SELECT COUNT(*) FROM perf_fts").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Integer(1000),
        "GATE 1.11 FAIL: Bulk insert count mismatch"
    );

    // Search should work on bulk data
    let results = conn
        .query("SELECT content FROM perf_fts WHERE perf_fts MATCH 'rust' LIMIT 5")
        .expect("GATE 1.11 FAIL: Search on 1000-row FTS5 table failed");

    assert!(
        !results.is_empty(),
        "GATE 1.11 FAIL: No results from 1000-row search"
    );
}

// ============================================================================
// GATE 2: Existing C SQLite Database File Compatibility
// ============================================================================

#[test]
fn gate2_file_compat_create_with_rusqlite_read_with_frankensqlite() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_compat.db");

    // Step 1: Create database with rusqlite (C SQLite)
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open for write");
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=12;
            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent TEXT NOT NULL,
                workspace TEXT,
                created_at INTEGER NOT NULL,
                content TEXT
            );
        ",
        )
        .expect("rusqlite schema creation");

        // Insert test data
        for i in 0..10 {
            conn.execute(
                "INSERT INTO conversations (id, agent, workspace, created_at, content) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i,
                    format!("agent_{}", i % 3),
                    format!("/workspace/{}", i),
                    1700000000 + i * 1000,
                    format!("conversation content for session {i}")
                ],
            ).expect("rusqlite insert");
        }
    }

    // Step 2: Open with frankensqlite and verify
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.1 FAIL: frankensqlite cannot open rusqlite-created database");

    // Verify row count
    let rows = conn
        .query("SELECT COUNT(*) FROM conversations")
        .expect("GATE 2.2 FAIL: frankensqlite cannot query rusqlite-created table");

    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Integer(10),
        "GATE 2.2 FAIL: Row count mismatch"
    );

    // Verify data integrity
    let rows = conn
        .query("SELECT id, agent, workspace, created_at, content FROM conversations ORDER BY id")
        .expect("GATE 2.3 FAIL: Cannot read all columns");

    assert_eq!(rows.len(), 10, "GATE 2.3 FAIL: Expected 10 rows");

    // Verify first row
    let first = &rows[0];
    assert_eq!(
        first.get(0).unwrap(),
        &SqliteValue::Integer(0),
        "GATE 2.3 FAIL: First row id mismatch"
    );
    assert_eq!(
        first.get(1).unwrap(),
        &SqliteValue::Text("agent_0".into()),
        "GATE 2.3 FAIL: First row agent mismatch"
    );
}

#[test]
fn gate2_file_compat_pragma_user_version() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_pragma.db");

    // Create with rusqlite, set user_version
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("PRAGMA user_version=12;").unwrap();
        conn.execute_batch("CREATE TABLE t(x);").unwrap();
    }

    // Read with frankensqlite
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.4 FAIL: Cannot open for PRAGMA check");

    let rows = conn
        .query("PRAGMA user_version")
        .expect("GATE 2.4 FAIL: Cannot read PRAGMA user_version");

    let version = rows[0].get(0).expect("version column");
    assert_eq!(
        version,
        &SqliteValue::Integer(12),
        "GATE 2.4 FAIL: PRAGMA user_version should be 12, got {version:?}"
    );
}

#[test]
fn gate2_file_compat_wal_mode() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_wal.db");

    // Create WAL-mode database with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch("CREATE TABLE data(id INTEGER PRIMARY KEY, val TEXT);")
            .unwrap();
        conn.execute("INSERT INTO data VALUES (1, 'wal test')", [])
            .unwrap();
    }

    // Verify WAL files exist
    let wal_path = db_path.with_extension("db-wal");
    let shm_path = db_path.with_extension("db-shm");

    // Open with frankensqlite (should handle WAL mode)
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.5 FAIL: Cannot open WAL-mode database");

    let rows = conn
        .query("SELECT val FROM data WHERE id = 1")
        .expect("GATE 2.5 FAIL: Cannot query WAL-mode database");

    assert_eq!(rows.len(), 1, "GATE 2.5 FAIL: Expected 1 row from WAL DB");
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("wal test".into()),
        "GATE 2.5 FAIL: WAL data mismatch"
    );

    // Log WAL file presence for diagnostics
    eprintln!(
        "  WAL file exists: {}, SHM file exists: {}",
        wal_path.exists(),
        shm_path.exists()
    );
}

/// GH #509 (frankensqlite GH#443): one stock SQLite read-only query on a
/// healthy CASS archive whose WAL holds no frames leaves `-shm` holding stock's
/// unindexed "empty" WAL-index header, because a read-only connection cannot
/// delete the index on close. The engine before 0.4.9 accepted that header for
/// reads but refused every later commit with BusyRecovery, so each `cass index`
/// after a `sqlite3 -readonly agent_search.db 'PRAGMA quick_check'` exited 7,
/// and no later process cleared it. A fresh CASS writer must commit, and keep
/// committing, after that read.
#[test]
fn gh509_cass_writer_commits_after_a_stock_readonly_query() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("agent_search.db");
    let wal_path = dir.path().join("agent_search.db-wal");
    let shm_path = dir.path().join("agent_search.db-shm");

    // A healthy CASS archive whose WAL is checkpointed down to its header,
    // the state the reporter's archive was in (`-wal` of 32 bytes).
    let storage = FrankenStorage::open(&db_path).expect("create CASS archive");
    storage
        .raw()
        .execute("INSERT OR REPLACE INTO meta(key, value) VALUES('gh509_seed', '1')")
        .expect("seed write");
    storage
        .raw()
        .query("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("truncate the WAL");
    storage.close().expect("close with checkpoint");
    let wal_len = std::fs::metadata(&wal_path).map_or(0, |meta| meta.len());
    assert!(
        wal_len <= 32,
        "precondition: the WAL holds no frames (len {wal_len})"
    );

    // The trigger: one stock read-only query.
    {
        let stock = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("stock read-only open");
        let journal: String = stock
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("stock journal mode");
        assert_eq!(journal, "wal", "precondition: the archive is in WAL mode");
        let seeded: i64 = stock
            .query_row(
                "SELECT count(*) FROM meta WHERE key = 'gh509_seed'",
                [],
                |row| row.get(0),
            )
            .expect("stock read");
        assert_eq!(seeded, 1);
    }
    assert!(
        shm_path.exists(),
        "precondition: the stock reader left a WAL index"
    );

    // A fresh CASS writer commits, and keeps committing.
    let storage =
        FrankenStorage::open(&db_path).expect("reopen the CASS archive after the stock read");
    for n in 0..3 {
        let result = storage.raw().execute(&format!(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('gh509_after_{n}', '{n}')"
        ));
        assert!(
            result.is_ok(),
            "commit {n} after a stock read-only query failed: {result:?}"
        );
    }
    storage.close().expect("close");

    // Both engines see every row.
    let stock = rusqlite::Connection::open(&db_path).expect("stock open");
    let rows: i64 = stock
        .query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'gh509_%'",
            [],
            |row| row.get(0),
        )
        .expect("stock count");
    assert_eq!(rows, 4);
    let franken = Connection::open(db_path.to_str().expect("utf-8 path")).expect("fsqlite open");
    let rows = franken
        .query("SELECT count(*) FROM meta WHERE key LIKE 'gh509_%'")
        .expect("fsqlite count");
    assert_eq!(
        rows[0].get(0).expect("count column"),
        &SqliteValue::Integer(4)
    );
}

#[test]
fn gate2_file_compat_filtered_query() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_filter.db");

    // Create with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("CREATE TABLE msgs(id INTEGER PRIMARY KEY, agent TEXT, content TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (1, 'claude', 'hello from claude')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (2, 'codex', 'hello from codex')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (3, 'claude', 'another claude msg')",
            [],
        )
        .unwrap();
    }

    // Query with frankensqlite using parameter binding
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.6 FAIL: Cannot open for filtered query");

    let rows = conn
        .query_with_params(
            "SELECT id, content FROM msgs WHERE agent = ?1",
            &[SqliteValue::Text("claude".into())],
        )
        .expect("GATE 2.6 FAIL: Parameterized query on rusqlite DB failed");

    assert_eq!(
        rows.len(),
        2,
        "GATE 2.6 FAIL: Expected 2 claude rows, got {}",
        rows.len()
    );
}

#[test]
fn gate2_file_compat_write_back() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_writeback.db");

    // Create with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT);")
            .unwrap();
        conn.execute("INSERT INTO t VALUES (1, 'original')", [])
            .unwrap();
    }

    // Write with frankensqlite
    {
        let conn = Connection::open(db_path.to_str().unwrap())
            .expect("GATE 2.7 FAIL: Cannot open for write-back");
        conn.execute_with_params(
            "INSERT INTO t VALUES (?1, ?2)",
            &[
                SqliteValue::Integer(2),
                SqliteValue::Text("from frankensqlite".into()),
            ],
        )
        .expect("GATE 2.7 FAIL: Cannot write to rusqlite-created DB");
    }

    // Verify with rusqlite that the write persisted
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite reopen");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 2,
            "GATE 2.7 FAIL: Write from frankensqlite not visible to rusqlite"
        );
    }
}

#[test]
fn gate2_file_compat_cass_schema_simulation() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_cass_schema.db");

    // Create a simplified cass-like schema with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=12;

            CREATE TABLE conversations (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                workspace TEXT,
                project_dir TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER,
                model TEXT,
                title TEXT,
                message_count INTEGER DEFAULT 0,
                source_id TEXT DEFAULT 'local'
            );

            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                conversation_id TEXT NOT NULL REFERENCES conversations(id),
                role TEXT NOT NULL,
                content TEXT,
                timestamp INTEGER,
                token_count INTEGER DEFAULT 0
            );

            CREATE INDEX idx_conv_agent ON conversations(agent);
            CREATE INDEX idx_conv_created ON conversations(created_at);
            CREATE INDEX idx_msg_conv ON messages(conversation_id);
        ",
        )
        .expect("cass schema creation");

        // Insert realistic test data
        conn.execute(
            "INSERT INTO conversations VALUES ('sess-001', 'claude_code', '/home/user/project', '/home/user/project', 1700000000, 1700001000, 'claude-3-opus', 'Debug auth flow', 5, 'local')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages VALUES (1, 'sess-001', 'user', 'Why is my auth failing?', 1700000000, 42)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages VALUES (2, 'sess-001', 'assistant', 'Let me check the auth middleware...', 1700000100, 150)",
            [],
        ).unwrap();
    }

    // Verify full schema compatibility with frankensqlite
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.8 FAIL: Cannot open cass-like schema");

    // Read conversations
    let convs = conn
        .query("SELECT id, agent, workspace, created_at, title FROM conversations")
        .expect("GATE 2.8 FAIL: Cannot read conversations table");
    assert_eq!(convs.len(), 1);
    assert_eq!(
        convs[0].get(1).unwrap(),
        &SqliteValue::Text("claude_code".into())
    );

    // Read messages with join
    let msgs = conn
        .query(
            "SELECT m.role, m.content, c.agent FROM messages m JOIN conversations c ON m.conversation_id = c.id ORDER BY m.id",
        )
        .expect("GATE 2.8 FAIL: JOIN query on cass schema failed");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].get(0).unwrap(), &SqliteValue::Text("user".into()));

    // Verify PRAGMA user_version
    let ver = conn.query("PRAGMA user_version").unwrap();
    assert_eq!(
        ver[0].get(0).unwrap(),
        &SqliteValue::Integer(12),
        "GATE 2.8 FAIL: Schema version mismatch"
    );
}

// ============================================================================
// GATE 3: FrankenStorage Migration/Schema Parity
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableInfoRow {
    cid: i64,
    name: String,
    col_type: String,
    not_null: i64,
    default_value: Option<String>,
    pk: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct IndexListRow {
    name: String,
    is_unique: i64,
    origin: String,
    is_partial: i64,
}

fn quoted_sql_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for c in input.chars() {
        if c == '\'' {
            out.push('\'');
            out.push('\'');
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn schema_tables(conn: &rusqlite::Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT name
             FROM sqlite_master
             WHERE type='table'
               AND name NOT LIKE 'sqlite_%'
               AND name NOT LIKE 'fts_messages_%'
             ORDER BY name",
        )
        .expect("prepare table listing");

    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query table listing");

    rows.collect::<Result<Vec<_>, _>>()
        .expect("collect table listing")
}

fn table_info(conn: &rusqlite::Connection, table_name: &str) -> Vec<TableInfoRow> {
    let mut sql = String::new();
    let _ = write!(
        &mut sql,
        "PRAGMA table_info({})",
        quoted_sql_literal(table_name)
    );

    let mut stmt = conn.prepare(&sql).expect("prepare PRAGMA table_info");
    let rows = stmt
        .query_map([], |row| {
            Ok(TableInfoRow {
                cid: row.get(0)?,
                name: row.get(1)?,
                col_type: row.get(2)?,
                not_null: row.get(3)?,
                default_value: row.get(4)?,
                pk: row.get(5)?,
            })
        })
        .expect("query PRAGMA table_info");

    rows.collect::<Result<Vec<_>, _>>()
        .expect("collect PRAGMA table_info")
}

fn index_list(conn: &rusqlite::Connection, table_name: &str) -> Vec<IndexListRow> {
    let mut sql = String::new();
    let _ = write!(
        &mut sql,
        "PRAGMA index_list({})",
        quoted_sql_literal(table_name)
    );

    let mut stmt = conn.prepare(&sql).expect("prepare PRAGMA index_list");
    let rows = stmt
        .query_map([], |row| {
            Ok(IndexListRow {
                name: row.get(1)?,
                is_unique: row.get(2)?,
                origin: row.get(3)?,
                is_partial: row.get(4)?,
            })
        })
        .expect("query PRAGMA index_list");

    let mut values = rows
        .collect::<Result<Vec<_>, _>>()
        .expect("collect PRAGMA index_list");
    values.sort();
    values
}

#[test]
fn gate3_migration_transition_from_rusqlite_meta_to_schema_migrations() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("transition_from_rusqlite.db");

    // Step 1: Build an existing cass DB via rusqlite-backed storage.
    {
        let storage = SqliteStorage::open(&db_path).expect("create rusqlite-backed cass db");
        assert_eq!(
            storage.schema_version().expect("schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // Current bootstrap may materialize _schema_migrations immediately, so this
    // gate only requires that the bookkeeping stays bounded and consistent
    // across the FrankenStorage reopen.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db with rusqlite");
        let schema_migration_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name='_schema_migrations'",
                [],
                |row| row.get(0),
            )
            .expect("query _schema_migrations existence");
        assert!(
            (0..=1).contains(&schema_migration_rows),
            "bootstrap should create at most one _schema_migrations table, got {schema_migration_rows}"
        );
    }

    // Step 2: Open with FrankenStorage to trigger transition + migration runner.
    {
        let storage = FrankenStorage::open(&db_path).expect("open with FrankenStorage");
        assert_eq!(
            storage.schema_version().expect("franken schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // Step 3: Validate transition artifacts via frankensqlite API.
    // Note: this verifies migration bookkeeping without relying on C-SQLite
    // parser behavior for newly-written schema rows.
    let conn = FrankenConnection::open(db_path.to_str().expect("db path str"))
        .expect("reopen with franken");
    let rows = conn
        .query("SELECT MAX(version) FROM _schema_migrations")
        .expect("query max migrated version");
    let max_version: i64 = rows
        .first()
        .expect("max version row")
        .get_typed(0)
        .expect("max version col");
    assert_eq!(
        max_version, CURRENT_SCHEMA_VERSION,
        "transition should set _schema_migrations max(version) to CURRENT_SCHEMA_VERSION"
    );

    let rows = conn
        .query("SELECT COUNT(*) FROM _schema_migrations")
        .expect("query migrated row count");
    let migration_count: i64 = rows
        .first()
        .expect("migration count row")
        .get_typed(0)
        .expect("migration count col");
    assert!(
        (1..=CURRENT_SCHEMA_VERSION).contains(&migration_count),
        "_schema_migrations should keep a bounded number of bookkeeping rows, got {migration_count}"
    );

    let rows = conn
        .query("SELECT value FROM meta WHERE key = 'schema_version'")
        .expect("query meta.schema_version");
    let meta_version: String = rows
        .first()
        .expect("meta row")
        .get_typed(0)
        .expect("meta value col");
    assert_eq!(
        meta_version,
        CURRENT_SCHEMA_VERSION.to_string(),
        "meta.schema_version should stay synchronized after transition"
    );
}

// Previously verified against 0.3.18: keep this migration regression
// in the default suite so schema/autoindex inconsistencies cannot regress silently.
#[test]
fn gate3_schema_parity_transitioned_db_matches_fresh_frankensqlite_db() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_a_path = dir.path().join("db_a_rusqlite_then_transition.db");
    let db_b_path = dir.path().join("db_b_fresh_frankensqlite.db");

    // DB-A: create through CASS's established storage path, then reopen through
    // FrankenStorage. Both paths now use FrankenSQLite; gate2 covers C-SQLite interop.
    {
        let storage = SqliteStorage::open(&db_a_path).expect("create db-a with SqliteStorage");
        assert_eq!(
            storage.schema_version().expect("db-a schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }
    {
        let storage =
            FrankenStorage::open(&db_a_path).expect("transition db-a with FrankenStorage");
        assert_eq!(
            storage
                .schema_version()
                .expect("db-a franken schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // DB-B: fresh frankensqlite migration path.
    {
        let storage = FrankenStorage::open(&db_b_path).expect("create db-b with FrankenStorage");
        assert_eq!(
            storage.schema_version().expect("db-b schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    let conn_a = rusqlite::Connection::open(&db_a_path).expect("open db-a with rusqlite");
    let conn_b = rusqlite::Connection::open(&db_b_path).expect("open db-b with rusqlite");

    let tables_a = schema_tables(&conn_a);
    let tables_b = schema_tables(&conn_b);
    assert_eq!(
        tables_a, tables_b,
        "table sets differ between transitioned and fresh frankensqlite databases"
    );

    for table in &tables_a {
        let cols_a = table_info(&conn_a, table);
        let cols_b = table_info(&conn_b, table);
        assert_eq!(
            cols_a, cols_b,
            "PRAGMA table_info mismatch for table {table}"
        );

        let idx_a = index_list(&conn_a, table);
        let idx_b = index_list(&conn_b, table);
        assert_eq!(idx_a, idx_b, "PRAGMA index_list mismatch for table {table}");
    }
}

// ============================================================================
// Additional Verification: Features cass relies on
// ============================================================================

#[test]
fn verify_count_aggregate() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(x INTEGER)").unwrap();
    conn.execute("INSERT INTO t VALUES (1)").unwrap();
    conn.execute("INSERT INTO t VALUES (2)").unwrap();
    conn.execute("INSERT INTO t VALUES (3)").unwrap();

    let rows = conn.query("SELECT COUNT(*) FROM t").unwrap();
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Integer(3));
}

#[test]
fn verify_group_by_and_order_by() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(agent TEXT, cnt INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('claude', 1)").unwrap();
    conn.execute("INSERT INTO t VALUES ('codex', 1)").unwrap();
    conn.execute("INSERT INTO t VALUES ('claude', 1)").unwrap();

    let rows = conn
        .query("SELECT agent, SUM(cnt) as total FROM t GROUP BY agent ORDER BY total DESC")
        .unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Text("claude".into()));
    assert_eq!(rows[0].get(1).unwrap(), &SqliteValue::Integer(2));
}

#[test]
fn verify_nullable_columns() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT)")
        .unwrap();
    conn.execute_with_params(
        "INSERT INTO t VALUES (?1, ?2)",
        &[SqliteValue::Integer(1), SqliteValue::Null],
    )
    .unwrap();

    let rows = conn.query("SELECT val FROM t WHERE id = 1").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Null,
        "NULL column should return Null variant"
    );

    // IS NULL comparison
    let null_rows = conn.query("SELECT id FROM t WHERE val IS NULL").unwrap();
    assert_eq!(null_rows.len(), 1, "IS NULL should find 1 row");
}

#[test]
fn verify_like_operator() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(name TEXT)").unwrap();
    conn.execute("INSERT INTO t VALUES ('authentication')")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('authorization')")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('other')").unwrap();

    let rows = conn
        .query("SELECT name FROM t WHERE name LIKE 'auth%'")
        .unwrap();
    assert_eq!(rows.len(), 2, "LIKE 'auth%' should match 2 rows");
}

#[test]
fn verify_subquery() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER, val INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, 10)").unwrap();
    conn.execute("INSERT INTO t VALUES (2, 20)").unwrap();
    conn.execute("INSERT INTO t VALUES (3, 30)").unwrap();

    let rows = conn
        .query("SELECT id FROM t WHERE val > (SELECT AVG(val) FROM t)")
        .unwrap();
    assert_eq!(rows.len(), 1, "Subquery should find 1 row above average");
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Integer(3));
}

#[test]
fn verify_coalesce_and_ifnull() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    let rows = conn
        .query("SELECT COALESCE(NULL, NULL, 'fallback')")
        .unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("fallback".into())
    );

    let rows = conn.query("SELECT IFNULL(NULL, 'default')").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("default".into())
    );
}

#[test]
fn verify_begin_concurrent() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT)")
        .unwrap();

    // BEGIN CONCURRENT is frankensqlite's MVCC multi-writer mode
    conn.execute("BEGIN CONCURRENT").unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'concurrent')")
        .unwrap();
    conn.execute("COMMIT").unwrap();

    let rows = conn.query("SELECT val FROM t WHERE id = 1").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("concurrent".into()),
        "BEGIN CONCURRENT transaction should persist data"
    );
}
