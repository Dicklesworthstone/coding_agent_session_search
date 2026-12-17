use assert_cmd::Command;
use coding_agent_search::franken_sync::Connection as FrankenConnection;
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::search::tantivy::expected_index_dir;
use fs2::FileExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};
use util::e2e_log::PhaseTracker;
use walkdir::WalkDir;

mod util;

fn test_canonical_json_value(value: Value) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.into_iter().map(test_canonical_json_value).collect())
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut canonical = serde_json::Map::new();
            for (key, value) in entries {
                canonical.insert(key, test_canonical_json_value(value));
            }
            Value::Object(canonical)
        }
        other => other,
    }
}

fn test_doctor_canonical_blake3(prefix: &str, value: Value) -> String {
    let canonical = test_canonical_json_value(value);
    let encoded = serde_json::to_vec(&canonical).expect("canonical json");
    let mut hasher = blake3::Hasher::new();
    hasher.update(prefix.as_bytes());
    hasher.update(&[0]);
    hasher.update(&encoded);
    format!("{prefix}-{}", hasher.finalize().to_hex())
}

fn test_original_path_blake3(path: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"doctor-raw-mirror-original-path-v1");
    hasher.update(&[0]);
    hasher.update(path.as_bytes());
    hasher.finalize().to_hex().to_string()
}

fn test_file_blake3(path: &Path) -> String {
    blake3::hash(&fs::read(path).expect("read file for blake3"))
        .to_hex()
        .to_string()
}

fn test_paths_equivalent(left: &str, right: &Path) -> bool {
    fn normalize(path: &Path) -> std::path::PathBuf {
        match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(_) => path.to_path_buf(),
        }
    }

    normalize(Path::new(left)) == normalize(right)
}

fn test_error_code(payload: &Value) -> Option<i64> {
    payload
        .pointer("/error/code")
        .or_else(|| payload.pointer("/err/code"))
        .or_else(|| payload.get("code"))
        .and_then(Value::as_i64)
}

fn test_error_kind(payload: &Value) -> Option<&str> {
    payload
        .pointer("/error/kind")
        .or_else(|| payload.pointer("/err/kind"))
        .or_else(|| payload.get("kind"))
        .and_then(Value::as_str)
}

fn doctor_error_json(stderr: &[u8]) -> Value {
    let text = std::str::from_utf8(stderr).expect("UTF-8 doctor diagnostic");
    // Nested doctor commands are normalized to flags. The CLI documents one
    // teaching note per correction before its otherwise complete JSON error.
    let json = text
        .lines()
        .skip_while(|line| line.starts_with("note: auto-corrected: "))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&json).expect("JSON error after documented correction notes")
}

fn write_raw_mirror_fixture(
    data_dir: &Path,
    provider: &str,
    source_id: &str,
    origin_kind: &str,
    original_path: &Path,
    bytes: &[u8],
) -> Value {
    write_raw_mirror_fixture_with_db_links(
        data_dir,
        provider,
        source_id,
        origin_kind,
        original_path,
        bytes,
        json!([{
            "conversation_id": 1,
            "message_count": 1,
            "source_path": original_path.to_string_lossy(),
            "started_at_ms": 1_700_000_000_000_i64
        }]),
    )
}

fn write_raw_mirror_fixture_with_db_links(
    data_dir: &Path,
    provider: &str,
    source_id: &str,
    origin_kind: &str,
    original_path: &Path,
    bytes: &[u8],
    db_links: Value,
) -> Value {
    let blob_blake3 = blake3::hash(bytes).to_hex().to_string();
    let blob_relative_path = format!("blobs/blake3/{}/{}.raw", &blob_blake3[..2], blob_blake3);
    let original_path_str = original_path.to_string_lossy().into_owned();
    let original_path_blake3 = test_original_path_blake3(&original_path_str);
    let manifest_id = test_doctor_canonical_blake3(
        "doctor-raw-mirror-manifest-id-v1",
        json!({
            "provider": provider,
            "source_id": source_id,
            "origin_kind": origin_kind,
            "origin_host": Value::Null,
            "original_path_blake3": original_path_blake3,
            "blob_blake3": blob_blake3,
        }),
    );
    let mut manifest = json!({
        "schema_version": 1,
        "manifest_kind": "cass_raw_session_mirror_v1",
        "manifest_id": manifest_id,
        "blob_hash_algorithm": "blake3",
        "blob_blake3": blob_blake3,
        "blob_relative_path": blob_relative_path,
        "blob_size_bytes": bytes.len() as u64,
        "provider": provider,
        "source_id": source_id,
        "origin_kind": origin_kind,
        "origin_host": Value::Null,
        "original_path": original_path_str,
        "redacted_original_path": "[external]/pruned-session.jsonl",
        "original_path_blake3": original_path_blake3,
        "captured_at_ms": 1_733_000_000_000_i64,
        "source_mtime_ms": 1_733_000_000_000_i64,
        "source_size_bytes": bytes.len() as u64,
        "compression": {
            "state": "none",
            "algorithm": Value::Null,
            "uncompressed_size_bytes": bytes.len() as u64
        },
        "encryption": {
            "state": "none",
            "algorithm": Value::Null,
            "key_id": Value::Null,
            "envelope_version": Value::Null
        },
        "db_links": db_links,
        "verification": {
            "status": "captured",
            "verifier": "cli_doctor_fixture",
            "content_blake3": Value::Null,
            "verified_at_ms": Value::Null
        }
    });
    let manifest_blake3 =
        test_doctor_canonical_blake3("doctor-raw-mirror-manifest-v1", manifest.clone());
    manifest["manifest_blake3"] = json!(manifest_blake3);

    let root = data_dir.join("raw-mirror").join("v1");
    let blob_path = root.join(manifest["blob_relative_path"].as_str().expect("blob rel"));
    fs::create_dir_all(blob_path.parent().expect("blob parent")).expect("create blob parent");
    fs::write(&blob_path, bytes).expect("write raw mirror blob");
    let manifest_path = root.join("manifests").join(format!(
        "{}.json",
        manifest["manifest_id"].as_str().expect("manifest id")
    ));
    fs::create_dir_all(manifest_path.parent().expect("manifest parent"))
        .expect("create manifest parent");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("manifest json"),
    )
    .expect("write manifest");
    manifest
}

fn rewrite_raw_mirror_manifest(data_dir: &Path, manifest: &Value, next_manifest: &Value) {
    let manifest_id = manifest["manifest_id"].as_str().expect("manifest id");
    let manifest_path = data_dir
        .join("raw-mirror")
        .join("v1")
        .join("manifests")
        .join(format!("{manifest_id}.json"));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(next_manifest).expect("manifest json"),
    )
    .expect("rewrite raw mirror manifest");
}

fn cass_cmd(test_home: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("XDG_DATA_HOME", test_home)
        .env("XDG_CONFIG_HOME", test_home)
        .env("HOME", test_home)
        // HOME does not isolate Claude Code or Codex on Windows (their roots
        // come from the profile known folder) or under inherited overrides.
        .env("CLAUDE_CONFIG_DIR", test_home.join(".claude"))
        .env("CODEX_HOME", test_home.join(".codex"))
        .current_dir(test_home);
    cmd
}

fn seed_healthy_empty_index(test_home: &Path, data_dir: &Path) {
    let out = cass_cmd(test_home)
        .args([
            "index",
            "--force-rebuild",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run seed index");
    assert!(
        out.status.success(),
        "seed index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_test_sqlite_db(path: &Path, marker: &str) {
    fs::create_dir_all(path.parent().expect("sqlite db parent")).expect("create sqlite db parent");
    let conn = FrankenConnection::open(path.to_string_lossy().into_owned())
        .expect("open frankensqlite fixture db");
    conn.execute_compat(
        "CREATE TABLE restore_probe(marker TEXT NOT NULL)",
        coding_agent_search::franken_sync::params![],
    )
    .expect("create restore probe table");
    conn.execute_compat(
        "INSERT INTO restore_probe(marker) VALUES (?1)",
        coding_agent_search::franken_sync::params![marker],
    )
    .expect("insert restore probe marker");
    let _ = conn.query("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(conn);
}

struct DoctorBackupFixture {
    backup_id: String,
    backup_db_path: std::path::PathBuf,
    manifest_path: std::path::PathBuf,
}

fn write_candidate_promotion_backup_fixture(
    data_dir: &Path,
    backup_id: &str,
    marker: &str,
) -> DoctorBackupFixture {
    let backup_dir = data_dir
        .join("doctor")
        .join("candidate-promotions")
        .join(backup_id)
        .join("backup");
    let live_db_path = backup_dir.join("live").join("agent_search.db");
    let candidate_db_path = backup_dir.join("candidate").join("candidate.db");
    write_test_sqlite_db(&live_db_path, marker);
    write_test_sqlite_db(&candidate_db_path, "candidate-promoted-state");
    let live_hash = test_file_blake3(&live_db_path);
    let candidate_hash = test_file_blake3(&candidate_db_path);
    let mut artifacts = vec![
        json!({
            "artifact_kind": "candidate_archive_db_backup",
            "asset_class": "backup_bundle",
            "source_path": candidate_db_path.to_string_lossy(),
            "redacted_source_path": "[cass-data]/doctor/candidates/fixture/database/candidate.db",
            "backup_path": candidate_db_path.to_string_lossy(),
            "redacted_backup_path": "[cass-data]/doctor/candidate-promotions/fixture/backup/candidate/candidate.db",
            "target_path": data_dir.join("agent_search.db").to_string_lossy(),
            "redacted_target_path": "[cass-data]/agent_search.db",
            "size_bytes": fs::metadata(&candidate_db_path).expect("candidate db metadata").len(),
            "checksum_blake3": candidate_hash,
            "copied_to_backup": true,
            "promoted_to_live": false
        }),
        json!({
            "artifact_kind": "prior_live_archive_db_backup",
            "asset_class": "backup_bundle",
            "source_path": data_dir.join("agent_search.db").to_string_lossy(),
            "redacted_source_path": "[cass-data]/agent_search.db",
            "backup_path": live_db_path.to_string_lossy(),
            "redacted_backup_path": "[cass-data]/doctor/candidate-promotions/fixture/backup/live/agent_search.db",
            "target_path": data_dir.join("agent_search.db").to_string_lossy(),
            "redacted_target_path": "[cass-data]/agent_search.db",
            "size_bytes": fs::metadata(&live_db_path).expect("live db metadata").len(),
            "checksum_blake3": live_hash,
            "copied_to_backup": true,
            "promoted_to_live": false
        }),
    ];
    let live_wal_path = live_db_path.with_file_name("agent_search.db-wal");
    if live_wal_path.exists() {
        artifacts.push(json!({
            "artifact_kind": "prior_live_archive_wal_backup",
            "asset_class": "backup_bundle",
            "source_path": data_dir.join("agent_search.db-wal").to_string_lossy(),
            "redacted_source_path": "[cass-data]/agent_search.db-wal",
            "backup_path": live_wal_path.to_string_lossy(),
            "redacted_backup_path": "[cass-data]/doctor/candidate-promotions/fixture/backup/live/agent_search.db-wal",
            "target_path": data_dir.join("agent_search.db-wal").to_string_lossy(),
            "redacted_target_path": "[cass-data]/agent_search.db-wal",
            "size_bytes": fs::metadata(&live_wal_path).expect("live wal metadata").len(),
            "checksum_blake3": test_file_blake3(&live_wal_path),
            "copied_to_backup": true,
            "promoted_to_live": false
        }));
    }
    let live_shm_path = live_db_path.with_file_name("agent_search.db-shm");
    if live_shm_path.exists() {
        artifacts.push(json!({
            "artifact_kind": "prior_live_archive_shm_backup",
            "asset_class": "backup_bundle",
            "source_path": data_dir.join("agent_search.db-shm").to_string_lossy(),
            "backup_path": live_shm_path.to_string_lossy(),
            "target_path": data_dir.join("agent_search.db-shm").to_string_lossy(),
            "size_bytes": fs::metadata(&live_shm_path).expect("live shm metadata").len(),
            "checksum_blake3": test_file_blake3(&live_shm_path),
            "copied_to_backup": true,
            "promoted_to_live": false
        }));
    }
    let manifest_path = backup_dir.join("manifest.json");
    fs::create_dir_all(manifest_path.parent().expect("backup manifest parent"))
        .expect("create backup manifest parent");
    let manifest = json!({
        "schema_version": 1,
        "manifest_kind": "cass_doctor_candidate_promotion_backup_manifest_v1",
        "promotion_id": backup_id,
        "candidate_id": "candidate-fixture",
        "backup_dir": backup_dir.to_string_lossy(),
        "redacted_backup_dir": "[cass-data]/doctor/candidate-promotions/fixture/backup",
        "plan_fingerprint": "fixture-plan",
        "coverage_gate_status": "fixture",
        "coverage_promote_allowed": true,
        "expected_live_inventory": {},
        "live_inventory_before": {},
        "derived_assets_consistency_status": "fixture",
        "derived_lexical_rebuild_required": false,
        "derived_semantic_rebuild_required": false,
        "artifacts": artifacts
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("backup manifest json"),
    )
    .expect("write backup manifest");
    DoctorBackupFixture {
        backup_id: backup_id.to_string(),
        backup_db_path: live_db_path,
        manifest_path,
    }
}

fn cleanup_fingerprint_from_preview(payload: &Value) -> String {
    payload
        .pointer("/quarantine/lexical_cleanup_dry_run/approval_fingerprint")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .pointer("/quarantine/summary/cleanup_dry_run_approval_fingerprint")
                .and_then(Value::as_str)
        })
        .expect("cleanup dry-run approval fingerprint")
        .to_string()
}

fn run_doctor_cleanup_preview(test_home: &Path, data_dir: &Path) -> Value {
    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "cleanup",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor cleanup preview");
    assert!(
        !out.stdout.is_empty(),
        "cass doctor cleanup preview should emit JSON even when health is degraded: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("doctor cleanup preview JSON")
}

fn run_doctor_cleanup_apply(test_home: &Path, data_dir: &Path, fingerprint: &str) -> Value {
    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "cleanup",
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor cleanup apply");
    assert!(
        !out.stdout.is_empty(),
        "cass doctor cleanup apply should emit JSON even when health remains degraded: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("doctor cleanup apply JSON")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DoctorNoWriteTreeEntry {
    entry_kind: String,
    size_bytes: u64,
    modified_ms: Option<u128>,
    blake3: Option<String>,
}

fn doctor_no_write_snapshot(root: &Path) -> BTreeMap<String, DoctorNoWriteTreeEntry> {
    let mut entries = BTreeMap::new();
    if !root.exists() {
        return entries;
    }
    for entry in WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
    {
        let entry = entry.expect("walk no-write snapshot");
        let path = entry.path();
        if path == root {
            continue;
        }
        let metadata = fs::symlink_metadata(path).expect("snapshot metadata");
        let relative_path = path
            .strip_prefix(root)
            .expect("strip snapshot root")
            .to_string_lossy()
            .replace('\\', "/");
        let entry_kind = if metadata.file_type().is_symlink() {
            "symlink"
        } else if metadata.is_dir() {
            "dir"
        } else if metadata.is_file() {
            "file"
        } else {
            "other"
        }
        .to_string();
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis());
        let blake3 = if metadata.is_file() {
            Some(
                blake3::hash(&fs::read(path).expect("snapshot file"))
                    .to_hex()
                    .to_string(),
            )
        } else {
            None
        };
        entries.insert(
            relative_path,
            DoctorNoWriteTreeEntry {
                entry_kind,
                size_bytes: metadata.len(),
                modified_ms,
                blake3,
            },
        );
    }
    entries
}

fn ensure_codex_agent(conn: &FrankenConnection) -> i64 {
    conn.query_row_map(
        "SELECT id FROM agents WHERE slug = 'codex' LIMIT 1",
        &[],
        |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
    )
    .or_else(|_| {
        let next_id: i64 =
            conn.query_row_map("SELECT COALESCE(MAX(id), 0) + 1 FROM agents", &[], |row| {
                row.get_typed(0)
            })?;
        conn.execute_compat(
            "INSERT INTO agents (id, slug, name, version, kind, created_at, updated_at)
             VALUES (?1, 'codex', 'Codex', 'test', 'agent', 0, 0)",
            coding_agent_search::franken_sync::params![next_id],
        )?;
        Ok::<i64, coding_agent_search::franken_sync::FrankenError>(next_id)
    })
    .expect("codex agent id")
}

fn corrupt_unused_secondary_index_entry(db_path: &Path) {
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned())
        .expect("open db for corruption fixture");
    conn.execute_compat(
        "CREATE TABLE doctor_integrity_probe(id INTEGER PRIMARY KEY, payload TEXT)",
        coding_agent_search::franken_sync::params![],
    )
    .expect("create integrity probe table");
    conn.execute_compat(
        "CREATE INDEX idx_doctor_integrity_probe_payload ON doctor_integrity_probe(payload)",
        coding_agent_search::franken_sync::params![],
    )
    .expect("create integrity probe index");
    for id in 1_i64..=16 {
        let payload = format!("integrity probe payload {id:02}");
        conn.execute_compat(
            "INSERT INTO doctor_integrity_probe(id, payload) VALUES (?1, ?2)",
            coding_agent_search::franken_sync::params![id, payload.as_str()],
        )
        .expect("insert integrity probe row");
    }
    let quick_before: String = conn
        .query_row_map(
            "PRAGMA quick_check(1);",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("quick_check before corruption");
    assert_eq!(quick_before, "ok");
    let index_root_page: i64 = conn
        .query_row_map(
            "SELECT rootpage FROM sqlite_master WHERE type = 'index' AND name = 'idx_doctor_integrity_probe_payload'",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("integrity probe index root page");
    let page_size: i64 = conn
        .query_row_map(
            "PRAGMA page_size;",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .unwrap_or(4096);
    conn.query("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("checkpoint fixture db before raw page mutation");
    drop(conn);

    assert!(
        index_root_page > 1,
        "test fixture must corrupt a non-schema index page, got root_page={index_root_page}"
    );
    let offset = ((index_root_page as u64) - 1) * (page_size as u64);
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(db_path)
        .expect("open db file for index corruption");
    file.seek(SeekFrom::Start(offset))
        .expect("seek to probe index root page");
    let mut page = vec![0_u8; page_size as usize];
    file.read_exact(&mut page)
        .expect("read probe index root page");
    let needle = b"integrity probe payload 08";
    let needle_pos = page
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("probe index page should contain payload 08");
    let digit_offset = offset + (needle_pos + needle.len() - 1) as u64;
    file.seek(SeekFrom::Start(digit_offset))
        .expect("seek to probe index payload byte");
    file.write_all(b"9")
        .expect("mutate index payload without touching table row");
    file.flush().expect("flush corrupt index fixture");
    drop(file);

    let verify_conn = FrankenConnection::open(db_path.to_string_lossy().into_owned())
        .expect("reopen corrupted fixture");
    let quick_after: String = verify_conn
        .query_row_map(
            "PRAGMA quick_check(1);",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("quick_check after index corruption");
    assert_eq!(
        quick_after, "ok",
        "fixture must model corruption that quick_check misses"
    );
    let integrity_after: String = verify_conn
        .query_row_map(
            "PRAGMA integrity_check;",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("integrity_check after index corruption");
    assert_ne!(
        integrity_after, "ok",
        "fixture must model corruption that full integrity_check catches"
    );
}

#[test]
fn doctor_json_fails_when_full_integrity_check_finds_archive_corruption() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let db_path = data_dir.join("agent_search.db");
    corrupt_unused_secondary_index_entry(&db_path);

    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json against corrupt archive");
    assert!(
        !out.status.success(),
        "cass doctor --json should fail on integrity corruption: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    let database_check = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("database"))
        .expect("database check");
    assert_eq!(database_check["status"].as_str(), Some("fail"));
    assert_eq!(
        database_check["anomaly_class"].as_str(),
        Some("archive-db-corrupt")
    );
    assert!(
        database_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("integrity_check")),
        "database check should name the failing integrity_check: {database_check:#}"
    );
    assert_eq!(payload["healthy"].as_bool(), Some(false));
    assert_eq!(
        payload["health_class"].as_str(),
        Some("degraded-archive-risk")
    );
    assert_eq!(payload["needs_rebuild"].as_bool(), Some(true));
}

/// SQLite page-1 header: first freelist trunk page and total freelist pages,
/// both big-endian u32 (SQLite file format §1.3).
const SQLITE_HEADER_FREELIST_TRUNK_OFFSET: u64 = 32;
const SQLITE_HEADER_FREELIST_COUNT_OFFSET: u64 = 36;

fn read_be_u32_at(path: &Path, offset: u64) -> u32 {
    let mut file = fs::File::open(path).expect("open db for header read");
    file.seek(SeekFrom::Start(offset)).expect("seek header");
    let mut bytes = [0_u8; 4];
    file.read_exact(&mut bytes).expect("read header u32");
    u32::from_be_bytes(bytes)
}

fn write_be_u32_at(path: &Path, offset: u64, value: u32) {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open db for raw write");
    file.seek(SeekFrom::Start(offset)).expect("seek raw write");
    file.write_all(&value.to_be_bytes()).expect("raw write");
    file.sync_all().expect("sync raw write");
}

/// The engine's own integrity verdict, or the error that kept the engine
/// from opening the file at all (damage can fail the open itself).
fn engine_integrity_check(db_path: &Path) -> String {
    match FrankenConnection::open(db_path.to_string_lossy().into_owned()) {
        Ok(conn) => conn
            .query_row_map(
                "PRAGMA integrity_check;",
                &[],
                |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
            )
            .unwrap_or_else(|err| format!("integrity_check error: {err}")),
        Err(err) => format!("open error: {err}"),
    }
}

/// Fill then empty a scratch table so its pages land on the durable freelist,
/// fold the WAL into the main file, and return (page_size, root page of the
/// canonical `conversations` table, freelist trunk, freelist count).
fn seed_durable_freelist(db_path: &Path) -> (u64, u32, u32, u32) {
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned())
        .expect("open db for freelist fixture");
    conn.execute_compat(
        "CREATE TABLE leak_probe(id INTEGER PRIMARY KEY, payload TEXT NOT NULL)",
        coding_agent_search::franken_sync::params![],
    )
    .expect("create leak probe table");
    for id in 1_i64..=24 {
        let payload = format!("{id:04}{}", "leak probe payload ".repeat(180));
        conn.execute_compat(
            "INSERT INTO leak_probe(id, payload) VALUES (?1, ?2)",
            coding_agent_search::franken_sync::params![id, payload.as_str()],
        )
        .expect("insert leak probe row");
    }
    conn.execute_compat(
        "DELETE FROM leak_probe",
        coding_agent_search::franken_sync::params![],
    )
    .expect("empty leak probe table");
    let conversations_root: i64 = conn
        .query_row_map(
            "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 'conversations'",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("conversations root page");
    let page_size: i64 = conn
        .query_row_map(
            "PRAGMA page_size;",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("page size");
    conn.query("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("checkpoint freelist fixture");
    drop(conn);
    let trunk = read_be_u32_at(db_path, SQLITE_HEADER_FREELIST_TRUNK_OFFSET);
    let count = read_be_u32_at(db_path, SQLITE_HEADER_FREELIST_COUNT_OFFSET);
    assert!(
        trunk > 1 && count >= 8,
        "fixture needs a durable freelist on disk: trunk={trunk} count={count}"
    );
    (
        u64::try_from(page_size).expect("page size"),
        u32::try_from(conversations_root).expect("root page"),
        trunk,
        count,
    )
}

/// Model the owner's archive (2l1b0.73): pages that left the freelist without
/// entering a tree. Detaching the whole freelist from the header leaves every
/// formerly free page unowned. Returns the number of leaked pages.
fn leak_freelist_pages(db_path: &Path) -> u32 {
    let (_, _, _, count) = seed_durable_freelist(db_path);
    write_be_u32_at(db_path, SQLITE_HEADER_FREELIST_TRUNK_OFFSET, 0);
    write_be_u32_at(db_path, SQLITE_HEADER_FREELIST_COUNT_OFFSET, 0);
    let integrity = engine_integrity_check(db_path);
    assert!(
        integrity.ends_with("is never used"),
        "fixture must leave only leaked pages: {integrity}"
    );
    count
}

/// The bead's negative case: a page owned twice. Point the first freelist
/// leaf at the live `conversations` root, so the freelist and a table b-tree
/// both claim it.
fn double_reference_a_table_root(db_path: &Path) {
    let (page_size, conversations_root, trunk, _) = seed_durable_freelist(db_path);
    let trunk_offset = (u64::from(trunk) - 1) * page_size;
    let leaf_count = read_be_u32_at(db_path, trunk_offset + 4);
    assert!(leaf_count >= 1, "fixture needs a freelist leaf to redirect");
    write_be_u32_at(db_path, trunk_offset + 8, conversations_root);
    let integrity = engine_integrity_check(db_path);
    assert!(
        integrity != "ok" && !integrity.contains("is never used"),
        "fixture must fail integrity_check with a non-leak error: {integrity}"
    );
}

fn run_repair_leaked_pages(test_home: &Path, data_dir: &Path, mode: &str) -> std::process::Output {
    cass_cmd(test_home)
        .args([
            "doctor",
            "--repair-leaked-pages",
            mode,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --repair-leaked-pages")
}

fn doctor_check_payload(test_home: &Path, data_dir: &Path) -> Value {
    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");
    serde_json::from_slice(&out.stdout).expect("doctor json")
}

fn doctor_database_check(payload: &Value) -> Value {
    payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("database"))
        .expect("database check")
        .clone()
}

#[test]
fn doctor_repair_leaked_pages_frees_only_leaked_pages_behind_a_restorable_backup() {
    let tracker = PhaseTracker::new(
        "cli_doctor",
        "doctor_repair_leaked_pages_frees_only_leaked_pages_behind_a_restorable_backup",
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    let db_path = data_dir.join("agent_search.db");
    let leaked = tracker.phase(
        "fixture",
        "seed an archive, then detach its durable freelist so every free page leaks",
        || {
            seed_healthy_empty_index(test_home, &data_dir);
            leak_freelist_pages(&db_path)
        },
    );
    let leaked_db_blake3 = test_file_blake3(&db_path);

    // Read-only doctor names the in-place repair, not the generic planner.
    let phase = tracker.start(
        "doctor_check",
        Some("read-only doctor routes to the repair"),
    );
    let check = doctor_check_payload(test_home, &data_dir);
    let database = doctor_database_check(&check);
    assert_eq!(database["status"].as_str(), Some("fail"), "{database:#}");
    assert!(
        database["message"]
            .as_str()
            .is_some_and(|message| message.contains("--repair-leaked-pages")),
        "{database:#}"
    );
    assert_eq!(
        check["operation_outcome"]["next_command"].as_str(),
        Some("cass doctor --repair-leaked-pages --dry-run --json"),
        "{:#}",
        check["operation_outcome"]
    );
    tracker.end(
        "doctor_check",
        Some("read-only doctor routes to the repair"),
        phase,
    );

    // Dry-run classifies without touching the archive.
    let phase = tracker.start("dry_run", Some("classify leak-only damage read-only"));
    let dry = run_repair_leaked_pages(test_home, &data_dir, "--dry-run");
    assert!(
        dry.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry: Value = serde_json::from_slice(&dry.stdout).expect("dry-run json");
    assert_eq!(dry["inspection"]["status"].as_str(), Some("leaked_pages"));
    assert_eq!(
        dry["planned_action"].as_str(),
        Some("free_leaked_pages_in_place")
    );
    assert_eq!(dry["inspection"]["freelist_count"].as_i64(), Some(0));
    assert_eq!(test_file_blake3(&db_path), leaked_db_blake3);
    tracker.end(
        "dry_run",
        Some("classify leak-only damage read-only"),
        phase,
    );

    // Mutation without --yes is refused with an advertised pair.
    let phase = tracker.start("refuse_without_yes", Some("mutation requires --yes"));
    let refused = cass_cmd(test_home)
        .args([
            "doctor",
            "--repair-leaked-pages",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run repair without --yes");
    assert_eq!(refused.status.code(), Some(4));
    let refused = doctor_error_json(&refused.stderr);
    assert_eq!(test_error_kind(&refused), Some("refused-unsafe"));
    assert_eq!(test_file_blake3(&db_path), leaked_db_blake3);
    tracker.end("refuse_without_yes", Some("mutation requires --yes"), phase);

    let phase = tracker.start("apply", Some("free leaked pages behind a backup"));
    let applied = run_repair_leaked_pages(test_home, &data_dir, "--yes");
    assert!(
        applied.status.success(),
        "repair failed: stdout={} stderr={}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied: Value = serde_json::from_slice(&applied.stdout).expect("repair json");
    assert_eq!(applied["status"].as_str(), Some("repaired"), "{applied:#}");
    assert_eq!(
        applied["freed_pages"].as_u64(),
        Some(u64::from(leaked)),
        "exactly the detached freelist pages are freed: {applied:#}"
    );
    assert_eq!(
        applied["inspection_after"]["status"].as_str(),
        Some("clean")
    );
    for count in ["conversations", "messages"] {
        assert_eq!(
            applied["inspection_after"][count], applied["inspection_before"][count],
            "{count} must be unchanged: {applied:#}"
        );
    }
    tracker.end("apply", Some("free leaked pages behind a backup"), phase);

    // Independent of the command's own report: the engine now passes and the
    // freed pages sit on the freelist.
    let phase = tracker.start(
        "independent_verify",
        Some("engine integrity_check, freelist_count and doctor check after repair"),
    );
    assert_eq!(engine_integrity_check(&db_path), "ok");
    let freelist_after: i64 = FrankenConnection::open(db_path.to_string_lossy().into_owned())
        .expect("open repaired db")
        .query_row_map(
            "PRAGMA freelist_count;",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .expect("freelist_count");
    assert_eq!(freelist_after, i64::from(leaked));
    let database = doctor_database_check(&doctor_check_payload(test_home, &data_dir));
    assert_eq!(database["status"].as_str(), Some("pass"), "{database:#}");
    tracker.end(
        "independent_verify",
        Some("engine integrity_check, freelist_count and doctor check after repair"),
        phase,
    );

    // The pre-repair bundle is a verified, restorable doctor backup.
    let phase = tracker.start(
        "backup_rollback",
        Some("verify the backup, rehearse and apply the restore"),
    );
    let backup_id = applied["backup_id"]
        .as_str()
        .expect("backup id")
        .to_string();
    let verify = cass_cmd(test_home)
        .args([
            "doctor",
            "backups",
            "verify",
            backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run backups verify");
    assert!(
        verify.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify: Value = serde_json::from_slice(&verify.stdout).expect("verify json");
    assert_eq!(
        verify["backup_verification"]["status"].as_str(),
        Some("verified"),
        "{verify:#}"
    );
    assert_eq!(
        verify["backup_verification"]["backup_kind"].as_str(),
        Some("leaked-pages-repair")
    );
    assert_eq!(
        verify["backup_verification"]["prior_live_db_blake3"].as_str(),
        Some(leaked_db_blake3.as_str())
    );

    let rehearsal = cass_cmd(test_home)
        .args([
            "doctor",
            "backups",
            "restore",
            backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run restore rehearsal");
    assert!(
        rehearsal.status.success(),
        "rehearsal failed: {}",
        String::from_utf8_lossy(&rehearsal.stderr)
    );
    let rehearsal: Value = serde_json::from_slice(&rehearsal.stdout).expect("rehearsal json");
    let fingerprint = rehearsal["restore_plan"]["plan_fingerprint"]
        .as_str()
        .expect("restore fingerprint")
        .to_string();
    let restored = cass_cmd(test_home)
        .args([
            "doctor",
            "backups",
            "restore",
            backup_id.as_str(),
            "--yes",
            "--plan-fingerprint",
            fingerprint.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run restore apply");
    assert!(
        restored.status.success(),
        "restore apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&restored.stdout),
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(test_file_blake3(&db_path), leaked_db_blake3);
    assert!(engine_integrity_check(&db_path).ends_with("is never used"));
    tracker.end(
        "backup_rollback",
        Some("verify the backup, rehearse and apply the restore"),
        phase,
    );
    tracker.complete();
}

#[test]
fn doctor_repair_leaked_pages_refuses_a_doubled_reference() {
    let tracker = PhaseTracker::new(
        "cli_doctor",
        "doctor_repair_leaked_pages_refuses_a_doubled_reference",
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    let db_path = data_dir.join("agent_search.db");
    tracker.phase(
        "fixture",
        "seed an archive, then point a freelist leaf at a live table root",
        || {
            seed_healthy_empty_index(test_home, &data_dir);
            double_reference_a_table_root(&db_path);
        },
    );
    let damaged_blake3 = test_file_blake3(&db_path);

    let phase = tracker.start(
        "refusal",
        Some("doctor, dry-run and --yes all refuse the leak repair"),
    );
    let check = doctor_check_payload(test_home, &data_dir);
    assert_eq!(
        doctor_database_check(&check)["status"].as_str(),
        Some("fail")
    );
    assert_ne!(
        check["operation_outcome"]["next_command"].as_str(),
        Some("cass doctor --repair-leaked-pages --dry-run --json"),
        "a doubled reference must not be routed to the leak repair"
    );

    let dry = run_repair_leaked_pages(test_home, &data_dir, "--dry-run");
    assert!(dry.status.success());
    let dry: Value = serde_json::from_slice(&dry.stdout).expect("dry-run json");
    assert_eq!(dry["inspection"]["status"].as_str(), Some("other_damage"));
    assert_eq!(dry["planned_action"].as_str(), Some("refuse"));
    assert_eq!(
        dry["next_command"].as_str(),
        Some("cass doctor repair --dry-run --json")
    );

    let applied = run_repair_leaked_pages(test_home, &data_dir, "--yes");
    assert_eq!(
        applied.status.code(),
        Some(5),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    let error = doctor_error_json(&applied.stderr);
    assert_eq!(test_error_kind(&error), Some("data-corruption"));
    assert_eq!(test_file_blake3(&db_path), damaged_blake3);
    assert!(
        !data_dir
            .join("doctor")
            .join("candidate-promotions")
            .exists()
            || fs::read_dir(data_dir.join("doctor").join("candidate-promotions"))
                .expect("read backup root")
                .next()
                .is_none(),
        "a refused repair takes no backup"
    );
    tracker.end(
        "refusal",
        Some("doctor, dry-run and --yes all refuse the leak repair"),
        phase,
    );
    tracker.complete();
}

#[test]
fn doctor_readonly_fts_preview_and_export_preserve_the_source_bundle() -> anyhow::Result<()> {
    for (fixture, readable) in [
        ("search_demo_data/agent_search.db", true),
        ("gh503/legacy_fts_config_shadow.db", false),
    ] {
        let probes: [&[&str]; 3] = [
            &["--rebuild-canonical-fts", "--dry-run"],
            &["--rebuild-canonical-fts", "--dry-run", "--yes"],
            &["--recover-from-archive", "exported"],
        ];
        for args in probes {
            // Give each invocation a fresh copy. A prior opener must not
            // prepare its namespace, repair the catalog or create a lock.
            let temp = tempfile::tempdir()?;
            let data = temp.path().join("data");
            fs::create_dir(&data)?;
            let db = data.join("agent_search.db");
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(fixture);
            fs::copy(&source, &db)?;
            let expected = test_file_blake3(&source);
            let result = cass_cmd(temp.path())
                .arg("doctor")
                .args(args)
                .args(["--json", "--data-dir"])
                .arg(&data)
                .output()?;
            anyhow::ensure!(test_file_blake3(&db) == expected, "{fixture} {args:?}");
            let contents = fs::read_dir(&data)?
                .map(|entry| entry.map(|item| item.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            anyhow::ensure!(
                contents == [std::ffi::OsString::from("agent_search.db")],
                "unexpected files after {fixture} {args:?}: {contents:?}"
            );
            let export = args.contains(&"--recover-from-archive");
            if export && !readable {
                anyhow::ensure!(result.status.code() == Some(13) && result.stdout.is_empty());
                let error: Value = serde_json::from_slice(&result.stderr)?;
                anyhow::ensure!(test_error_kind(&error) == Some("schema-repair-required"));
                anyhow::ensure!(!temp.path().join("exported").try_exists()?);
                continue;
            }
            anyhow::ensure!(result.status.success(), "{fixture} {args:?}: {result:?}");
            let plan: Value = serde_json::from_slice(&result.stdout)?;
            if export {
                anyhow::ensure!(plan.get("conversations_total").and_then(Value::as_u64) == Some(2));
            } else if readable {
                anyhow::ensure!(plan.get("dry_run").and_then(Value::as_bool) == Some(true));
                anyhow::ensure!(
                    plan.pointer("/parity/canonical_messages")
                        .and_then(Value::as_u64)
                        == Some(6)
                );
            } else {
                anyhow::ensure!(
                    plan.get("status").and_then(Value::as_str) == Some("shadow_structure_corrupt")
                );
            }
        }
    }
    Ok(())
}

#[test]
fn doctor_readonly_conflicting_fts_catalog_requires_writer_admission() -> anyhow::Result<()> {
    use anyhow::Context;

    // The demo has a rootless declaration and a materialized FTS table.
    // Change one byte of the rootless declaration in memory so the two
    // schemas disagree. Keep the record sizes and canonical tables intact.
    let mut bytes = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/search_demo_data/agent_search.db"),
    )?;
    let needle = b"message_id UNINDEXED,\n    tokenize='porter'";
    let offsets = bytes
        .windows(needle.len())
        .enumerate()
        .filter_map(|(offset, field)| (field == needle).then_some(offset))
        .collect::<Vec<_>>();
    anyhow::ensure!(!offsets.is_empty(), "rootless demo FTS declaration");
    for offset in offsets {
        let field = bytes
            .get_mut(offset + b"message_i".len())
            .context("message_id column in FTS declaration")?;
        *field = b'x';
    }
    let home = tempfile::tempdir()?;
    // A path containing "busy" used to make the readiness probe mistake
    // this hard failure for a transient lock and claim the database opened.
    let data = home.path().join("busy-archive");
    fs::create_dir(&data)?;
    let db = data.join("agent_search.db");
    fs::write(&db, &bytes)?;
    let run = |args: &[&str], hide_sqlite: bool| -> anyhow::Result<_> {
        let mut cmd = cass_cmd(home.path());
        if hide_sqlite {
            cmd.env("PATH", home.path());
        }
        let start = std::time::Instant::now();
        let out = cmd
            .args(args)
            .args(["--json", "--data-dir"])
            .arg(&data)
            .output()?;
        let response = if out.stdout.is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
        let value: Value = serde_json::from_slice(response)?;
        eprintln!(
            "{}",
            json!({"command": args, "exit_code": out.status.code(), "elapsed_ms": start.elapsed().as_millis(),
                "status": value.get("status"), "kind": test_error_kind(&value),
                "planned_action": value.get("planned_action"), "sqlite_hidden": hide_sqlite})
        );
        Ok((out.status.code(), value))
    };
    for (cmd, section, code) in [("status", "database", 0), ("health", "db", 1)] {
        let (exit, value) = run(&[cmd], true)?;
        anyhow::ensure!(exit == Some(code), "{value}");
        let state = value.get(section).context("database readiness state")?;
        anyhow::ensure!(
            state["opened"] == false && state["open_skipped"] == false,
            "{state}"
        );
        anyhow::ensure!(
            state["counts_skipped"] == true
                && state.get("messages") == Some(&Value::Null)
                && state.get("conversations") == Some(&Value::Null),
            "{state}"
        );
        anyhow::ensure!(state["schema"]["status"] == "unverified", "{state}");
        let plan = value
            .pointer("/recommended_commands/0")
            .context("missing inspection command")?;
        anyhow::ensure!(
            plan["id"] == "inspect-fts-schema" && plan["safety"] == "read-only",
            "{plan}"
        );
        anyhow::ensure!(
            plan["command"]
                .as_str()
                .is_some_and(|text| text.contains("--rebuild-canonical-fts --dry-run")
                    && text.contains("busy-archive")),
            "{plan}"
        );
        anyhow::ensure!(fs::read(&db)? == bytes);
    }
    for args in [
        ["stats"].as_slice(),
        &["doctor", "--recover-from-archive", "export"],
    ] {
        let (exit, error) = run(args, false)?;
        anyhow::ensure!(
            exit == Some(13) && test_error_kind(&error) == Some("schema-repair-required"),
            "{error}"
        );
        anyhow::ensure!(fs::read(&db)? == bytes);
    }
    anyhow::ensure!(!home.path().join("export").try_exists()?);
    let (exit, plan) = run(
        &["doctor", "--rebuild-canonical-fts", "--dry-run", "--yes"],
        true,
    )?;
    anyhow::ensure!(
        exit == Some(0) && plan["status"] == "conflicting_fts_schema",
        "{plan}"
    );
    anyhow::ensure!(plan["planned_action"] == "deduplicate_fts_schema_then_check_parity");
    anyhow::ensure!(
        plan["precondition"].as_str().is_some_and(
            |text| text.contains("exactly two") && text.contains("without a root page")
        )
    );
    anyhow::ensure!(plan["requires"] == json!(["sqlite3"]));
    anyhow::ensure!(fs::read(&db)? == bytes);

    let apply = ["doctor", "--rebuild-canonical-fts", "--yes"];
    #[cfg(unix)]
    {
        let (exit, error) = run(&apply, true)?;
        anyhow::ensure!(
            exit == Some(13) && test_error_kind(&error) == Some("missing-dependency"),
            "{error}"
        );
        anyhow::ensure!(fs::read(&db)? == bytes);
    }
    if !std::process::Command::new("sqlite3")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("SKIPPED explicit repair only. sqlite3 is unavailable.");
        return Ok(());
    }
    let (exit, repaired) = run(&apply, false)?;
    anyhow::ensure!(exit == Some(0), "{repaired}");
    let (exit, settled) = run(&["doctor", "--rebuild-canonical-fts", "--dry-run"], true)?;
    anyhow::ensure!(
        exit == Some(0) && settled["parity"]["status"] == "healthy",
        "{settled}"
    );
    anyhow::ensure!(
        settled["parity"]["canonical_messages"] == 6 && settled["parity"]["indexed_messages"] == 6
    );
    let (exit, status) = run(&["status"], true)?;
    anyhow::ensure!(
        exit == Some(0)
            && status["database"]["conversations"] == 2
            && status["database"]["messages"] == 6,
        "{status}"
    );
    Ok(())
}

/// GH #503: an archive whose `fts_messages_config` shadow carries the catalog
/// cass wrote before the #434 fix (a declared primary key with no
/// sqlite_master autoindex row). The fixture is a synthetic two-message
/// archive written by cass, with that one table rewritten by stock SQLite
/// (writable_schema); its paths come from the generating machine's scratch
/// directory. Ordinary opens still refuse that catalog, but since
/// frankensqlite 0.4.7 the deferred-FTS5 repair open binds the missing
/// autoindex (doctor_recover::ENGINE_REPAIRS_MISSING_FTS5_SHADOW_AUTOINDEX),
/// so status routes to the shadow repair, the dry-run plans it without
/// touching the bytes, and --yes rebuilds the derived shadow from the
/// unchanged canonical rows. Afterwards the archive opens normally, a repeat
/// dry-run finds the shadow healthy and plans no rebuild, and the
/// conversation indexes and searches again.
#[test]
fn doctor_rebuild_canonical_fts_repairs_the_503_legacy_shadow_catalog_in_place() {
    let tracker = PhaseTracker::new(
        "cli_doctor",
        "doctor_rebuild_canonical_fts_repairs_the_503_legacy_shadow_catalog_in_place",
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    let db_path = data_dir.join("agent_search.db");
    tracker.phase("fixture", "copy the legacy shadow-catalog archive", || {
        fs::create_dir_all(&data_dir).expect("data dir");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/gh503/legacy_fts_config_shadow.db"),
            &db_path,
        )
        .expect("copy fixture");
    });
    let legacy_blake3 = test_file_blake3(&db_path);

    let phase = tracker.start(
        "status",
        Some("the read-only probe routes the legacy catalog to the shadow repair"),
    );
    let status = cass_cmd(test_home)
        .args([
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass status");
    let status: Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(status["database"]["opened"].as_bool(), Some(false));
    let open_error = status["database"]["open_error"]
        .as_str()
        .expect("open_error");
    assert!(
        open_error.contains("missing implicit autoindex slot 1 for table `fts_messages_config`"),
        "{open_error}"
    );
    assert!(
        open_error.contains("cass doctor --rebuild-canonical-fts --dry-run --json"),
        "{open_error}"
    );
    assert!(
        !open_error.contains("cannot rebuild that shadow in place"),
        "{open_error}"
    );
    tracker.end(
        "status",
        Some("the read-only probe routes the legacy catalog to the shadow repair"),
        phase,
    );

    let data_dir_arg = data_dir.to_str().expect("utf8");
    let run = |args: &[&str]| {
        let out = cass_cmd(test_home)
            .args(args)
            .args(["--data-dir", data_dir_arg])
            .output()
            .expect("run cass");
        assert!(
            out.status.success(),
            "{args:?}: exit={:?} stdout={} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("one JSON document")
    };

    let phase = tracker.start(
        "dry_run",
        Some("the dry-run plans the rebuild and leaves the archive untouched"),
    );
    let plan = run(&["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"]);
    assert_eq!(plan["status"], "shadow_structure_corrupt", "{plan}");
    assert_eq!(
        plan["planned_action"], "drop_recreate_rebuild_from_canonical",
        "{plan}"
    );
    assert_eq!(test_file_blake3(&db_path), legacy_blake3);
    tracker.end(
        "dry_run",
        Some("the dry-run plans the rebuild and leaves the archive untouched"),
        phase,
    );

    let phase = tracker.start(
        "repair",
        Some("--yes rebuilds the derived shadow; the archive opens normally"),
    );
    let repaired = run(&["doctor", "--rebuild-canonical-fts", "--yes", "--json"]);
    assert_eq!(
        repaired["status"], "rebuilt_from_corrupt_shadow",
        "{repaired}"
    );
    assert_eq!(repaired["inserted_messages"], 2, "{repaired}");
    let status = run(&["status", "--json"]);
    assert_eq!(status["database"]["opened"], true, "{status}");
    assert_eq!(status["database"]["conversations"], 1, "{status}");
    assert_eq!(status["database"]["messages"], 2, "{status}");
    // The canonical rows are the fixture's, byte for byte.
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open");
    let messages: Vec<(i64, String)> = conn
        .query("SELECT idx, content FROM messages ORDER BY conversation_id, idx")
        .expect("messages")
        .into_iter()
        .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
        .collect();
    drop(conn);
    assert_eq!(
        messages,
        [
            (0, "legacyshadowneedle how do I rebuild".to_string()),
            (1, "canonicalreplyneedle run the repair".to_string()),
        ]
    );
    // The rebuilt shadow indexes every canonical message, and the plan is the
    // one any healthy shadow gets (record its generation), not a rebuild.
    let settled = run(&["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"]);
    assert_eq!(settled["parity"]["status"], "healthy", "{settled}");
    assert_eq!(settled["parity"]["canonical_messages"], 2, "{settled}");
    assert_eq!(settled["parity"]["indexed_messages"], 2, "{settled}");
    assert_eq!(
        settled["planned_action"], "verify_and_record_generation",
        "{settled}"
    );
    tracker.end(
        "repair",
        Some("--yes rebuilds the derived shadow; the archive opens normally"),
        phase,
    );

    let phase = tracker.start(
        "search",
        Some("the repaired archive indexes and both messages search again"),
    );
    let indexed = run(&["index", "--full", "--json", "--no-progress-events"]);
    assert_eq!(indexed["success"], true, "{indexed}");
    // The conversation's title carries the first needle, so that query also
    // matches the second message; each message must come back by its text.
    for (needle, text) in [
        ("legacyshadowneedle", "legacyshadowneedle how do I rebuild"),
        (
            "canonicalreplyneedle",
            "canonicalreplyneedle run the repair",
        ),
    ] {
        let found = run(&["search", needle, "--mode", "lexical", "--json"]);
        let hits = found["hits"].as_array().cloned().unwrap_or_default();
        assert!(
            hits.iter().any(|hit| hit["content"] == text),
            "{needle}: {found}"
        );
    }
    tracker.end(
        "search",
        Some("the repaired archive indexes and both messages search again"),
        phase,
    );
    tracker.complete();
}

/// 2l1b0.58: every (code, kind) doctor returns is advertised by
/// `--emit-capabilities`, and robot-docs doctor documents no other code.
/// Before the fix the table advertised 5 as `concurrency-lost` while doctor
/// exits 5 with kind `doctor`, and it advertised 1, 6 and 73, which nothing
/// returns; robot-docs said findings exit 1.
#[test]
fn doctor_exit_codes_match_the_advertised_contract() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let data_dir_arg = data_dir.to_str().expect("utf8");
    let run = |step: &str, args: &[&str]| {
        let started = std::time::Instant::now();
        let output = cass_cmd(test_home)
            .args(args)
            .output()
            .expect("run cass doctor");
        eprintln!(
            "{}",
            json!({
                "test": "doctor_exit_codes_match_the_advertised_contract",
                "step": step,
                "command": args,
                "exit": output.status.code(),
                "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
        );
        output
    };

    let capabilities = run(
        "emit-capabilities",
        &["doctor", "--emit-capabilities", "--json"],
    );
    assert!(capabilities.status.success(), "emit-capabilities failed");
    let envelope: Value =
        serde_json::from_slice(&capabilities.stdout).expect("emit-capabilities json");
    let advertised: Vec<(i64, String)> = envelope["exit_codes"]
        .as_array()
        .expect("exit_codes array")
        .iter()
        .map(|entry| {
            (
                entry["code"].as_i64().expect("exit code"),
                entry["kind"].as_str().expect("exit kind").to_string(),
            )
        })
        .collect();
    let assert_advertised = |code: i64, kind: &str| {
        assert!(
            advertised.iter().any(|(c, k)| *c == code && k == kind),
            "doctor returned exit {code} kind {kind}, which --emit-capabilities does not advertise: {advertised:?}"
        );
    };

    // Findings without a failed check exit 0 and are named in the payload.
    let empty = run(
        "check empty data dir",
        &["doctor", "--json", "--data-dir", data_dir_arg],
    );
    assert_eq!(empty.status.code(), Some(0), "empty data dir");
    let payload: Value = serde_json::from_slice(&empty.stdout).expect("doctor json");
    assert_eq!(
        payload["operation_outcome"]["exit_code_kind"], "health-failure",
        "an empty data dir has findings: {payload:#}"
    );
    assert_advertised(0, "success");

    // Error envelopes: a malformed run id is usage, nothing to undo is not-found.
    for (step, run_id, code) in [
        ("undo malformed id", "not-a-run-id", 2),
        ("undo with no runs", "latest", 13),
    ] {
        let output = run(
            step,
            &[
                "doctor",
                "--undo",
                run_id,
                "--json",
                "--data-dir",
                data_dir_arg,
            ],
        );
        assert_eq!(output.status.code(), Some(code), "{step}");
        let error = doctor_error_json(&output.stderr);
        assert_eq!(
            test_error_code(&error),
            Some(i64::from(code)),
            "{step}: {error:#}"
        );
        assert_advertised(
            i64::from(code),
            test_error_kind(&error).expect("error kind"),
        );
    }

    // A failed check exits 5; the full report stays on stdout.
    fs::write(
        data_dir.join("agent_search.db"),
        b"not a sqlite database\n".repeat(8),
    )
    .expect("write garbage canonical db");
    let failed = run(
        "check garbage db",
        &["doctor", "--json", "--data-dir", data_dir_arg],
    );
    assert_eq!(failed.status.code(), Some(5), "garbage canonical db");
    let payload: Value = serde_json::from_slice(&failed.stdout).expect("doctor json on failure");
    assert!(
        payload["failures"]
            .as_u64()
            .is_some_and(|failures| failures > 0),
        "exit 5 must come with failed checks: {payload:#}"
    );
    assert_advertised(5, "doctor");

    // A repair blocked by an active operation lock exits 7 (`index-busy`); the
    // full report stays on stdout with `operation_outcome.exit_code_kind = "lock-busy"`.
    let lock_dir = data_dir.join("doctor").join("locks");
    fs::create_dir_all(&lock_dir).expect("create doctor lock dir");
    let lock_path = lock_dir.join("doctor-repair.lock");
    let mut lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open doctor lock");
    lock_file
        .try_lock_exclusive()
        .expect("hold doctor mutation lock");
    writeln!(
        lock_file,
        "schema_version=1\npid={}\nstarted_at_ms=1733001111000\nupdated_at_ms=1733001112000\ndb_path={}\nmode=safe_auto_run\ncommand=cass doctor --fix",
        std::process::id(),
        data_dir.join("agent_search.db").display()
    )
    .expect("write lock metadata");
    lock_file.flush().expect("flush lock");
    let locked = run(
        "fix blocked by held doctor lock",
        &["doctor", "--json", "--fix", "--data-dir", data_dir_arg],
    );
    assert_eq!(
        locked.status.code(),
        Some(7),
        "repair blocked by active lock"
    );
    let locked_payload: Value =
        serde_json::from_slice(&locked.stdout).expect("doctor json on lock-busy");
    assert_eq!(
        locked_payload["operation_outcome"]["kind"], "repair-blocked",
        "exit 7 must report repair-blocked: {locked_payload:#}"
    );
    assert_eq!(
        locked_payload["operation_outcome"]["exit_code_kind"], "lock-busy",
        "exit 7 must report lock-busy exit_code_kind: {locked_payload:#}"
    );
    assert_advertised(7, "index-busy");

    // robot-docs doctor documents only advertised codes.
    let docs = run("robot-docs doctor", &["robot-docs", "doctor"]);
    assert!(docs.status.success(), "robot-docs doctor failed");
    let docs = String::from_utf8(docs.stdout).expect("utf8 robot-docs");
    let documented: Vec<i64> = docs
        .lines()
        .skip_while(|line| line.trim() != "Exit codes:")
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .filter_map(|line| {
            let rest = line.strip_prefix("  ")?;
            rest.starts_with(|c: char| c.is_ascii_digit())
                .then(|| rest.split_whitespace().next()?.parse().ok())?
        })
        .collect();
    assert!(
        !documented.is_empty(),
        "robot-docs doctor has no exit codes"
    );
    for code in documented {
        assert!(
            advertised.iter().any(|(c, _)| *c == code),
            "robot-docs doctor documents exit {code}, which --emit-capabilities does not advertise"
        );
    }
}

#[test]
fn doctor_fix_force_rebuild_refuses_archive_risk_rebuild_without_plan_fingerprint() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let db_path = data_dir.join("agent_search.db");
    corrupt_unused_secondary_index_entry(&db_path);
    let db_bytes_before = fs::read(&db_path).expect("read corrupt db before doctor --fix");

    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--fix",
            "--force-rebuild",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --fix --force-rebuild --json against corrupt archive");
    assert!(
        !out.status.success(),
        "safe auto-run must fail closed for archive-risk repair: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        fs::read(&db_path).expect("read corrupt db after doctor --fix"),
        db_bytes_before,
        "legacy safe auto-run must preserve the exact corrupt archive bytes for later forensic recovery"
    );
    let moved_corrupt_bundle: Vec<_> = fs::read_dir(&data_dir)
        .expect("read data dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt."))
        .map(|entry| entry.path())
        .collect();
    assert!(
        moved_corrupt_bundle.is_empty(),
        "safe auto-run must not move SQLite DB/WAL/SHM bundles into ad-hoc corrupt backups: {moved_corrupt_bundle:#?}"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert_eq!(
        payload["doctor_command"]["realized_subcommand"].as_str(),
        Some("safe-auto-run")
    );
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("safe-auto-fix")
    );
    assert_eq!(
        payload["doctor_command"]["legacy_alias"].as_bool(),
        Some(true)
    );
    assert_eq!(
        payload["doctor_command"]["force_rebuild"].as_bool(),
        Some(true)
    );
    let safe_auto = &payload["safe_auto_eligibility"];
    assert_eq!(safe_auto["enabled"].as_bool(), Some(true));
    assert_eq!(
        safe_auto["next_exact_command"].as_str(),
        Some("cass doctor repair --dry-run --json")
    );
    assert!(
        safe_auto["manual_approval_required"]
            .as_array()
            .expect("manual approval actions")
            .iter()
            .any(|action| action.as_str() == Some("archive_rebuild_from_sources")),
        "safe auto-run must classify archive rebuild as manual/fingerprint-only: {safe_auto:#}"
    );
    assert!(
        safe_auto["why_manual_approval_required"]
            .as_array()
            .expect("manual approval reasons")
            .iter()
            .any(|reason| {
                reason
                    .as_str()
                    .unwrap_or_default()
                    .contains("will not replace, move, restore, or rebuild archive evidence")
            }),
        "safe auto-run should explain the first-principles archive safety rule: {safe_auto:#}"
    );
    let safe_auto_check = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("safe_auto_archive_rebuild"))
        .expect("safe auto archive rebuild check");
    assert_eq!(safe_auto_check["status"].as_str(), Some("fail"));
    assert_eq!(
        safe_auto_check["anomaly_class"].as_str(),
        Some("degraded-archive-risk")
    );
    assert!(
        payload["auto_fix_actions"]
            .as_array()
            .expect("auto fix actions")
            .iter()
            .all(|action| {
                !action
                    .as_str()
                    .unwrap_or_default()
                    .contains("Backed up corrupted database bundle")
            }),
        "legacy safe auto-run must not report or perform archive bundle backup/move: {payload:#}"
    );
}

#[test]
fn doctor_fix_auto_runs_derived_lexical_rebuild_from_readable_archive() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    // RCH may place TMPDIR beneath the checkout. Establish a fixture-local
    // repository boundary so the parent repository's ignore rules cannot add
    // an unrelated config-exclusion approval requirement to this scenario.
    fs::create_dir_all(test_home.join(".git")).expect("create repo boundary");
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let source_path = test_home.join(".codex/sessions/project/derived-only.jsonl");
    fs::create_dir_all(source_path.parent().expect("source parent")).expect("source dir");
    fs::write(
        &source_path,
        b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"derived rebuild fixture\"}\n",
    )
    .expect("write source fixture");
    let db_path = data_dir.join("agent_search.db");
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open db");
    let agent_id = ensure_codex_agent(&conn);
    let source_path_text = source_path.to_string_lossy().into_owned();
    conn.execute_compat(
        "INSERT INTO conversations (id, agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (501, ?1, 'local', 'derived-only', 'derived only', ?2, 1700000000000)",
        coding_agent_search::franken_sync::params![agent_id, source_path_text.as_str()],
    )
    .expect("insert conversation");
    conn.execute_compat(
        "INSERT INTO messages (conversation_id, idx, role, content)
         VALUES (501, 0, 'user', 'derived rebuild fixture')",
        coding_agent_search::franken_sync::params![],
    )
    .expect("insert message");
    drop(conn);

    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --fix --json for derived-only rebuild");
    assert!(
        out.status.success(),
        "derived-only safe auto-run should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert_eq!(payload["healthy"].as_bool(), Some(true));
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(true));
    assert!(
        payload["auto_fix_actions"]
            .as_array()
            .expect("auto fix actions")
            .iter()
            .any(|action| {
                action
                    .as_str()
                    .unwrap_or_default()
                    .contains("Rebuilt search index from database")
            }),
        "safe auto-run should rebuild only the derived lexical index from readable archive rows: {payload:#}"
    );
    let safe_auto = &payload["safe_auto_eligibility"];
    assert_eq!(safe_auto["enabled"].as_bool(), Some(true));
    assert!(
        safe_auto["evaluated_findings"]
            .as_array()
            .expect("safe-auto findings")
            .iter()
            .any(|finding| {
                finding["action"].as_str() == Some("rebuild_derived_lexical_index_from_archive_db")
                    && finding["decision"].as_str() == Some("applied")
            }),
        "safe auto-run should classify derived lexical rebuild as applied, not archive-risk: {safe_auto:#}"
    );
    assert!(
        safe_auto["manual_approval_required"]
            .as_array()
            .expect("manual approval actions")
            .is_empty(),
        "derived-only rebuild from a readable archive should not require plan fingerprint approval: {safe_auto:#}"
    );
    assert_eq!(
        fs::read(&source_path).expect("source fixture bytes"),
        b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"derived rebuild fixture\"}\n",
        "doctor --fix must not rewrite provider source session logs"
    );
}

fn make_file_mtime_older_than(path: &Path, age: Duration) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file for mtime update");
    let modified = std::time::SystemTime::now()
        .checked_sub(age)
        .expect("mtime before now");
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .expect("set file mtime");
}

fn write_repair_failure_marker_fixture(
    data_dir: &Path,
    repair_class: &str,
    operation_id: &str,
    failed_at_ms: i64,
) -> std::path::PathBuf {
    let marker_dir = data_dir
        .join("doctor")
        .join("failure-markers")
        .join(repair_class);
    fs::create_dir_all(&marker_dir).expect("create repair failure marker dir");
    let marker_path = marker_dir.join(format!("{failed_at_ms}-{operation_id}.json"));
    fs::write(
        &marker_path,
        serde_json::to_vec_pretty(&json!({
            "marker_kind": "cass_doctor_repair_failure_marker_v1",
            "schema_version": 1,
            "repair_class": repair_class,
            "operation_id": operation_id,
            "command_line_mode": "cass doctor --json --fix",
            "plan_fingerprint": format!("plan-{operation_id}"),
            "affected_artifacts": [
                {
                    "artifact_kind": "doctor_affected_asset",
                    "asset_class": "derived_lexical_index",
                    "path": data_dir.join("index").display().to_string(),
                    "redacted_path": "[cass-data]/index"
                }
            ],
            "selected_authorities": ["doctor_check_report_v1"],
            "rejected_authorities": [],
            "preflight_checks": ["database:pass", "index:pass"],
            "applied_actions": [],
            "verification_checks": ["rebuild:fail"],
            "failed_checks": ["rebuild:repair-previously-failed"],
            "forensic_bundle_path": "[cass-data]/doctor/forensics/failed-test",
            "candidate_path": "[cass-data]/doctor/tmp/candidate-test",
            "started_at_ms": failed_at_ms - 10,
            "failed_at_ms": failed_at_ms,
            "cass_version": env!("CARGO_PKG_VERSION"),
            "platform": "test/test",
            "user_data_modified": false,
            "operation_outcome_kind": "verification-failed"
        }))
        .expect("serialize marker"),
    )
    .expect("write repair failure marker");
    marker_path
}

fn write_quarantined_manifest(generation_dir: &Path) {
    fs::create_dir_all(generation_dir).expect("create generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": "gen-quarantined",
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 9,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-a",
                "shard_ordinal": 0,
                "state": "quarantined",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 9,
                "message_count": 9,
                "artifact_bytes": 512,
                "stable_hash": "stable-hash-a",
                "reclaimable": false,
                "pinned": false,
                "recovery_reason": null,
                "quarantine_reason": "validation_failed"
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "failed",
            "publish_state": "quarantined",
            "failure_history": []
        }))
        .expect("serialize manifest"),
    )
    .expect("write manifest");
}

fn write_quarantined_reclaimable_shard_manifest(generation_dir: &Path) {
    fs::create_dir_all(generation_dir).expect("create generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": "gen-quarantined-reclaimable",
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 9,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-abandoned",
                "shard_ordinal": 0,
                "state": "abandoned",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 9,
                "message_count": 9,
                "artifact_bytes": 512,
                "stable_hash": "stable-hash-abandoned",
                "reclaimable": true,
                "pinned": false,
                "recovery_reason": "validation abandoned before publish",
                "quarantine_reason": null
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "failed",
            "publish_state": "quarantined",
            "failure_history": []
        }))
        .expect("serialize manifest"),
    )
    .expect("write manifest");
}

fn write_superseded_reclaimable_manifest(generation_dir: &Path, generation_id: &str) {
    fs::create_dir_all(generation_dir).expect("create superseded generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": generation_id,
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 9,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-old",
                "shard_ordinal": 0,
                "state": "published",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 9,
                "message_count": 9,
                "artifact_bytes": 128,
                "stable_hash": "stable-hash-old",
                "reclaimable": true,
                "pinned": false,
                "recovery_reason": null,
                "quarantine_reason": null
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "validated",
            "publish_state": "superseded",
            "failure_history": []
        }))
        .expect("serialize superseded manifest"),
    )
    .expect("write superseded manifest");
}

fn write_failed_reclaimable_manifest(generation_dir: &Path, generation_id: &str) {
    fs::create_dir_all(generation_dir).expect("create failed generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 3,
            "generation_id": generation_id,
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 0,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-failed",
                "shard_ordinal": 0,
                "state": "abandoned",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 0,
                "message_count": 0,
                "artifact_bytes": 192,
                "stable_hash": null,
                "reclaimable": true,
                "pinned": false,
                "recovery_reason": "failed generation can be rebuilt from canonical SQLite",
                "quarantine_reason": null
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "failed",
            "publish_state": "staged",
            "failure_history": [{
                "attempt_id": "attempt-1",
                "at_ms": 1_733_000_000_300_i64,
                "phase": "validate",
                "message": "open probe failed before publish"
            }]
        }))
        .expect("serialize failed manifest"),
    )
    .expect("write failed manifest");
}

fn write_superseded_partly_pinned_manifest(generation_dir: &Path, generation_id: &str) {
    fs::create_dir_all(generation_dir).expect("create partly pinned generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": generation_id,
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 4,
            "message_count": 12,
            "indexed_doc_count": 12,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [
                {
                    "shard_id": "shard-old",
                    "shard_ordinal": 0,
                    "state": "published",
                    "updated_at_ms": 1_733_000_000_222_i64,
                    "indexed_doc_count": 6,
                    "message_count": 6,
                    "artifact_bytes": 128,
                    "stable_hash": "stable-hash-old",
                    "reclaimable": true,
                    "pinned": false,
                    "recovery_reason": null,
                    "quarantine_reason": null
                },
                {
                    "shard_id": "shard-pinned",
                    "shard_ordinal": 1,
                    "state": "published",
                    "updated_at_ms": 1_733_000_000_223_i64,
                    "indexed_doc_count": 6,
                    "message_count": 6,
                    "artifact_bytes": 256,
                    "stable_hash": "stable-hash-pinned",
                    "reclaimable": true,
                    "pinned": true,
                    "recovery_reason": null,
                    "quarantine_reason": null
                }
            ],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "validated",
            "publish_state": "superseded",
            "failure_history": []
        }))
        .expect("serialize partly pinned manifest"),
    )
    .expect("write partly pinned manifest");
}

fn write_active_manifest(generation_dir: &Path, generation_id: &str) {
    fs::create_dir_all(generation_dir).expect("create active generation dir");
    fs::write(
        generation_dir.join("lexical-generation-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "manifest_version": 1,
            "generation_id": generation_id,
            "attempt_id": "attempt-1",
            "created_at_ms": 1_733_000_000_000_i64,
            "updated_at_ms": 1_733_000_000_321_i64,
            "source_db_fingerprint": "fp-test",
            "conversation_count": 3,
            "message_count": 9,
            "indexed_doc_count": 0,
            "equivalence_manifest_fingerprint": null,
            "shard_plan": null,
            "build_budget": null,
            "shards": [{
                "shard_id": "shard-active",
                "shard_ordinal": 0,
                "state": "building",
                "updated_at_ms": 1_733_000_000_222_i64,
                "indexed_doc_count": 0,
                "message_count": 0,
                "artifact_bytes": 128,
                "stable_hash": null,
                "reclaimable": true,
                "pinned": false,
                "recovery_reason": null,
                "quarantine_reason": null
            }],
            "merge_debt": {
                "state": "none",
                "updated_at_ms": null,
                "pending_shard_count": 0,
                "pending_artifact_bytes": 0,
                "reason": null,
                "controller_reason": null
            },
            "build_state": "building",
            "publish_state": "staged",
            "failure_history": []
        }))
        .expect("serialize active manifest"),
    )
    .expect("write active manifest");
}

#[test]
fn doctor_json_surfaces_quarantine_gc_eligibility() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let backups_dir = data_dir.join("backups");
    fs::create_dir_all(&backups_dir).expect("create backups dir");

    let failed_seed_root =
        backups_dir.join("agent_search.db.20260423T120000.12345.deadbeef.failed-baseline-seed.bak");
    fs::write(&failed_seed_root, b"seed-backup").expect("write failed seed bundle");
    fs::write(
        failed_seed_root.with_file_name(format!(
            "{}-wal",
            failed_seed_root
                .file_name()
                .and_then(|name| name.to_str())
                .expect("file name")
        )),
        b"seed-wal",
    )
    .expect("write failed seed wal");

    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"retained-live-segment-old")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"retained-live-segment-new")
        .expect("write newer retained publish backup");

    let generation_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined");
    write_quarantined_manifest(&generation_dir);
    fs::write(
        generation_dir.join("segment-a"),
        b"quarantined-generation-bytes",
    )
    .expect("write quarantined generation artifact");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run cass doctor --json");
    assert!(
        out.status.success(),
        "cass doctor --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let taxonomy = payload["asset_taxonomy"]
        .as_array()
        .expect("doctor exposes asset taxonomy");
    assert!(
        taxonomy.iter().any(|entry| {
            entry["asset_class"].as_str() == Some("source_session_log")
                && entry["precious"].as_bool() == Some(true)
                && entry["auto_delete_allowed"].as_bool() == Some(false)
                && entry["safe_to_gc_allowed"].as_bool() == Some(false)
        }),
        "source logs must be classified as precious non-delete evidence"
    );
    assert!(
        taxonomy.iter().any(|entry| {
            entry["asset_class"].as_str() == Some("support_bundle")
                && entry["allowed_operations"]
                    .as_array()
                    .expect("support allowed operations")
                    .iter()
                    .any(|operation| operation.as_str() == Some("redact"))
                && !entry["allowed_operations"]
                    .as_array()
                    .expect("support allowed operations")
                    .iter()
                    .any(|operation| operation.as_str() == Some("prune_reclaim"))
        }),
        "support bundles must allow redaction without becoming cleanup candidates"
    );
    assert!(
        taxonomy.iter().any(|entry| {
            entry["asset_class"].as_str() == Some("reclaimable_derived_cache")
                && entry["safety_classification"].as_str() == Some("derived_reclaimable")
                && entry["safe_to_gc_allowed"].as_bool() == Some(true)
        }),
        "doctor should expose the explicit derived-only reclaimable class"
    );
    let repair_contract = &payload["repair_contract"];
    assert_eq!(repair_contract["default_mode"].as_str(), Some("check"));
    assert_eq!(
        repair_contract["default_non_destructive"].as_bool(),
        Some(true)
    );
    assert_eq!(repair_contract["fail_closed"].as_bool(), Some(true));
    let operation_outcome = &payload["operation_outcome"];
    assert_eq!(
        operation_outcome["kind"].as_str(),
        Some("ok-read-only-diagnosed")
    );
    assert_eq!(
        operation_outcome["exit_code_kind"].as_str(),
        Some("health-failure")
    );
    assert!(
        operation_outcome["action_not_taken"]
            .as_str()
            .unwrap_or_default()
            .contains("--fix"),
        "read-only doctor outcome should explain that repair was not attempted"
    );
    let event_log = &payload["event_log"];
    assert_eq!(
        event_log["status"].as_str(),
        Some("embedded_operation_events")
    );
    assert!(
        event_log["event_count"].as_u64().unwrap_or(0) >= 3,
        "read-only doctor should emit start/check/finish events: {event_log:#}"
    );
    let events = event_log["events"].as_array().expect("doctor events");
    assert_eq!(events[0]["phase"].as_str(), Some("operation_started"));
    assert!(
        events
            .iter()
            .any(|event| event["phase"].as_str() == Some("check_warn")),
        "read-only doctor should make warning checks branchable in the event log: {events:#?}"
    );
    assert_eq!(
        event_log["hash_chain_tip"].as_str(),
        events.last().and_then(|event| event["event_id"].as_str())
    );
    let plan_receipt_schema = &repair_contract["plan_receipt_schema"];
    assert_eq!(plan_receipt_schema["plan_schema_version"].as_u64(), Some(1));
    assert!(
        plan_receipt_schema["plan_fingerprint_includes"]
            .as_array()
            .expect("plan fingerprint includes")
            .iter()
            .any(|field| field.as_str() == Some("artifact_manifest")),
        "doctor should publish what the approval fingerprint covers"
    );
    assert!(
        plan_receipt_schema["receipt_required_fields"]
            .as_array()
            .expect("receipt required fields")
            .iter()
            .any(|field| field.as_str() == Some("plan_fingerprint")),
        "doctor should publish the stable receipt field contract"
    );
    let verification_contract = &repair_contract["verification_contract"];
    assert_eq!(verification_contract["schema_version"].as_u64(), Some(1));
    assert!(
        verification_contract["required_step_log_fields"]
            .as_array()
            .expect("required step log fields")
            .iter()
            .any(|field| field.as_str() == Some("parsed_json_path")),
        "doctor verification contract should require parsed JSON logs"
    );
    let matrix = verification_contract["matrix"]
        .as_array()
        .expect("verification matrix");
    for scenario_id in [
        "no_delete_default_check",
        "upstream_pruned_archive_survives",
        "corrupt_db_repair_plan",
        "stale_lock_and_active_rebuild",
        "restore_rehearsal_then_apply",
        "derived_cleanup_fingerprint_apply",
        "semantic_fallback_no_archive_damage",
        "multi_machine_source_sync_coverage",
    ] {
        assert!(
            matrix
                .iter()
                .any(|entry| entry["scenario_id"].as_str() == Some(scenario_id)),
            "doctor verification matrix missing {scenario_id}"
        );
    }
    let mode_policies = repair_contract["mode_policies"]
        .as_array()
        .expect("doctor repair mode policy table");
    let operation_outcome_kinds = repair_contract["operation_outcome_kinds"]
        .as_array()
        .expect("doctor operation outcome kind list");
    for kind in [
        "ok-no-action-needed",
        "ok-read-only-diagnosed",
        "fixed",
        "partially-fixed",
        "repair-blocked",
        "repair-refused",
        "repair-incomplete",
        "verification-failed",
        "cleanup-dry-run-only",
        "cleanup-refused",
        "auto-run-skipped",
        "support-bundle-only",
        "baseline-diff-only",
        "requires-manual-review",
    ] {
        assert!(
            operation_outcome_kinds
                .iter()
                .any(|entry| entry.as_str() == Some(kind)),
            "doctor operation outcome kind list missing {kind}"
        );
    }
    let operation_contract = repair_contract["operation_outcome_contract"]
        .as_array()
        .expect("doctor operation outcome contract");
    assert!(
        operation_contract.iter().any(|entry| {
            entry["kind"].as_str() == Some("cleanup-refused")
                && entry["action_not_taken"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("no cleanup target")
                && entry["exit_code_kind"].as_str() == Some("repair-failure")
        }),
        "cleanup-refused outcome must be branchable without prose parsing"
    );
    assert!(
        operation_contract.iter().any(|entry| {
            entry["kind"].as_str() == Some("repair-refused")
                && entry["requires_override"].as_bool() == Some(true)
                && entry["data_loss_risk"].as_str() == Some("high")
        }),
        "repair-refused outcome should fail closed and advertise high risk"
    );
    assert!(
        mode_policies.iter().any(|policy| {
            policy["mode"].as_str() == Some("cleanup_apply")
                && policy["mutates"].as_bool() == Some(true)
                && policy["approval_requirement"].as_str() == Some("approval_fingerprint")
                && policy["allowed_mutation_asset_classes"]
                    .as_array()
                    .expect("cleanup_apply allowed classes")
                    .iter()
                    .any(|class| class.as_str() == Some("reclaimable_derived_cache"))
        }),
        "cleanup_apply mode must be fingerprint-gated and derived-only"
    );
    assert!(
        mode_policies.iter().any(|policy| {
            policy["mode"].as_str() == Some("emergency_force")
                && policy["mutates"].as_bool() == Some(false)
                && policy["approval_requirement"].as_str() == Some("refused")
        }),
        "emergency_force mode must be an explicit fail-closed refusal"
    );
    let quarantine = &payload["quarantine"];

    assert_eq!(
        quarantine["summary"]["gc_eligible_asset_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        quarantine["summary"]["inspection_required_asset_count"].as_u64(),
        Some(3)
    );
    assert_eq!(
        quarantine["summary"]["retained_publish_backup_retention_limit"].as_u64(),
        Some(1)
    );
    assert_eq!(
        quarantine["summary"]["cleanup_dry_run_generation_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        quarantine["summary"]["cleanup_dry_run_inspection_required_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        quarantine["summary"]["cleanup_apply_allowed"].as_bool(),
        Some(false)
    );

    let retained = quarantine["retained_publish_backups"]
        .as_array()
        .expect("retained publish backups array");
    assert!(
        retained.iter().any(|entry| {
            entry["path"]
                .as_str()
                .unwrap_or_default()
                .contains("prior-live-older")
                && entry["asset_class"].as_str() == Some("retained_publish_backup")
                && entry["safety_classification"].as_str() == Some("derived_reclaimable")
                && entry["auto_delete_allowed"].as_bool() == Some(true)
                && entry["safe_to_gc"].as_bool() == Some(true)
        }),
        "older retained publish backup should be GC-eligible in doctor JSON"
    );
    assert!(
        retained.iter().any(|entry| {
            entry["path"]
                .as_str()
                .unwrap_or_default()
                .contains("prior-live-newer")
                && entry["asset_class"].as_str() == Some("retained_publish_backup")
                && entry["safe_to_gc"].as_bool() == Some(false)
        }),
        "newest retained publish backup should remain protected in doctor JSON"
    );

    let generations = quarantine["lexical_generations"]
        .as_array()
        .expect("lexical generations array");
    assert_eq!(generations.len(), 1, "expected one quarantined generation");
    assert_eq!(generations[0]["generation_id"], "gen-quarantined");
    assert_eq!(
        generations[0]["asset_class"].as_str(),
        Some("quarantined_lexical_generation")
    );
    assert_eq!(
        generations[0]["safety_classification"].as_str(),
        Some("diagnostic_evidence")
    );
    assert_eq!(generations[0]["safe_to_gc_allowed"].as_bool(), Some(false));
    assert_eq!(generations[0]["safe_to_gc"].as_bool(), Some(false));
    assert_eq!(generations[0]["reclaimable_bytes"].as_u64(), Some(0));
    assert!(
        generations[0]["gc_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("cleanup dry-run"),
        "doctor JSON should expose why quarantined lexical generations are held"
    );
    let inspection_artifacts = quarantine["quarantined_artifacts"]
        .as_array()
        .expect("flattened quarantined artifacts array");
    assert!(
        inspection_artifacts.iter().any(|entry| {
            entry["artifact_kind"].as_str() == Some("lexical_shard")
                && entry["generation_id"].as_str() == Some("gen-quarantined")
                && entry["shard_id"].as_str() == Some("shard-a")
                && entry["asset_class"].as_str() == Some("quarantined_lexical_shard")
                && entry["safety_classification"].as_str() == Some("diagnostic_evidence")
                && entry["gc_reason"].as_str() == Some("validation_failed")
        }),
        "doctor JSON should expose each quarantined shard with a gc reason"
    );

    let dry_run = &quarantine["lexical_cleanup_dry_run"];
    assert_eq!(dry_run["dry_run"].as_bool(), Some(true));
    assert_eq!(
        dry_run["inventories"][0]["disposition"].as_str(),
        Some("quarantined_retained")
    );
    let apply_gate = &quarantine["lexical_cleanup_apply_gate"];
    assert_eq!(apply_gate["apply_allowed"].as_bool(), Some(false));
    assert_eq!(
        apply_gate["inspection_required_generation_ids"][0].as_str(),
        Some("gen-quarantined")
    );
}

#[test]
fn doctor_human_output_surfaces_operation_outcome() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");

    let out = cass_cmd(test_home.path())
        .args([
            "--color=never",
            "--wrap",
            "72",
            "doctor",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor");
    assert!(
        out.status.success(),
        "cass doctor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("\u{1b}["),
        "doctor --color=never should suppress ANSI escapes:\n{stdout}"
    );
    assert!(
        stdout.contains("Risk and next actions:"),
        "human doctor output should include a risk/next-action block:\n{stdout}"
    );
    assert!(
        stdout.contains("archive_risk=unknown; derived_index_risk=unknown"),
        "not-initialized human output should distinguish archive and derived risk:\n{stdout}"
    );
    assert!(
        stdout.contains("Safety: doctor will not delete source session logs, raw mirrors,")
            && stdout.contains("archive DBs, SQLite sidecars, backups, receipts, configs,")
            && stdout.contains("source evidence automatically."),
        "human doctor output should wrap the no-delete safety contract under --wrap:\n{stdout}"
    );
    assert!(
        stdout.contains("Sole-copy warning: none identified by the current coverage ledger."),
        "human doctor output should state sole-copy coverage status explicitly:\n{stdout}"
    );
    assert!(
        stdout.contains("Next safe command: cass index --full"),
        "human doctor output should align the next command with robot recommended_action:\n{stdout}"
    );
    assert!(
        stdout.contains("Operation outcome:"),
        "human doctor output should include an outcome block:\n{stdout}"
    );
    assert!(
        stdout.contains("ok-read-only-diagnosed"),
        "human doctor output should expose the stable outcome kind:\n{stdout}"
    );
    assert!(
        stdout.contains("action_not_taken:"),
        "human doctor output should explain what doctor refused or skipped:\n{stdout}"
    );
    assert!(
        stdout.contains("next_command: cass index --full"),
        "human doctor output should expose the next branch command:\n{stdout}"
    );
}

#[test]
fn doctor_rejects_repeated_repair_override_without_fix_before_executor() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--allow-repeated-repair",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json with invalid override");
    assert!(
        !out.status.success(),
        "doctor should reject repeated-repair override unless --fix is present"
    );

    let payload = doctor_error_json(&out.stderr);
    assert_eq!(payload["error"]["code"].as_i64(), Some(2));
    assert_eq!(payload["error"]["kind"].as_str(), Some("usage"));
    assert!(
        payload["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("--allow-repeated-repair")),
        "usage error should name the invalid flag combination: {payload:#}"
    );
    assert!(
        !data_dir.exists(),
        "typed doctor dispatch should fail before creating or mutating the data dir"
    );
}

#[test]
fn doctor_check_json_reports_read_only_truth_surface_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "check",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor check --json");
    assert!(
        out.status.success(),
        "cass doctor check --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "doctor check must not create, move, rewrite, truncate, chmod, or touch cass data files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(payload["doctor_command"]["surface"].as_str(), Some("check"));
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("read-only-check")
    );
    assert_eq!(payload["doctor_command"]["read_only"].as_bool(), Some(true));
    assert_eq!(
        payload["doctor_command"]["mutation_allowed"].as_bool(),
        Some(false)
    );
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(false));
    assert_eq!(payload["issues_fixed"].as_u64(), Some(0));
    assert!(payload.get("cleanup_apply").is_none());
    assert!(payload.get("fs_mutation_receipts").is_none());
    assert!(
        payload
            .pointer("/quarantine/lexical_cleanup_dry_run")
            .is_none_or(Value::is_null),
        "doctor check must not compute cleanup dry-run plans: {payload:#}"
    );
    assert!(
        payload
            .pointer("/quarantine/lexical_cleanup_apply_gate")
            .is_none_or(Value::is_null),
        "doctor check must not compute cleanup apply gates: {payload:#}"
    );
    for pointer in [
        "/recommended_action",
        "/risk_level",
        "/initialized",
        "/coverage_summary",
        "/fallback_mode",
        "/active_repair",
        "/lexical",
        "/semantic",
        "/derived_semantic_assets",
        "/storage_pressure",
        "/storage_pressure/full_rebuild_readiness/status",
        "/storage_pressure/full_rebuild_readiness/required_bytes",
        "/storage_pressure/full_rebuild_readiness/available_bytes",
        "/storage_pressure/full_rebuild_readiness/formula",
        "/check_scope/skipped_expensive_collectors",
        "/checks",
    ] {
        assert!(
            payload.pointer(pointer).is_some(),
            "doctor check JSON missing {pointer}: {payload:#}"
        );
    }
    // GH#442: doctor answers the predicate `index --full` refuses on, with
    // the same numbers the indexer's preflight names, in JSON and as a
    // check line.
    let readiness = &payload["storage_pressure"]["full_rebuild_readiness"];
    assert!(
        matches!(
            readiness["status"].as_str(),
            Some("ready" | "blocked" | "unknown")
        ),
        "unexpected full_rebuild_readiness status: {readiness:#}"
    );
    assert!(
        readiness["required_bytes"]
            .as_u64()
            .is_some_and(|required| required >= 512 * 1024 * 1024),
        "full rebuild requirement must honour the 512 MiB floor: {readiness:#}"
    );
    assert!(
        payload["checks"]
            .as_array()
            .is_some_and(|checks| checks.iter().any(|check| {
                check["name"].as_str() == Some("full_rebuild_readiness")
                    && check["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("Full rebuild"))
            })),
        "doctor check must report full-rebuild readiness as a check line: {payload:#}"
    );
    assert!(
        payload["check_scope"]["skipped_expensive_collectors"]
            .as_array()
            .is_some_and(|collectors| collectors.iter().any(|collector| {
                collector["name"].as_str() == Some("network_source_sync")
                    && collector["status"].as_str() == Some("not_checked")
            })),
        "doctor check must report expensive facts as not_checked instead of guessing: {payload:#}"
    );
    assert_eq!(
        payload["derived_semantic_assets"]["fallback_mode"].as_str(),
        payload["fallback_mode"].as_str(),
        "top-level fallback mode and semantic derivative report should stay in sync"
    );
    assert_eq!(
        payload["derived_semantic_assets"]["network_allowed"].as_bool(),
        Some(false)
    );
    assert_eq!(
        payload["derived_semantic_assets"]["auto_download_attempted"].as_bool(),
        Some(false)
    );
    assert_eq!(
        payload["derived_semantic_assets"]["blocks_archive_recovery"].as_bool(),
        Some(false)
    );
    assert!(
        payload["checks"]
            .as_array()
            .is_some_and(|checks| checks.iter().any(|check| {
                check["name"].as_str() == Some("semantic_model")
                    && check["affected_asset_class"].as_str().is_some()
                    && check["data_loss_risk"].as_str() == Some("none")
                    && check["safe_for_auto_repair"].as_bool() == Some(false)
            })),
        "semantic_model check should be structured as a non-archive derived-asset finding: {payload:#}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_owner_matches_symlink_parent_archive_without_conflating_a_decoy() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let data = home.path().join("cass-data");
    fs::create_dir(&data)?;
    let physical = home.path().join("physical");
    fs::create_dir_all(physical.join("nested"))?;
    let alias = home.path().join("alias");
    std::os::unix::fs::symlink(physical.join("nested"), &alias)?;
    let archive = physical.join("archive.db");
    let spelling = alias.join("../archive.db");
    let decoy = home.path().join("archive.db");
    let metadata = format!(
        "pid={}\nstarted_at_ms=1793670000000\ndb_path={}\nmode=index\n",
        std::process::id(),
        archive.display()
    );
    let lock_path = data.join("index-run.lock");
    let mut held = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    held.write_all(metadata.as_bytes())?;
    held.flush()?;
    held.try_lock_exclusive()?;
    let before = doctor_no_write_snapshot(home.path());

    for (requested, matches) in [(&archive, true), (&spelling, true), (&decoy, false)] {
        let output = cass_cmd(home.path())
            .args(["doctor", "--check", "--json", "--data-dir"])
            .arg(&data)
            .arg("--db")
            .arg(requested)
            .timeout(Duration::from_secs(30))
            .output()?;
        let report: Value = serde_json::from_slice(&output.stdout)?;
        let operation = &report["operation_state"];
        let owner = operation["owners"]
            .as_array()
            .and_then(|owners| {
                owners
                    .iter()
                    .find(|owner| owner["lock_kind"] == "index_run")
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "missing index owner: {report}; stderr={}",
                    String::from_utf8_lossy(&output.stderr)
                )
            })?;
        assert_eq!(
            output.status.code(),
            Some(5),
            "missing archive health failure"
        );
        assert_eq!(owner["active"], true);
        assert_eq!(
            owner["db_path_matches_requested"], matches,
            "{requested:?}: {report}"
        );
        assert_eq!(operation["active_index_maintenance"], matches);
        assert_eq!(fs::read(&lock_path)?, metadata.as_bytes());
    }
    assert_eq!(doctor_no_write_snapshot(home.path()), before);
    assert!(!archive.exists() && !decoy.exists());
    Ok(())
}

#[test]
fn legacy_doctor_json_realizes_read_only_check_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run legacy cass doctor --json");
    assert!(
        out.status.success(),
        "legacy cass doctor --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "legacy cass doctor --json must dispatch to a read-only check and not touch cass files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["doctor_command"]["surface"].as_str(),
        Some("legacy-doctor")
    );
    assert_eq!(
        payload["doctor_command"]["realized_subcommand"].as_str(),
        Some("check")
    );
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("read-only-check")
    );
    assert_eq!(
        payload["doctor_command"]["legacy_alias"].as_bool(),
        Some(true)
    );
    assert_eq!(payload["doctor_command"]["read_only"].as_bool(), Some(true));
    assert_eq!(
        payload["doctor_command"]["mutation_allowed"].as_bool(),
        Some(false)
    );
    assert_eq!(
        payload["doctor_command"]["force_rebuild"].as_bool(),
        Some(false)
    );
    assert!(
        matches!(
            payload["operation_outcome"]["kind"].as_str(),
            Some("ok-no-action-needed" | "ok-read-only-diagnosed")
        ),
        "legacy read-only doctor should expose a read-only operation outcome: {payload:#}"
    );
    assert!(
        payload.get("cleanup_apply").is_none(),
        "legacy read-only doctor must not enter cleanup apply: {payload:#}"
    );
    assert!(
        payload.get("fs_mutation_receipts").is_none(),
        "legacy read-only doctor must not emit mutation receipts: {payload:#}"
    );
}

#[test]
fn doctor_baseline_save_and_diff_are_redacted_diagnostic_snapshots() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let save_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "save",
            "known-good",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor baseline save --json");
    assert!(
        save_out.status.success(),
        "baseline save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&save_out.stdout),
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_payload: Value = serde_json::from_slice(&save_out.stdout).expect("save JSON");
    assert_eq!(save_payload["schema_version"].as_u64(), Some(2));
    assert_eq!(save_payload["surface"].as_str(), Some("baseline"));
    assert_eq!(save_payload["mode"].as_str(), Some("baseline-save"));
    assert_eq!(save_payload["status"].as_str(), Some("saved"));
    assert_eq!(save_payload["outcome_kind"].as_str(), Some("applied"));
    assert_eq!(save_payload["redaction_status"].as_str(), Some("redacted"));
    assert_eq!(
        save_payload["operation_outcome"]["kind"].as_str(),
        Some("fixed")
    );
    assert_eq!(
        save_payload["blocked_reasons"]
            .as_array()
            .expect("blocked reasons")
            .len(),
        0
    );
    assert_eq!(save_payload["baseline_id"].as_str(), Some("known-good"));
    assert_eq!(save_payload["baseline_mutated"].as_bool(), Some(true));
    assert_eq!(
        save_payload["backup_semantics"].as_str(),
        Some("not-a-backup")
    );
    let baseline_path = Path::new(
        save_payload["baseline_path"]
            .as_str()
            .expect("baseline path"),
    );
    assert!(baseline_path.exists(), "baseline file should be written");

    let baseline_bytes = fs::read(baseline_path).expect("read baseline");
    let baseline_text = String::from_utf8_lossy(&baseline_bytes);
    assert!(
        !baseline_text.contains(&test_home.path().display().to_string()),
        "saved baseline file should contain redacted paths only:\n{baseline_text}"
    );
    let baseline_doc: Value = serde_json::from_slice(&baseline_bytes).expect("baseline JSON");
    assert!(
        baseline_doc.get("baseline_path").is_none(),
        "saved baseline should not persist an unredacted baseline_path field: {baseline_doc:#}"
    );
    assert_eq!(
        baseline_doc["baseline_kind"].as_str(),
        Some("cass_doctor_diagnostic_baseline_v1")
    );
    assert_eq!(baseline_doc["diagnostic_only"].as_bool(), Some(true));
    assert_eq!(baseline_doc["redaction_status"].as_str(), Some("redacted"));

    let semantic_dir = data_dir.join("index").join("semantic");
    fs::create_dir_all(&semantic_dir).expect("create semantic dir");
    fs::write(
        semantic_dir.join("metadata.json"),
        br#"{"fixture":"derived-only-change"}"#,
    )
    .expect("write semantic metadata fixture");
    let before_diff = doctor_no_write_snapshot(&data_dir);
    let diff_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "diff",
            "known-good",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor baseline diff --json");
    assert!(
        diff_out.status.success(),
        "baseline diff failed: stdout={} stderr={}",
        String::from_utf8_lossy(&diff_out.stdout),
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let after_diff = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before_diff, after_diff,
        "baseline diff must be diagnostic read-only and not touch cass files"
    );
    let diff_payload: Value = serde_json::from_slice(&diff_out.stdout).expect("diff JSON");
    assert_eq!(diff_payload["schema_version"].as_u64(), Some(2));
    assert_eq!(diff_payload["surface"].as_str(), Some("baseline-diff"));
    assert_eq!(diff_payload["mode"].as_str(), Some("baseline-diff"));
    assert_eq!(diff_payload["status"].as_str(), Some("changed"));
    assert_eq!(diff_payload["outcome_kind"].as_str(), Some("no_op"));
    assert_eq!(
        diff_payload["operation_outcome"]["kind"].as_str(),
        Some("baseline-diff-only")
    );
    assert_eq!(diff_payload["redaction_status"].as_str(), Some("redacted"));
    assert_eq!(diff_payload["baseline_mutated"].as_bool(), Some(false));
    assert_eq!(
        diff_payload["doctor_command"]["surface"].as_str(),
        Some("baseline-diff")
    );
    assert_eq!(
        diff_payload["doctor_command"]["read_only"].as_bool(),
        Some(true)
    );
    assert!(
        diff_payload["changed_assets"]
            .as_array()
            .is_some_and(|assets| assets.iter().any(|asset| {
                asset["asset_class"].as_str() == Some("derived_generation")
                    && asset["field"].as_str()
                        == Some("derived_generation.semantic_metadata_exists")
            })),
        "baseline diff should classify the fixture change as derived-only: {diff_payload:#}"
    );
    assert!(
        diff_payload["recommended_action"]
            .as_str()
            .is_some_and(|action| !action.contains("delete")),
        "baseline diff must not recommend deletion recipes: {diff_payload:#}"
    );

    let update_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "update",
            "known-good",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor baseline update --json");
    assert!(
        update_out.status.success(),
        "baseline update failed: stdout={} stderr={}",
        String::from_utf8_lossy(&update_out.stdout),
        String::from_utf8_lossy(&update_out.stderr)
    );
    let update_payload: Value = serde_json::from_slice(&update_out.stdout).expect("update JSON");
    assert_eq!(update_payload["schema_version"].as_u64(), Some(2));
    assert_eq!(update_payload["surface"].as_str(), Some("baseline"));
    assert_eq!(update_payload["mode"].as_str(), Some("baseline-update"));
    assert_eq!(update_payload["status"].as_str(), Some("updated"));
    assert_eq!(update_payload["outcome_kind"].as_str(), Some("applied"));
    assert_eq!(update_payload["baseline_mutated"].as_bool(), Some(true));
    assert_eq!(
        update_payload["backup_semantics"].as_str(),
        Some("not-a-backup")
    );
}

#[test]
fn doctor_baseline_surfaces_reject_ignored_safety_controls() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let diff_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "diff",
            "missing",
            "--yes",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run baseline diff with ignored apply control");
    assert!(
        !diff_out.status.success(),
        "baseline diff --yes must fail closed"
    );
    assert!(
        diff_out.stdout.is_empty(),
        "usage rejection should not emit a partial success payload"
    );
    let diff_error = doctor_error_json(&diff_out.stderr);
    assert_eq!(test_error_kind(&diff_error), Some("usage"));
    assert!(
        diff_error["error"]["message"]
            .as_str()
            .or_else(|| diff_error["message"].as_str())
            .is_some_and(|message| message.contains("diagnostic-only")),
        "baseline diff should explain diagnostic-only controls: {diff_error:#}"
    );

    let save_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "save",
            "guarded",
            "--force-rebuild",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run baseline save with ignored rebuild control");
    assert!(
        !save_out.status.success(),
        "baseline save --force-rebuild must fail closed"
    );
    let save_error = doctor_error_json(&save_out.stderr);
    assert_eq!(test_error_kind(&save_error), Some("usage"));
    assert!(
        !data_dir
            .join("doctor")
            .join("baselines")
            .join("guarded.json")
            .exists(),
        "rejected baseline save must not create a baseline file"
    );
}

#[test]
fn doctor_support_bundle_create_and_verify_are_redacted_by_default() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let raw_blob = data_dir
        .join("raw-mirror")
        .join("v1")
        .join("blobs")
        .join("aa")
        .join("sentinel.raw");
    fs::create_dir_all(raw_blob.parent().expect("raw blob parent"))
        .expect("create raw blob parent");
    fs::write(
        &raw_blob,
        b"CASS_DOCTOR_PRIVACY_SENTINEL raw session text PRIVATE_SOURCE_SNIPPET",
    )
    .expect("write raw privacy sentinel");
    let failure_dir = data_dir.join("doctor").join("failures").join("unit");
    fs::create_dir_all(&failure_dir).expect("create failure dir");
    fs::write(
        failure_dir.join("failure_context.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "context_kind": "cass_doctor_test_failure_context",
            "failure_reason": format!(
                "CASS_DOCTOR_PRIVACY_SENTINEL raw session text at {}",
                test_home.path().display()
            ),
            "artifacts": {
                "failure_context_path": failure_dir.join("failure_context.json").display().to_string()
            },
            "redaction_status": "redacted",
        }))
        .expect("failure context json"),
    )
    .expect("write failure context");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle create");
    assert!(
        out.status.success(),
        "support bundle failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("support bundle JSON");
    assert_eq!(payload["surface"].as_str(), Some("support-bundle"));
    assert_eq!(payload["mode"].as_str(), Some("support-bundle"));
    assert_eq!(payload["diagnostic_only"].as_bool(), Some(true));
    assert_eq!(payload["backup_semantics"].as_str(), Some("not-a-backup"));
    assert_eq!(
        payload["verify_status"]["status"].as_str(),
        Some("verified")
    );
    assert_eq!(payload["checksum_algorithm"].as_str(), Some("blake3"));
    assert!(
        payload["included_artifacts"]
            .as_array()
            .expect("included artifacts")
            .iter()
            .any(|artifact| artifact["artifact_kind"].as_str() == Some("failure_context")),
        "support bundle should include the redacted failure context when present: {payload:#}"
    );
    assert!(
        payload["excluded_artifacts"]
            .as_array()
            .expect("excluded artifacts")
            .iter()
            .any(|artifact| artifact["artifact_kind"].as_str() == Some("raw_session_content")),
        "support bundle should document raw session exclusion: {payload:#}"
    );
    assert_eq!(
        payload["redaction_summary"]["raw_session_content_included"].as_bool(),
        Some(false)
    );
    assert_eq!(
        payload["redaction_summary"]["full_sqlite_archive_included"].as_bool(),
        Some(false)
    );

    let bundle_path = Path::new(payload["bundle_path"].as_str().expect("bundle path"));
    let manifest_path = Path::new(payload["manifest_path"].as_str().expect("manifest path"));
    assert!(bundle_path.exists(), "bundle directory should exist");
    assert!(manifest_path.exists(), "manifest should exist");
    for entry in WalkDir::new(bundle_path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
    {
        let bytes = fs::read(entry.path()).expect("read bundle artifact");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("CASS_DOCTOR_PRIVACY_SENTINEL")
                && !text.contains("PRIVATE_SOURCE_SNIPPET")
                && !text.contains("raw session text")
                && !text.contains(test_home.path().display().to_string().as_str()),
            "default support bundle leaked private text in {}:\n{text}",
            entry.path().display()
        );
    }

    let verify_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "verify",
            manifest_path.to_str().expect("utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle verify");
    assert!(
        verify_out.status.success(),
        "support bundle verify failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_payload: Value =
        serde_json::from_slice(&verify_out.stdout).expect("support verify JSON");
    assert_eq!(
        verify_payload["verify_status"]["status"].as_str(),
        Some("verified")
    );
    assert_eq!(
        verify_payload["verify_status"]["issue_count"].as_u64(),
        Some(0)
    );
}

#[test]
fn doctor_support_bundle_verify_reports_manifest_drift() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle create");
    assert!(
        out.status.success(),
        "support bundle failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("support bundle JSON");
    let bundle_path = Path::new(payload["bundle_path"].as_str().expect("bundle path"));
    let manifest_path = Path::new(payload["manifest_path"].as_str().expect("manifest path"));
    fs::write(bundle_path.join("health-status.json"), b"tampered health")
        .expect("tamper health artifact");
    fs::write(bundle_path.join("extra-file.json"), b"extra artifact").expect("write extra file");

    let mut manifest: Value =
        serde_json::from_slice(&fs::read(manifest_path).expect("read manifest"))
            .expect("manifest JSON");
    let artifacts = manifest["artifacts"]
        .as_array_mut()
        .expect("manifest artifacts");
    artifacts.push(json!({
        "artifact_id": "missing",
        "artifact_kind": "missing_test_artifact",
        "asset_class": "operation_receipt",
        "relative_path": "missing-artifact.json",
        "size_bytes": 1,
        "blake3": "missing",
        "sensitive": false,
        "opt_in_required": false,
        "included_by_default": true,
        "redaction_status": "redacted"
    }));
    artifacts.push(json!({
        "artifact_id": "unsafe",
        "artifact_kind": "unsafe_test_artifact",
        "asset_class": "operation_receipt",
        "relative_path": "../escape.json",
        "size_bytes": 1,
        "blake3": "unsafe",
        "sensitive": false,
        "opt_in_required": false,
        "included_by_default": true,
        "redaction_status": "redacted"
    }));
    fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("manifest json"),
    )
    .expect("rewrite manifest with drift fixtures");

    let verify_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "verify",
            bundle_path.to_str().expect("utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle verify");
    assert!(
        verify_out.status.success(),
        "support bundle verify command itself should report drift as JSON success: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_payload: Value =
        serde_json::from_slice(&verify_out.stdout).expect("support verify JSON");
    assert_eq!(
        verify_payload["verify_status"]["status"].as_str(),
        Some("failed")
    );
    assert!(
        verify_payload["verify_status"]["checksum_mismatch_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "tampered artifact should be reported: {verify_payload:#}"
    );
    assert!(
        verify_payload["verify_status"]["missing_artifact_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "manifest-only missing artifact should be reported: {verify_payload:#}"
    );
    assert!(
        verify_payload["verify_status"]["extra_file_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "extra file should be reported: {verify_payload:#}"
    );
    assert!(
        verify_payload["verify_status"]["unsafe_path_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "unsafe path traversal should be reported: {verify_payload:#}"
    );
}

#[test]
fn doctor_support_bundle_sensitive_attachments_require_explicit_opt_in() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let sensitive_file = test_home.path().join("secret-session-fragment.txt");
    fs::write(
        &sensitive_file,
        b"CASS_DOCTOR_PRIVACY_SENTINEL raw session text",
    )
    .expect("write sensitive attachment");

    let no_opt_in = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "--json",
            "--sensitive-attachment",
            sensitive_file.to_str().expect("utf8"),
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle without opt-in");
    assert!(
        !no_opt_in.status.success(),
        "sensitive attachment without opt-in must fail closed"
    );
    let no_opt_in_error = doctor_error_json(&no_opt_in.stderr);
    assert_eq!(test_error_kind(&no_opt_in_error), Some("usage"));

    let over_cap = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "--json",
            "--include-sensitive-attachments",
            "--sensitive-attachment",
            sensitive_file.to_str().expect("utf8"),
            "--sensitive-attachment-max-bytes",
            "1",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle over cap");
    assert!(
        !over_cap.status.success(),
        "sensitive attachment over cap must fail closed"
    );
    let over_cap_error = doctor_error_json(&over_cap.stderr);
    assert_eq!(test_error_kind(&over_cap_error), Some("usage"));

    let opted_in = cass_cmd(test_home.path())
        .args([
            "doctor",
            "support-bundle",
            "--json",
            "--include-sensitive-attachments",
            "--sensitive-attachment",
            sensitive_file.to_str().expect("utf8"),
            "--sensitive-attachment-max-bytes",
            "4096",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run support bundle with explicit opt-in");
    assert!(
        opted_in.status.success(),
        "support bundle opt-in failed: stdout={} stderr={}",
        String::from_utf8_lossy(&opted_in.stdout),
        String::from_utf8_lossy(&opted_in.stderr)
    );
    let payload: Value = serde_json::from_slice(&opted_in.stdout).expect("opt-in JSON");
    let opt_ins = payload["sensitive_opt_ins"]
        .as_array()
        .expect("sensitive opt-ins");
    assert_eq!(opt_ins.len(), 1);
    assert_eq!(
        opt_ins[0]["manifest_marking"].as_str(),
        Some("sensitive_opt_in")
    );
    assert!(
        payload["included_artifacts"]
            .as_array()
            .expect("included artifacts")
            .iter()
            .any(|artifact| {
                artifact["artifact_kind"].as_str() == Some("sensitive_attachment")
                    && artifact["sensitive"].as_bool() == Some(true)
                    && artifact["opt_in_required"].as_bool() == Some(true)
            }),
        "sensitive attachment must be manifest-marked: {payload:#}"
    );
}

#[test]
fn doctor_baseline_diff_rejects_missing_duplicate_incompatible_and_drifted_baselines() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let missing_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "diff",
            "missing",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run missing baseline diff");
    assert!(
        !missing_out.status.success(),
        "missing baseline diff should fail"
    );
    assert!(
        missing_out.stdout.is_empty(),
        "missing baseline should not emit a partial success payload on stdout"
    );
    let missing_error = doctor_error_json(&missing_out.stderr);
    assert_eq!(test_error_kind(&missing_error), Some("not-found"));

    let save_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "save",
            "guarded",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run initial baseline save");
    assert!(
        save_out.status.success(),
        "initial baseline save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&save_out.stdout),
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_payload: Value = serde_json::from_slice(&save_out.stdout).expect("save JSON");
    let baseline_path = Path::new(
        save_payload["baseline_path"]
            .as_str()
            .expect("baseline path"),
    );
    let baseline_file_checksum_before_duplicate = test_file_blake3(baseline_path);

    let duplicate_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "save",
            "guarded",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run duplicate baseline save");
    assert!(
        !duplicate_out.status.success(),
        "duplicate baseline save should require explicit update"
    );
    let duplicate_payload: Value =
        serde_json::from_slice(&duplicate_out.stdout).expect("duplicate save stdout JSON");
    assert_eq!(duplicate_payload["status"].as_str(), Some("failed"));
    assert_eq!(duplicate_payload["baseline_mutated"].as_bool(), Some(false));
    assert_eq!(duplicate_payload["outcome_kind"].as_str(), Some("failed"));
    assert!(
        duplicate_payload["blocked_reasons"]
            .as_array()
            .expect("duplicate blocked reasons")
            .iter()
            .any(|reason| reason.as_str() == Some("baseline-write-failed")),
        "duplicate save should explain the write blocker: {duplicate_payload:#}"
    );
    let duplicate_error = doctor_error_json(&duplicate_out.stderr);
    assert_eq!(
        test_error_kind(&duplicate_error),
        Some("output-not-writable")
    );
    assert_eq!(
        baseline_file_checksum_before_duplicate,
        test_file_blake3(baseline_path),
        "duplicate save must not overwrite an existing baseline"
    );

    let bad_baseline_dir = data_dir.join("doctor").join("baselines");
    fs::create_dir_all(&bad_baseline_dir).expect("create bad baseline dir");
    fs::write(
        bad_baseline_dir.join("bad-schema.json"),
        br#"{"schema_version":99,"baseline_kind":"cass_doctor_diagnostic_baseline_v1"}"#,
    )
    .expect("write incompatible baseline fixture");
    let bad_schema_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "diff",
            "bad-schema",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run incompatible baseline diff");
    assert!(
        !bad_schema_out.status.success(),
        "incompatible baseline should fail"
    );
    let bad_schema_error = doctor_error_json(&bad_schema_out.stderr);
    assert_eq!(test_error_kind(&bad_schema_error), Some("config"));
    assert!(
        bad_schema_error["error"]["message"]
            .as_str()
            .or_else(|| bad_schema_error["message"].as_str())
            .is_some_and(|message| message.contains("schema_version")),
        "incompatible baseline error should name schema_version: {bad_schema_error:#}"
    );

    let mut drifted_doc: Value = serde_json::from_slice(
        &fs::read(baseline_path).expect("read baseline before checksum drift"),
    )
    .expect("baseline JSON before checksum drift");
    drifted_doc["redacted_report_checksum"] = Value::String("drifted-checksum".to_string());
    fs::write(
        baseline_path,
        serde_json::to_vec_pretty(&drifted_doc).expect("drifted baseline JSON"),
    )
    .expect("write drifted checksum baseline");
    let drifted_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "baseline",
            "diff",
            "guarded",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run drifted checksum baseline diff");
    assert!(
        !drifted_out.status.success(),
        "checksum-drifted baseline should fail"
    );
    let drifted_error = doctor_error_json(&drifted_out.stderr);
    assert_eq!(test_error_kind(&drifted_error), Some("config"));
    assert!(
        drifted_error["error"]["message"]
            .as_str()
            .or_else(|| drifted_error["message"].as_str())
            .is_some_and(|message| message.contains("checksum mismatch")),
        "checksum drift error should be explicit: {drifted_error:#}"
    );
}

#[test]
fn doctor_archive_scan_reports_hygiene_findings_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let first_source = data_dir.join("sessions/first.jsonl");
    let second_source = data_dir.join("sessions/second.jsonl");
    let bytes = b"{\"type\":\"message\",\"text\":\"shared bytes\"}\n";
    write_raw_mirror_fixture(&data_dir, "codex", "local", "local", &first_source, bytes);
    write_raw_mirror_fixture(&data_dir, "codex", "local", "local", &second_source, bytes);
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-scan",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor archive-scan --json");
    assert!(
        out.status.success(),
        "archive-scan failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "archive-scan must not create, move, rewrite, truncate, chmod, or touch cass data files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["doctor_command"]["surface"].as_str(),
        Some("archive-scan")
    );
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("read-only-check")
    );
    assert_eq!(payload["doctor_command"]["read_only"].as_bool(), Some(true));
    assert_eq!(
        payload["doctor_command"]["mutation_allowed"].as_bool(),
        Some(false)
    );
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(false));
    assert_eq!(payload["issues_fixed"].as_u64(), Some(0));
    assert_eq!(
        payload["archive_scan"]["mutation_performed"].as_bool(),
        Some(false)
    );
    let findings = payload["archive_scan"]["findings"]
        .as_array()
        .expect("archive findings");
    let duplicate = findings
        .iter()
        .find(|finding| finding["finding_kind"].as_str() == Some("duplicate_metadata"))
        .expect("duplicate metadata finding");
    for key in [
        "severity",
        "scope",
        "dedupe_key",
        "asset_class",
        "evidence",
        "confidence",
        "recommendation",
    ] {
        assert!(
            duplicate.get(key).is_some(),
            "duplicate finding missing {key}: {duplicate:#}"
        );
    }
    assert_eq!(duplicate["safe_to_normalize"].as_bool(), Some(true));
}

#[test]
fn doctor_archive_normalize_is_fingerprinted_additive_and_idempotent() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let source = data_dir.join("sessions/legacy.jsonl");
    let bytes = b"{\"type\":\"message\",\"text\":\"legacy manifest\"}\n";
    let manifest = write_raw_mirror_fixture(&data_dir, "codex", "local", "local", &source, bytes);
    let mut legacy_manifest = manifest.clone();
    legacy_manifest
        .as_object_mut()
        .expect("manifest object")
        .remove("manifest_blake3");
    rewrite_raw_mirror_manifest(&data_dir, &manifest, &legacy_manifest);

    let before_dry_run = doctor_no_write_snapshot(&data_dir);
    let dry_run = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--dry-run",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor archive-normalize dry-run");
    assert!(
        dry_run.status.success(),
        "archive-normalize dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&dry_run.stdout),
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let after_dry_run = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before_dry_run, after_dry_run,
        "archive-normalize dry-run must not mutate the filesystem"
    );
    let dry_payload: Value = serde_json::from_slice(&dry_run.stdout).expect("dry-run JSON");
    let plan = &dry_payload["archive_normalize"]["plan"];
    assert_eq!(plan["status"].as_str(), Some("planned"));
    assert_eq!(plan["dry_run"].as_bool(), Some(true));
    assert_eq!(plan["apply_authorized"].as_bool(), Some(false));
    assert_eq!(plan["coverage_reduced"].as_bool(), Some(false));
    assert_eq!(plan["action_count"].as_u64(), Some(1));
    let fingerprint = plan["plan_fingerprint"].as_str().expect("fingerprint");
    let exact_apply_argv = plan["exact_apply_argv"]
        .as_array()
        .expect("exact apply argv");
    assert!(
        exact_apply_argv
            .iter()
            .any(|arg| arg.as_str() == Some("--data-dir")),
        "dry-run plan should include a directly reusable --data-dir apply argv: {plan:#}"
    );
    assert!(
        exact_apply_argv.iter().any(|arg| arg
            .as_str()
            .is_some_and(|arg| test_paths_equivalent(arg, &data_dir))),
        "dry-run plan should preserve the inspected data_dir in its apply argv: {plan:#}"
    );
    let target_relative_path = plan["actions"][0]["target_relative_path"]
        .as_str()
        .expect("target relative path")
        .to_string();

    let before_bad_apply = doctor_no_write_snapshot(&data_dir);
    let bad_fingerprint = format!("{fingerprint}-stale");
    let bad_apply = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--yes",
            "--plan-fingerprint",
            &bad_fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor archive-normalize with stale fingerprint");
    assert!(
        !bad_apply.status.success(),
        "stale archive-normalize fingerprint must fail closed"
    );
    let after_bad_apply = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before_bad_apply, after_bad_apply,
        "mismatched archive-normalize fingerprint must not mutate the filesystem"
    );
    let bad_payload: Value = serde_json::from_slice(&bad_apply.stdout).expect("bad apply JSON");
    assert_eq!(
        bad_payload["archive_normalize"]["plan"]["approval_status"].as_str(),
        Some("mismatch")
    );
    assert_eq!(
        bad_payload["archive_normalize"]["receipt"]["mutation_performed"].as_bool(),
        Some(false)
    );

    let before_apply = doctor_no_write_snapshot(&data_dir);
    let apply = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor archive-normalize apply");
    assert!(
        apply.status.success(),
        "archive-normalize apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply.stdout),
        String::from_utf8_lossy(&apply.stderr)
    );
    let after_apply = doctor_no_write_snapshot(&data_dir);
    for (path, before_entry) in &before_apply {
        assert_eq!(
            after_apply.get(path),
            Some(before_entry),
            "archive-normalize apply must not alter existing archive evidence at {path}"
        );
    }
    let added_paths: Vec<_> = after_apply
        .keys()
        .filter(|path| !before_apply.contains_key(*path))
        .cloned()
        .collect();
    assert!(
        added_paths.iter().all(|path| {
            path == "doctor"
                || path == "doctor/archive-normalize"
                || path == "doctor/archive-normalize/annotations"
                || path.starts_with("doctor/archive-normalize/annotations/")
        }),
        "archive-normalize apply may only add annotation receipts, got {added_paths:#?}"
    );
    assert!(
        after_apply.contains_key(&target_relative_path),
        "planned annotation target should exist after apply"
    );
    let apply_payload: Value = serde_json::from_slice(&apply.stdout).expect("apply JSON");
    assert_eq!(
        apply_payload["archive_normalize"]["receipt"]["status"].as_str(),
        Some("applied")
    );
    assert_eq!(
        apply_payload["archive_normalize"]["receipt"]["applied_action_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        apply_payload["archive_normalize"]["receipt"]["coverage_reduced"].as_bool(),
        Some(false)
    );

    let before_second_apply = doctor_no_write_snapshot(&data_dir);
    let second_apply = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("rerun cass doctor archive-normalize apply");
    assert!(
        second_apply.status.success(),
        "second archive-normalize apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second_apply.stdout),
        String::from_utf8_lossy(&second_apply.stderr)
    );
    let after_second_apply = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before_second_apply, after_second_apply,
        "archive-normalize apply must be idempotent when annotations already exist"
    );
    let second_payload: Value =
        serde_json::from_slice(&second_apply.stdout).expect("second apply JSON");
    assert_eq!(
        second_payload["archive_normalize"]["receipt"]["status"].as_str(),
        Some("idempotent")
    );
    assert_eq!(
        second_payload["archive_normalize"]["receipt"]["already_present_count"].as_u64(),
        Some(1)
    );
}

#[test]
fn doctor_archive_normalize_fingerprint_is_bound_to_data_root() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let first_data_dir = test_home.path().join("cass-data-first");
    let second_data_dir = test_home.path().join("cass-data-second");
    let bytes = b"{\"type\":\"message\",\"text\":\"legacy manifest\"}\n";

    for data_dir in [&first_data_dir, &second_data_dir] {
        let source = data_dir.join("sessions/legacy.jsonl");
        let manifest =
            write_raw_mirror_fixture(data_dir, "codex", "local", "local", &source, bytes);
        let mut legacy_manifest = manifest.clone();
        legacy_manifest
            .as_object_mut()
            .expect("manifest object")
            .remove("manifest_blake3");
        rewrite_raw_mirror_manifest(data_dir, &manifest, &legacy_manifest);
    }

    let first_dry_run = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--dry-run",
            "--json",
            "--data-dir",
            first_data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run first archive-normalize dry-run");
    assert!(
        first_dry_run.status.success(),
        "first archive-normalize dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first_dry_run.stdout),
        String::from_utf8_lossy(&first_dry_run.stderr)
    );
    let first_payload: Value =
        serde_json::from_slice(&first_dry_run.stdout).expect("first dry-run JSON");
    let first_fingerprint = first_payload["archive_normalize"]["plan"]["plan_fingerprint"]
        .as_str()
        .expect("first fingerprint");

    let second_dry_run = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--dry-run",
            "--json",
            "--data-dir",
            second_data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run second archive-normalize dry-run");
    assert!(
        second_dry_run.status.success(),
        "second archive-normalize dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second_dry_run.stdout),
        String::from_utf8_lossy(&second_dry_run.stderr)
    );
    let second_payload: Value =
        serde_json::from_slice(&second_dry_run.stdout).expect("second dry-run JSON");
    let second_fingerprint = second_payload["archive_normalize"]["plan"]["plan_fingerprint"]
        .as_str()
        .expect("second fingerprint");
    assert_ne!(
        first_fingerprint, second_fingerprint,
        "archive-normalize approval fingerprints must bind to the inspected data root"
    );

    let before_wrong_root_apply = doctor_no_write_snapshot(&second_data_dir);
    let wrong_root_apply = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--yes",
            "--plan-fingerprint",
            first_fingerprint,
            "--json",
            "--data-dir",
            second_data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run archive-normalize apply with fingerprint from another root");
    assert!(
        !wrong_root_apply.status.success(),
        "archive-normalize apply must reject fingerprints from another data root"
    );
    assert_eq!(
        before_wrong_root_apply,
        doctor_no_write_snapshot(&second_data_dir),
        "wrong-root archive-normalize fingerprint must not mutate the target data root"
    );
    let wrong_root_payload: Value =
        serde_json::from_slice(&wrong_root_apply.stdout).expect("wrong-root apply JSON");
    assert_eq!(
        wrong_root_payload["archive_normalize"]["plan"]["approval_status"].as_str(),
        Some("mismatch")
    );
    assert_eq!(
        wrong_root_payload["archive_normalize"]["receipt"]["mutation_performed"].as_bool(),
        Some(false)
    );
}

#[test]
fn doctor_archive_normalize_exact_apply_argv_uses_stable_data_dir_identity() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let source = data_dir.join("sessions/legacy.jsonl");
    let bytes = b"{\"type\":\"message\",\"text\":\"legacy manifest\"}\n";
    let manifest = write_raw_mirror_fixture(&data_dir, "codex", "local", "local", &source, bytes);
    let mut legacy_manifest = manifest.clone();
    legacy_manifest
        .as_object_mut()
        .expect("manifest object")
        .remove("manifest_blake3");
    rewrite_raw_mirror_manifest(&data_dir, &manifest, &legacy_manifest);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "archive-normalize",
            "--dry-run",
            "--json",
            "--data-dir",
            "cass-data",
        ])
        .output()
        .expect("run archive-normalize dry-run with relative data dir");
    assert!(
        out.status.success(),
        "archive-normalize dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("dry-run JSON");
    let exact_apply_argv = payload["archive_normalize"]["plan"]["exact_apply_argv"]
        .as_array()
        .expect("exact apply argv");
    let data_dir_flag_index = exact_apply_argv
        .iter()
        .position(|arg| arg.as_str() == Some("--data-dir"))
        .expect("--data-dir in exact apply argv");
    let actual_data_dir = exact_apply_argv
        .get(data_dir_flag_index + 1)
        .and_then(Value::as_str)
        .expect("absolute data dir utf8");
    assert!(
        test_paths_equivalent(actual_data_dir, &data_dir),
        "exact apply argv should not depend on the caller's current directory: {exact_apply_argv:#?}"
    );
    assert!(
        exact_apply_argv
            .iter()
            .all(|arg| arg.as_str() != Some("cass-data")),
        "relative data-dir spelling should not leak into the exact apply argv: {exact_apply_argv:#?}"
    );
}

#[test]
fn doctor_check_rejects_mutating_or_rebuild_flags() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "check",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run invalid mutating doctor check");
    assert!(!out.status.success(), "doctor check must reject --fix");
    let payload = doctor_error_json(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(test_error_code(&payload), Some(2));
    assert_eq!(payload["error"]["kind"].as_str(), Some("usage"));
    assert_eq!(payload["error"]["retryable"].as_bool(), Some(false));
    assert!(
        payload["error"]["detail"]
            .as_str()
            .is_some_and(|message| message.contains("--check") && message.contains("--fix")),
        "parse error should explain the rejected mutating check flags: {payload:#}"
    );

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "check",
            "--json",
            "--force-rebuild",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run invalid force rebuild doctor check");
    assert!(
        !out.status.success(),
        "doctor check must reject --force-rebuild"
    );
    let payload = doctor_error_json(&out.stderr);
    assert_eq!(test_error_code(&payload), Some(2));
    assert!(
        payload["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("doctor check")),
        "usage error should explain the read-only surface: {payload:#}"
    );
}

#[test]
fn doctor_repair_dry_run_reports_fingerprint_plan_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "repair",
            "--dry-run",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor repair --dry-run --json");
    assert!(
        out.status.success(),
        "doctor repair dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "doctor repair --dry-run must not create, move, rewrite, truncate, chmod, or touch cass data files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["doctor_command"]["surface"].as_str(),
        Some("repair")
    );
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("repair-dry-run")
    );
    assert_eq!(payload["doctor_command"]["read_only"].as_bool(), Some(true));
    assert_eq!(
        payload["doctor_command"]["mutation_allowed"].as_bool(),
        Some(false)
    );
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(false));
    assert_eq!(payload["issues_fixed"].as_u64(), Some(0));
    assert!(payload.get("cleanup_apply").is_none());
    assert!(payload.get("fs_mutation_receipts").is_none());

    let plan = &payload["repair_plan"];
    assert_eq!(plan["schema_version"].as_u64(), Some(1));
    assert_eq!(
        plan["plan_kind"].as_str(),
        Some("doctor_repair_apply_plan_v1")
    );
    assert_eq!(plan["mode"].as_str(), Some("repair_apply"));
    assert_eq!(plan["dry_run"].as_bool(), Some(true));
    assert_eq!(plan["apply_requested"].as_bool(), Some(false));
    assert_eq!(plan["approval_required"].as_bool(), Some(true));
    assert_eq!(plan["approval_status"].as_str(), Some("dry_run_only"));
    assert_eq!(plan["apply_authorized"].as_bool(), Some(false));
    assert_eq!(plan["will_mutate"].as_bool(), Some(false));
    assert_eq!(plan["never_prunes_source_evidence"].as_bool(), Some(true));
    let fingerprint = plan["plan_fingerprint"].as_str().expect("plan fingerprint");
    assert!(
        fingerprint.starts_with("doctor-repair-apply-plan-v1-"),
        "unexpected fingerprint: {fingerprint}"
    );
    assert!(
        plan["exact_apply_command"]
            .as_str()
            .is_some_and(|command| command.contains(fingerprint)
                && command.contains("doctor repair")
                && command.contains("--yes")
                && command.contains("--plan-fingerprint")),
        "apply command should be copy/pasteable and include the fingerprint: {plan:#}"
    );
    assert!(
        plan["apply_argv"].as_array().is_some_and(|argv| argv
            .iter()
            .any(|arg| arg.as_str() == Some("--yes"))
            && argv
                .iter()
                .any(|arg| arg.as_str() == Some("--plan-fingerprint"))
            && argv.iter().any(|arg| arg.as_str() == Some(fingerprint))),
        "apply argv should expose exact tokens for robots: {plan:#}"
    );
    assert!(
        plan.pointer("/fingerprint_inputs/live_inventory").is_some(),
        "fingerprint inputs must include live inventory drift inputs: {plan:#}"
    );
    assert!(
        plan.pointer("/fingerprint_inputs/operation_lock_state")
            .is_some(),
        "fingerprint inputs must include lock revalidation inputs: {plan:#}"
    );
    assert!(
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .any(
                |check| check["name"].as_str() == Some("repair_plan_approval")
                    && check["status"].as_str() == Some("pass")
            ),
        "dry-run should report the repair plan approval check: {payload:#}"
    );
}

#[test]
fn doctor_backups_list_and_verify_candidate_promotion_manifest() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let fixture =
        write_candidate_promotion_backup_fixture(&data_dir, "promo_verify_ok", "backup-state");

    let list_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "list",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor backups list");
    assert!(
        list_out.status.success(),
        "backups list failed: stdout={} stderr={}",
        String::from_utf8_lossy(&list_out.stdout),
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_payload: Value = serde_json::from_slice(&list_out.stdout).expect("list JSON");
    assert_eq!(
        list_payload["doctor_command"]["surface"].as_str(),
        Some("backups")
    );
    assert_eq!(
        list_payload["doctor_command"]["operation"].as_str(),
        Some("list")
    );
    assert_eq!(list_payload["backup_count"].as_u64(), Some(1));
    let backup = &list_payload["backups"][0];
    assert_eq!(
        backup["backup_id"].as_str(),
        Some(fixture.backup_id.as_str())
    );
    assert_eq!(backup["verification_status"].as_str(), Some("verified"));
    assert_eq!(backup["restore_rehearsal_allowed"].as_bool(), Some(true));
    assert!(
        backup["verify_command"]
            .as_str()
            .is_some_and(|command| command.contains("doctor backups verify"))
    );

    let verify_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "verify",
            fixture.backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor backups verify");
    assert!(
        verify_out.status.success(),
        "backups verify failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_payload: Value = serde_json::from_slice(&verify_out.stdout).expect("verify JSON");
    let verification = &verify_payload["backup_verification"];
    assert_eq!(verification["status"].as_str(), Some("verified"));
    assert!(
        matches!(
            verification["sidecar_bundle_status"].as_str(),
            Some("single-file-db" | "complete-with-wal" | "complete-with-sidecars")
        ),
        "unexpected sidecar status: {verification:#}"
    );
    assert_eq!(
        verification["restore_rehearsal_allowed"].as_bool(),
        Some(true)
    );
    assert_eq!(
        verification["prior_live_db_blake3"].as_str(),
        Some(test_file_blake3(&fixture.backup_db_path).as_str())
    );
    assert!(
        verification["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|warning| warning.as_str() == Some("frankensqlite read-only probe passed")),
        "verify should prove the backup DB opens through frankensqlite: {verify_payload:#}"
    );
}

#[test]
fn doctor_backups_verify_detects_checksum_drift_and_path_traversal() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let fixture =
        write_candidate_promotion_backup_fixture(&data_dir, "promo_verify_bad", "backup-state");
    fs::write(&fixture.backup_db_path, b"not a sqlite database anymore")
        .expect("drift backup db bytes");
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&fixture.manifest_path).expect("read manifest"))
            .expect("parse manifest");
    manifest["artifacts"][0]["backup_path"] = json!(
        data_dir
            .join("doctor")
            .join("candidate-promotions")
            .join("promo_verify_bad")
            .join("backup")
            .join("..")
            .join("escaped.db")
            .to_string_lossy()
            .to_string()
    );
    fs::write(
        &fixture.manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("manifest json"),
    )
    .expect("rewrite drifted manifest");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "verify",
            fixture.backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor backups verify");
    assert!(
        out.status.success(),
        "backups verify should report verification failures as JSON: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("verify JSON");
    let verification = &payload["backup_verification"];
    assert_eq!(verification["status"].as_str(), Some("failed"));
    assert_eq!(
        verification["checksum_status_counts"]["checksum-mismatch"].as_u64(),
        Some(1)
    );
    assert_eq!(
        verification["checksum_status_counts"]["unsafe-path"].as_u64(),
        Some(1)
    );
    assert!(
        verification["blocked_reasons"]
            .as_array()
            .expect("blocked reasons")
            .iter()
            .any(|reason| reason.as_str().is_some_and(|text| text.contains("unsafe"))),
        "verification should surface path traversal refusal: {payload:#}"
    );
}

#[test]
fn doctor_backups_restore_rehearsal_writes_receipt_and_leaves_live_untouched() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let live_db_path = data_dir.join("agent_search.db");
    write_test_sqlite_db(&live_db_path, "current-live-state");
    let live_before = test_file_blake3(&live_db_path);
    let fixture =
        write_candidate_promotion_backup_fixture(&data_dir, "promo_restore_dry", "backup-state");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "restore",
            fixture.backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor backups restore rehearsal");
    assert!(
        out.status.success(),
        "restore rehearsal failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("restore rehearsal JSON");
    assert_eq!(
        payload["doctor_command"]["operation"].as_str(),
        Some("restore")
    );
    assert_eq!(
        payload["doctor_command"]["execution_mode"].as_str(),
        Some("restore-rehearsal")
    );
    assert_eq!(payload["restore_plan"]["dry_run"].as_bool(), Some(true));
    assert!(
        payload["restore_plan"]["exact_apply_command"]
            .as_str()
            .is_some_and(|command| command.contains("doctor backups restore")
                && command.contains("--plan-fingerprint"))
    );
    assert_eq!(
        payload["restore_rehearsal"]["status"].as_str(),
        Some("passed")
    );
    assert_eq!(
        payload["restore_rehearsal"]["live_archive_untouched"].as_bool(),
        Some(true)
    );
    let receipt_path = payload["restore_rehearsal"]["receipt_path"]
        .as_str()
        .expect("rehearsal receipt path");
    assert!(Path::new(receipt_path).exists());
    assert_eq!(test_file_blake3(&live_db_path), live_before);
}

#[test]
fn doctor_backups_restore_apply_promotes_backup_and_preserves_pre_restore_backup() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let live_db_path = data_dir.join("agent_search.db");
    write_test_sqlite_db(&live_db_path, "current-live-state");
    let fixture =
        write_candidate_promotion_backup_fixture(&data_dir, "promo_restore_apply", "backup-state");
    let backup_hash = test_file_blake3(&fixture.backup_db_path);

    let rehearsal_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "restore",
            fixture.backup_id.as_str(),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run restore rehearsal");
    assert!(
        rehearsal_out.status.success(),
        "restore rehearsal failed: stderr={}",
        String::from_utf8_lossy(&rehearsal_out.stderr)
    );
    let rehearsal: Value =
        serde_json::from_slice(&rehearsal_out.stdout).expect("restore rehearsal JSON");
    let fingerprint = rehearsal["restore_plan"]["plan_fingerprint"]
        .as_str()
        .expect("restore plan fingerprint");

    let apply_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "backups",
            "restore",
            fixture.backup_id.as_str(),
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run restore apply");
    assert!(
        apply_out.status.success(),
        "restore apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let payload: Value = serde_json::from_slice(&apply_out.stdout).expect("restore apply JSON");
    assert_eq!(
        payload["restore_apply"]["status"].as_str(),
        Some("applied"),
        "restore apply payload: {payload:#}"
    );
    assert_eq!(
        payload["restore_apply"]["backup_deleted"].as_bool(),
        Some(false)
    );
    let restore_receipt = payload["restore_apply"]["receipt_path"]
        .as_str()
        .expect("restore apply receipt path");
    assert!(Path::new(restore_receipt).exists());
    assert_eq!(test_file_blake3(&live_db_path), backup_hash);
    assert!(
        fixture.backup_db_path.exists(),
        "restore apply must not delete the source backup"
    );
    let pre_restore_manifest = payload["restore_apply"]["pre_restore_backup_manifest_path"]
        .as_str()
        .expect("pre-restore backup manifest path");
    assert!(Path::new(pre_restore_manifest).exists());
}

#[test]
fn doctor_repair_apply_refuses_mismatched_fingerprint_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let dry_run = cass_cmd(test_home.path())
        .args([
            "doctor",
            "repair",
            "--dry-run",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor repair dry-run");
    assert!(
        dry_run.status.success(),
        "dry-run failed before mismatch test: stdout={} stderr={}",
        String::from_utf8_lossy(&dry_run.stdout),
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_payload: Value = serde_json::from_slice(&dry_run.stdout).expect("dry-run JSON");
    let current_fingerprint = dry_payload["repair_plan"]["plan_fingerprint"]
        .as_str()
        .expect("dry-run fingerprint");
    let bad_fingerprint = format!("{current_fingerprint}-stale");
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "repair",
            "--yes",
            "--plan-fingerprint",
            &bad_fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor repair with mismatched fingerprint");
    assert!(
        !out.status.success(),
        "mismatched fingerprint must fail closed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "mismatched doctor repair fingerprint must not create, move, rewrite, truncate, chmod, or touch cass data files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["operation_outcome"]["kind"].as_str(),
        Some("repair-refused")
    );
    let plan = &payload["repair_plan"];
    assert_eq!(plan["apply_requested"].as_bool(), Some(true));
    assert_eq!(plan["apply_authorized"].as_bool(), Some(false));
    assert_eq!(plan["will_mutate"].as_bool(), Some(false));
    assert_eq!(plan["approval_status"].as_str(), Some("mismatched"));
    assert_eq!(
        plan["provided_plan_fingerprint"].as_str(),
        Some(bad_fingerprint.as_str())
    );
    assert!(
        plan["branchable_blocker_codes"]
            .as_array()
            .is_some_and(|codes| codes
                .iter()
                .any(|code| code.as_str() == Some("approval-fingerprint-mismatched"))),
        "mismatched apply must report a branchable blocker code: {plan:#}"
    );
    assert!(
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .any(
                |check| check["name"].as_str() == Some("repair_plan_approval")
                    && check["status"].as_str() == Some("fail")
            ),
        "mismatched apply should fail the repair plan approval check: {payload:#}"
    );
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(false));
    assert_eq!(payload["issues_fixed"].as_u64(), Some(0));
    assert!(payload.get("cleanup_apply").is_none());
    assert!(payload.get("fs_mutation_receipts").is_none());
}

#[test]
fn doctor_repair_apply_accepts_matching_noop_fingerprint_without_writes() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let dry_run = cass_cmd(test_home.path())
        .args([
            "doctor",
            "repair",
            "--dry-run",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor repair dry-run");
    assert!(
        dry_run.status.success(),
        "dry-run failed before matching apply test: stdout={} stderr={}",
        String::from_utf8_lossy(&dry_run.stdout),
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_payload: Value = serde_json::from_slice(&dry_run.stdout).expect("dry-run JSON");
    let fingerprint = dry_payload["repair_plan"]["plan_fingerprint"]
        .as_str()
        .expect("dry-run fingerprint")
        .to_string();
    assert_eq!(
        dry_payload["repair_plan"]["planned_action_count"].as_u64(),
        Some(0),
        "this fixture must remain a no-op plan so matching apply can prove no-write behavior"
    );
    let before = doctor_no_write_snapshot(&data_dir);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "repair",
            "--yes",
            "--plan-fingerprint",
            &fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor repair with matching fingerprint");
    assert!(
        out.status.success(),
        "matching no-op fingerprint should succeed without mutation: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = doctor_no_write_snapshot(&data_dir);
    assert_eq!(
        before, after,
        "matching no-op doctor repair fingerprint must not write mutation locks or touch cass data files"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(
        matches!(
            payload["operation_outcome"]["kind"].as_str(),
            Some("ok-no-action-needed" | "auto-run-skipped")
        ),
        "matching no-op apply should not report a mutation failure: {payload:#}"
    );
    let plan = &payload["repair_plan"];
    assert_eq!(plan["apply_requested"].as_bool(), Some(true));
    assert_eq!(plan["apply_authorized"].as_bool(), Some(true));
    assert_eq!(plan["will_mutate"].as_bool(), Some(false));
    assert_eq!(plan["approval_status"].as_str(), Some("matched"));
    assert_eq!(
        plan["plan_fingerprint"].as_str(),
        Some(fingerprint.as_str())
    );
    assert_eq!(plan["planned_action_count"].as_u64(), Some(0));
    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(false));
    assert_eq!(payload["issues_fixed"].as_u64(), Some(0));
    assert!(payload.get("cleanup_apply").is_none());
    assert!(payload.get("fs_mutation_receipts").is_none());
}

#[test]
fn doctor_fix_reports_repair_blocked_when_doctor_lock_is_active() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let lock_dir = data_dir.join("doctor").join("locks");
    fs::create_dir_all(&lock_dir).expect("create doctor lock dir");
    let lock_path = lock_dir.join("doctor-repair.lock");
    let mut lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open doctor lock");
    lock_file
        .try_lock_exclusive()
        .expect("hold doctor mutation lock");
    writeln!(
        lock_file,
        "schema_version=1\npid={}\nstarted_at_ms=1733001111000\nupdated_at_ms=1733001112000\ndb_path={}\nmode=safe_auto_run\ncommand=cass doctor --fix",
        std::process::id(),
        data_dir.join("agent_search.db").display()
    )
    .expect("write lock metadata");
    lock_file.flush().expect("flush lock");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run blocked cass doctor --json --fix");
    assert!(
        !out.status.success(),
        "mutating doctor should return a lock/busy failure when another doctor owns the lock"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["operation_outcome"]["kind"].as_str(),
        Some("repair-blocked")
    );
    assert_eq!(
        payload["operation_outcome"]["exit_code_kind"].as_str(),
        Some("lock-busy")
    );
    let safe_auto = &payload["safe_auto_eligibility"];
    assert_eq!(safe_auto["enabled"].as_bool(), Some(true));
    assert_eq!(
        safe_auto["skipped_due_to_lock_or_unknown"].as_bool(),
        Some(true)
    );
    assert!(
        safe_auto["why_blocked"]
            .as_array()
            .expect("safe-auto blocked reasons")
            .iter()
            .any(|reason| {
                reason
                    .as_str()
                    .unwrap_or_default()
                    .contains("blocks safe auto-run")
            }),
        "safe auto-run report should branchably explain lock uncertainty: {safe_auto:#}"
    );
    let operation_state = &payload["operation_state"];
    assert_eq!(
        operation_state["active_doctor_repair"].as_bool(),
        Some(true)
    );
    assert_eq!(
        operation_state["mutating_doctor_allowed"].as_bool(),
        Some(false)
    );
    assert!(
        operation_state["mutation_blocked_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("another cass doctor")),
        "operation_state should explain the active doctor lock: {operation_state:#}"
    );
    assert!(
        payload.get("cleanup_apply").is_none(),
        "doctor must not enter cleanup_apply while the mutation lock is blocked: {payload:#}"
    );
    let operation_check = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("operation_state"))
        .expect("operation_state check");
    assert_eq!(operation_check["status"].as_str(), Some("fail"));
    assert_eq!(
        operation_check["anomaly_class"].as_str(),
        Some("lock-contention")
    );
    let locks = payload["locks"].as_array().expect("locks array");
    assert_eq!(
        locks.len(),
        1,
        "blocked repair should report one lock: {payload:#}"
    );
    let lock = &locks[0];
    assert_eq!(lock["lock_kind"].as_str(), Some("doctor_repair"));
    assert_eq!(lock["active"].as_bool(), Some(true));
    assert_eq!(lock["retry_policy"].as_str(), Some("wait-and-retry"));
    assert_eq!(lock["wait_duration_ms"].as_u64(), Some(30_000));
    assert_eq!(lock["manual_delete_allowed"].as_bool(), Some(false));
    assert_eq!(lock["owner_command"].as_str(), Some("cass doctor --fix"));
    assert!(
        lock["recommended_action"]
            .as_str()
            .is_some_and(|action| action.contains("wait for the active cass doctor")),
        "lock recommendation should be specific and safe: {lock:#}"
    );
    assert!(
        payload["slow_operations"].as_array().is_some(),
        "doctor JSON should always include slow_operations for robot consumers"
    );
    assert!(
        payload["timing_summary"]["measured_operation_count"]
            .as_u64()
            .is_some_and(|count| count >= 8),
        "timing summary should cover core doctor phases: {payload:#}"
    );
    assert_eq!(
        payload["retry_recommendation"]["policy"].as_str(),
        Some("wait-and-retry")
    );
    assert!(
        payload["retry_recommendation"]["notes"]
            .as_array()
            .expect("retry notes")
            .iter()
            .any(|note| note
                .as_str()
                .unwrap_or_default()
                .contains("Do not delete lock files manually")),
        "retry recommendation must explicitly warn against manual lock deletion: {payload:#}"
    );
    let failure_context_report = &payload["failure_context"];
    assert_eq!(
        failure_context_report["status"].as_str(),
        Some("captured"),
        "lock contention should write an artifact-backed failure context: {payload:#}"
    );
    assert_eq!(
        failure_context_report["context_kind"].as_str(),
        Some("cass_doctor_lock_contention_failure_context")
    );
    assert!(
        failure_context_report["redacted_path"]
            .as_str()
            .is_some_and(|path| path.starts_with("[cass-data]/doctor/failures/")),
        "failure context report should expose a redacted artifact path: {failure_context_report:#}"
    );
    let failure_context_path = failure_context_report["path"]
        .as_str()
        .expect("failure context path");
    let failure_context_raw =
        fs::read_to_string(failure_context_path).expect("read lock failure context");
    assert!(
        !failure_context_raw.contains(test_home.path().to_string_lossy().as_ref()),
        "shareable lock failure context must not leak temp paths: {failure_context_raw}"
    );
    assert!(
        !failure_context_raw.contains(lock_path.display().to_string().as_str()),
        "shareable lock failure context should not leak exact lock paths: {failure_context_raw}"
    );
    let failure_context: Value =
        serde_json::from_str(&failure_context_raw).expect("parse lock failure context");
    assert_eq!(
        failure_context["failed_phase"].as_str(),
        Some("mutation_lock_acquire")
    );
    assert_eq!(
        failure_context["failed_check"].as_str(),
        Some("operation_state")
    );
    assert_eq!(
        failure_context["repro"]["mutates_live_archive"].as_bool(),
        Some(false)
    );
    assert!(
        failure_context["repro"]["command_json"]
            .as_array()
            .expect("repro argv")
            .iter()
            .any(|arg| arg.as_str() == Some("[cass-data]")),
        "lock failure context should include a redacted read-only repro target: {failure_context:#}"
    );
    assert!(
        failure_context["active_locks"]
            .as_array()
            .expect("active locks")
            .iter()
            .any(|lock| {
                lock["redacted_lock_path"]
                    .as_str()
                    .is_some_and(|path| path.contains("[cass-data]/doctor/locks"))
                    && lock["manual_delete_allowed"].as_bool() == Some(false)
            }),
        "lock failure context should preserve redacted lock diagnostics: {failure_context:#}"
    );
}

#[test]
fn doctor_fix_refuses_repeated_repair_when_failure_marker_exists() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let marker_path = write_repair_failure_marker_fixture(
        &data_dir,
        "repair_apply",
        "previous-failure",
        1_733_001_111_000,
    );

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json --fix with previous failure marker");
    assert!(
        !out.status.success(),
        "doctor --fix must fail closed when a previous failure marker exists"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid doctor JSON");
    assert_eq!(payload["repair_previously_failed"].as_bool(), Some(true));
    assert_eq!(
        payload["failure_marker_path"].as_str(),
        Some(marker_path.to_string_lossy().as_ref())
    );
    assert_eq!(payload["override_available"].as_bool(), Some(true));
    assert_eq!(payload["override_used"].as_bool(), Some(false));
    assert!(
        payload["repeat_refusal_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("--allow-repeated-repair"),
        "repeat refusal should name the explicit override: {payload:#}"
    );
    assert_eq!(
        payload["operation_outcome"]["kind"].as_str(),
        Some("repair-refused")
    );
    assert_eq!(
        payload["operation_state"]["active_doctor_repair"].as_bool(),
        Some(false),
        "repeat refusal should not acquire the mutating doctor lock"
    );
    assert!(
        payload.get("cleanup_apply").is_none(),
        "doctor must not enter cleanup_apply after repeat-repair refusal: {payload:#}"
    );
    let marker_check = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("repair_failure_marker"))
        .expect("repair failure marker check");
    assert_eq!(marker_check["status"].as_str(), Some("fail"));
    assert_eq!(
        marker_check["anomaly_class"].as_str(),
        Some("repair-previously-failed")
    );
    assert!(
        marker_path.exists(),
        "repeat refusal must preserve the original failure marker"
    );
}

/// zp0fp (GH #374): on an archive that cannot be opened but has a verified
/// raw mirror, `doctor --fix` builds an isolated reconstruct candidate and
/// leaves the live archive alone. Its post-repair probes used to open that
/// untouched, unreadable archive, report the build as a failed repair, and
/// leave the failure marker that then blocked promoting the very candidate.
/// Now the run is not a verification failure, writes no marker, the dry-run
/// plan offers the promotion with no blockers, and applying its fingerprint
/// without the repeated-repair override restores a readable, searchable
/// archive. Planted negative: before the fix, `doctor --fix` returned
/// `verification-failed` and the plan was blocked by `marker-present`.
/// Each step's `recommended_action` names the next command (zp0fp C).
#[test]
fn doctor_fix_candidate_build_on_unreadable_archive_leaves_promotion_unblocked() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let home = test_home.path();
    let data_dir = home.join("cass-data");
    let data = data_dir.to_str().expect("utf8");
    for (index, keyword) in ["zpalpha", "zpbravo", "zpcharlie"].iter().enumerate() {
        util::seed_codex_session(
            &home.join(".codex"),
            &format!("rollout-zp0fp-{index}.jsonl"),
            keyword,
            true,
        );
    }
    let run = |args: &[&str]| {
        cass_cmd(home)
            .args(args)
            .args(["--data-dir", data])
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("run cass")
    };
    let indexed = run(&["index", "--full", "--json"]);
    assert!(indexed.status.success(), "{indexed:?}");
    let counts = |output: std::process::Output| {
        let stats: Value = serde_json::from_slice(&output.stdout).expect("stats JSON");
        (stats["conversations"].clone(), stats["messages"].clone())
    };
    let indexed_counts = counts(run(&["stats", "--json"]));

    let db_path = data_dir.join("agent_search.db");
    let mut damaged = fs::read(&db_path).expect("read archive");
    damaged[..100].fill(0);
    fs::write(&db_path, &damaged).expect("damage archive header");

    // The read-only check names the step that builds the candidate (it used
    // to say only "Run process-isolated archive coverage probes").
    let checked = run(&["doctor", "check", "--json"]);
    let checked_payload: Value =
        serde_json::from_slice(&checked.stdout).expect("doctor check JSON");
    let check_action = checked_payload["recommended_action"]
        .as_str()
        .expect("recommended_action");
    assert!(
        check_action.contains("'cass doctor --fix --json'"),
        "{checked_payload:#}"
    );
    assert!(
        !check_action.contains("process-isolated"),
        "{checked_payload:#}"
    );

    let fixed = run(&["doctor", "--json", "--fix"]);
    let fixed_payload: Value = serde_json::from_slice(&fixed.stdout).expect("doctor --fix JSON");
    let fix_action = fixed_payload["recommended_action"]
        .as_str()
        .expect("recommended_action");
    assert!(
        fix_action.contains("'cass doctor repair --dry-run --json'"),
        "the staged candidate's next step is its promotion plan: {fixed_payload:#}"
    );
    assert!(
        !fix_action.contains("process-isolated"),
        "{fixed_payload:#}"
    );
    assert!(
        fixed_payload["auto_fix_actions"]
            .as_array()
            .expect("auto_fix_actions")
            .iter()
            .any(|action| action
                .as_str()
                .is_some_and(|text| text.starts_with("Built isolated reconstruct candidate"))),
        "an unreadable archive with a verified raw mirror gets a candidate: {fixed_payload:#}"
    );
    assert_ne!(
        fixed_payload["operation_outcome"]["kind"].as_str(),
        Some("verification-failed"),
        "building an isolated candidate is not a failed live repair: {fixed_payload:#}"
    );
    let markers = data_dir.join("doctor").join("failure-markers");
    assert!(
        !markers.exists() || fs::read_dir(&markers).expect("markers").next().is_none(),
        "no failure marker may block the promotion"
    );
    assert_eq!(
        fs::read(&db_path).expect("reread archive"),
        damaged,
        "doctor --fix leaves the live archive untouched"
    );

    let planned = run(&["doctor", "repair", "--dry-run", "--json"]);
    let plan = serde_json::from_slice::<Value>(&planned.stdout).expect("repair dry-run JSON")
        ["repair_plan"]
        .clone();
    assert!(
        plan["planned_actions"]
            .as_array()
            .expect("planned actions")
            .iter()
            .any(|action| action["action_kind"] == "promote_reconstruct_candidate_archive_bundle"),
        "{plan:#}"
    );
    assert_eq!(plan["blocked_reasons"], json!([]), "{plan:#}");
    let fingerprint = plan["plan_fingerprint"].as_str().expect("fingerprint");

    let applied = run(&[
        "doctor",
        "repair",
        "--yes",
        "--plan-fingerprint",
        fingerprint,
        "--json",
    ]);
    let applied_payload: Value = serde_json::from_slice(&applied.stdout).expect("repair JSON");
    assert_ne!(
        applied_payload["operation_outcome"]["kind"].as_str(),
        Some("repair-refused"),
        "{applied_payload:#}"
    );
    let health = run(&["health", "--json"]);
    assert!(health.status.success(), "{health:?}");
    let search = run(&["search", "zpbravo", "--robot", "--mode", "lexical"]);
    let hits: Value = serde_json::from_slice(&search.stdout).expect("search JSON");
    assert!(
        !hits["hits"].as_array().expect("hits").is_empty(),
        "the promoted archive answers searches: {hits:#}"
    );

    // zp0fp D: the candidate was rebuilt by the Codex connector from the
    // mirrored sources, so the promoted archive holds exactly what indexing
    // them produced, and the next index of the untouched sources updates it
    // in place. The line salvage stored every JSONL record (session_meta
    // included) as a message under a doctor-made identity and a "Recovered"
    // title, so this re-index added a second copy of every session.
    assert_eq!(counts(run(&["stats", "--json"])), indexed_counts);
    assert!(
        hits["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .all(|hit| !hit["title"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Recovered")),
        "{hits:#}"
    );
    let reindexed = run(&["index", "--json"]);
    assert!(reindexed.status.success(), "{reindexed:?}");
    assert_eq!(counts(run(&["stats", "--json"])), indexed_counts);

    // The mirror's db links still carry the replaced archive's conversation
    // ids, which the promoted archive reassigned; doctor must not read them as
    // evidence that the untouched sources changed.
    let rechecked = run(&["doctor", "check", "--json"]);
    let rechecked: Value = serde_json::from_slice(&rechecked.stdout).expect("doctor check JSON");
    assert_eq!(
        rechecked["raw_mirror_backfill"]["changed_source_hash_count"], 0,
        "{:#}",
        rechecked["raw_mirror_backfill"]
    );
}

#[test]
fn doctor_fix_allow_repeated_repair_runs_without_deleting_existing_marker() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let marker_path = write_repair_failure_marker_fixture(
        &data_dir,
        "repair_apply",
        "previous-failure",
        1_733_001_111_000,
    );

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--fix",
            "--allow-repeated-repair",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json --fix with override");
    assert!(
        out.status.success(),
        "override should allow the mutating doctor run to proceed on a healthy fixture: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid doctor JSON");
    assert_eq!(payload["repair_previously_failed"].as_bool(), Some(true));
    assert_eq!(payload["override_available"].as_bool(), Some(true));
    assert_eq!(payload["override_used"].as_bool(), Some(true));
    assert_eq!(payload["repeat_refusal_reason"].as_str(), None);
    assert_eq!(
        payload["failure_marker_path"].as_str(),
        Some(marker_path.to_string_lossy().as_ref())
    );
    assert!(
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .all(|check| check["name"].as_str() != Some("repair_failure_marker")),
        "accepted override should not poison the current run's health checks: {payload:#}"
    );
    assert!(
        marker_path.exists(),
        "override must not remove or overwrite the previous failure marker"
    );
}

#[test]
fn doctor_fix_removes_stale_legacy_index_lock_with_mutation_receipt() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    let lock_path = data_dir.join(".index.lock");
    fs::write(&lock_path, b"legacy stale lock").expect("write legacy lock");
    make_file_mtime_older_than(&lock_path, Duration::from_secs(7200));

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json --fix");
    assert!(
        out.status.success(),
        "cass doctor --json --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !lock_path.exists(),
        "stale legacy .index.lock should be removed through the audited executor"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let safe_auto = &payload["safe_auto_eligibility"];
    assert_eq!(safe_auto["enabled"].as_bool(), Some(true));
    assert!(
        safe_auto["applied_actions"]
            .as_array()
            .expect("safe-auto applied actions")
            .iter()
            .any(|action| action.as_str() == Some("Removed stale lock file")),
        "safe auto-run should report the low-risk stale-lock repair it actually applied: {safe_auto:#}"
    );
    assert!(
        safe_auto["receipt_action_ids"]
            .as_array()
            .expect("safe-auto receipt action ids")
            .iter()
            .any(|id| {
                id.as_str()
                    .unwrap_or_default()
                    .starts_with("doctor-fs-mutation-")
            }),
        "safe auto-run should link low-risk filesystem mutations to receipts: {safe_auto:#}"
    );
    let lock_check = payload["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["name"].as_str() == Some("lock_file"))
        .expect("lock_file check");
    assert_eq!(lock_check["status"].as_str(), Some("pass"));
    assert_eq!(lock_check["fix_applied"].as_bool(), Some(true));

    let receipts = payload["fs_mutation_receipts"]
        .as_array()
        .expect("fs mutation receipts array");
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(
        receipt["mutation_kind"].as_str(),
        Some("remove_stale_legacy_index_lock")
    );
    assert_eq!(receipt["status"].as_str(), Some("applied"));
    assert_eq!(
        receipt["asset_class"].as_str(),
        Some("reclaimable_derived_cache")
    );
    assert_eq!(
        receipt["redacted_target_path"].as_str(),
        Some("[cass-data]/.index.lock")
    );
    assert_eq!(
        receipt["forensic_bundle"]["status"].as_str(),
        Some("captured"),
        "stale-lock mutation receipt should reference the pre-mutation forensic bundle"
    );
    assert!(
        receipt["forensic_bundle"]["manifest_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).exists()),
        "stale-lock forensic bundle manifest should exist on disk: {receipt:#}"
    );
    assert!(
        receipt["forensic_bundle"]["artifacts"]
            .as_array()
            .expect("forensic artifacts")
            .iter()
            .any(|artifact| {
                artifact["artifact_kind"].as_str() == Some("stale_legacy_index_lock")
                    && artifact["copied"].as_bool() == Some(true)
            }),
        "stale-lock forensic bundle should copy the exact lock file before removal: {receipt:#}"
    );
    assert!(
        receipt["precondition_checks"]
            .as_array()
            .expect("precondition checks")
            .iter()
            .any(|check| check.as_str() == Some("file_age_seconds_exceeds_3600")),
        "receipt should prove the stale-age precondition: {receipt:#}"
    );
    assert!(
        receipt["precondition_checks"]
            .as_array()
            .expect("precondition checks")
            .iter()
            .any(|check| check.as_str() == Some("filesystem_remove_completed")),
        "receipt should record the completed filesystem mutation: {receipt:#}"
    );
}

#[test]
fn doctor_json_reports_interrupted_operation_state_without_deleting_artifacts() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    let interrupted_plan = data_dir
        .join("doctor")
        .join("tmp")
        .join("interrupted-repair")
        .join("plan.json");
    fs::create_dir_all(interrupted_plan.parent().expect("parent")).expect("create interrupted dir");
    fs::write(&interrupted_plan, br#"{"state":"interrupted"}"#).expect("write interrupted plan");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");
    assert!(
        out.status.success(),
        "read-only doctor should report interrupted state without failing: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        interrupted_plan.exists(),
        "read-only doctor must not delete interrupted repair evidence"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let operation_state = &payload["operation_state"];
    assert_eq!(
        operation_state["read_only_check_allowed"].as_bool(),
        Some(true)
    );
    assert_eq!(
        operation_state["mutating_doctor_allowed"].as_bool(),
        Some(false)
    );
    assert!(
        operation_state["interrupted_state_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "operation_state should count interrupted artifacts: {operation_state:#}"
    );
    assert!(
        operation_state["interrupted_states"]
            .as_array()
            .expect("interrupted states")
            .iter()
            .any(|state| {
                state["kind"].as_str() == Some("candidate_build")
                    && state["blocks_mutation"].as_bool() == Some(true)
                    && state["safe_to_delete_automatically"].as_bool() == Some(false)
            }),
        "interrupted plan should be classified as non-deletable candidate evidence: {operation_state:#}"
    );
    let operation_check = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("operation_state"))
        .expect("operation_state check");
    assert_eq!(operation_check["status"].as_str(), Some("warn"));
    assert_eq!(
        operation_check["anomaly_class"].as_str(),
        Some("interrupted-repair")
    );
}

#[test]
fn doctor_json_reports_missing_upstream_source_as_coverage_risk_not_data_loss() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let missing_source = test_home.join(".codex/sessions/pruned-session.jsonl");
    let db_path = data_dir.join("agent_search.db");
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open db");
    let agent_id: i64 = match conn.query_row_map(
        "SELECT id FROM agents WHERE slug = 'codex' LIMIT 1",
        &[],
        |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
    ) {
        Ok(id) => id,
        Err(_) => {
            let next_id: i64 = conn
                .query_row_map("SELECT COALESCE(MAX(id), 0) + 1 FROM agents", &[], |row| {
                    row.get_typed(0)
                })
                .expect("next agent id");
            conn.execute_compat(
                "INSERT INTO agents (id, slug, name, version, kind, created_at, updated_at)
                 VALUES (?1, 'codex', 'Codex', 'test', 'agent', 0, 0)",
                coding_agent_search::franken_sync::params![next_id],
            )
            .expect("insert codex agent");
            next_id
        }
    };
    let missing_source_str = missing_source.to_string_lossy().into_owned();
    conn.execute_compat(
        "INSERT INTO conversations (agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (?1, 'local', 'missing-codex-session', 'missing upstream fixture', ?2, 1700000000000)",
        coding_agent_search::franken_sync::params![agent_id, missing_source_str.as_str()],
    )
    .expect("insert conversation");
    drop(conn);

    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");

    assert!(
        out.status.success(),
        "cass doctor --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    let inventory = &payload["source_inventory"];

    assert_eq!(
        inventory["missing_current_source_count"].as_u64(),
        Some(1),
        "missing upstream local source should be reported as coverage risk: {inventory:#}"
    );
    assert_eq!(inventory["provider_counts"]["codex"].as_u64(), Some(1));
    assert!(
        inventory["notes"]
            .as_array()
            .expect("source_inventory notes")
            .iter()
            .any(|note| note
                .as_str()
                .is_some_and(|text| text.contains("archive database"))),
        "doctor should explain that missing upstream files do not imply archive data loss: {inventory:#}"
    );

    let source_inventory_check = payload["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["name"].as_str() == Some("source_inventory"))
        .expect("source_inventory check");
    assert_eq!(source_inventory_check["status"].as_str(), Some("warn"));
    assert!(
        source_inventory_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("Source coverage risk")),
        "source_inventory check should name this as coverage risk: {source_inventory_check:#}"
    );
    let source_authority = &payload["source_authority"];
    assert_eq!(
        source_authority["coverage_delta"]["missing_current_source_count"].as_u64(),
        Some(1),
        "source authority report should carry the coverage delta for pruned upstream sources"
    );
    assert!(
        source_authority["rejected_authorities"]
            .as_array()
            .expect("rejected authorities")
            .iter()
            .any(
                |candidate| candidate["authority"].as_str() == Some("live_upstream_source")
                    && candidate["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("incomplete")
                    && candidate["evidence"]
                        .as_array()
                        .is_some_and(|evidence| evidence
                            .iter()
                            .any(|entry| entry.as_str()
                                == Some("coverage-shrinks-relative-to-archive")))
            ),
        "live upstream source should be rejected with stable reason/evidence: {source_authority:#}"
    );
    let backfill = &payload["raw_mirror_backfill"];
    assert_eq!(backfill["status"].as_str(), Some("warn"));
    assert_eq!(backfill["source_missing_count"].as_u64(), Some(1));
    assert_eq!(backfill["db_projection_only_count"].as_u64(), Some(1));
    assert_eq!(backfill["external_source_mutation_count"].as_u64(), Some(0));
    assert_eq!(
        backfill["read_only_external_source_dirs"].as_bool(),
        Some(true)
    );
    let receipt = backfill["receipts"]
        .as_array()
        .expect("backfill receipts")
        .iter()
        .find(|receipt| receipt["action"].as_str() == Some("source_missing_db_projection_only"))
        .expect("missing-source backfill receipt");
    assert_eq!(receipt["source_missing"].as_bool(), Some(true));
    assert_eq!(receipt["db_projection_only"].as_bool(), Some(true));
    assert_eq!(receipt["raw_source_captured"].as_bool(), Some(false));
    assert_eq!(receipt["parse_loss_unknown"].as_bool(), Some(true));
    assert_eq!(
        receipt["redacted_source_path"].as_str(),
        Some("[external]/pruned-session.jsonl")
    );
    assert!(
        receipt.get("source_path").is_none(),
        "backfill receipt must not expose exact provider source paths: {receipt:#}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(&missing_source.display().to_string()),
        "doctor JSON must not leak the exact missing source path"
    );
    let coverage = &payload["coverage_summary"];
    assert_eq!(coverage["archive_conversation_count"].as_u64(), Some(1));
    assert_eq!(coverage["missing_current_source_count"].as_u64(), Some(1));
    assert_eq!(coverage["db_without_raw_mirror_count"].as_u64(), Some(1));
    assert_eq!(coverage["db_projection_only_count"].as_u64(), Some(1));
    assert_eq!(coverage["sole_copy_candidate_count"].as_u64(), Some(1));
    assert_eq!(
        coverage["coverage_reducing_live_source_rebuild_refused"].as_bool(),
        Some(true),
        "doctor should refuse live-source rebuilds that would shrink archive coverage: {coverage:#}"
    );
    assert_eq!(
        payload["coverage_risk"]["status"].as_str(),
        Some("sole_copy_risk")
    );
    assert_eq!(
        payload["coverage_risk"]["sole_copy_warning_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        payload["coverage_risk"]["db_without_raw_mirror_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        payload["coverage_risk"]["mirror_without_db_link_count"].as_u64(),
        Some(0)
    );
    let sole_copy_warning = payload["sole_copy_warnings"]
        .as_array()
        .expect("sole copy warnings")
        .first()
        .expect("one sole-copy warning");
    assert_eq!(
        sole_copy_warning["redacted_source_path"].as_str(),
        Some("[external]/pruned-session.jsonl")
    );
    assert_eq!(
        sole_copy_warning["db_projection_only"].as_bool(),
        Some(true)
    );
    assert_eq!(
        sole_copy_warning["raw_source_captured"].as_bool(),
        Some(false)
    );
    assert!(
        sole_copy_warning.get("source_path").is_none(),
        "sole-copy warnings must not expose exact provider source paths: {sole_copy_warning:#}"
    );
    let source_coverage_check = payload["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["name"].as_str() == Some("source_coverage"))
        .expect("source_coverage check");
    assert_eq!(source_coverage_check["status"].as_str(), Some("warn"));
    assert!(
        source_coverage_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("sole-copy")),
        "source coverage check should explicitly name sole-copy risk: {source_coverage_check:#}"
    );
    let incidents = payload["incidents"].as_array().expect("incidents array");
    assert!(
        !incidents.is_empty(),
        "doctor should group coverage symptoms into root-cause incidents: {payload:#}"
    );
    assert_eq!(
        payload["primary_incident_id"].as_str(),
        incidents[0]["incident_id"].as_str()
    );
    assert_eq!(
        incidents[0]["root_cause_kind"].as_str(),
        Some("mirror-missing-with-db-sole-copy"),
        "missing upstream source without raw mirror should become one archive-preserving incident: {incidents:#?}"
    );
    assert!(
        incidents[0]["evidence_check_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some("source_coverage"))),
        "incident should point back to the source_coverage check: {incidents:#?}"
    );
    assert!(
        incidents[0]["blocked_actions"]
            .as_array()
            .is_some_and(|actions| actions
                .iter()
                .any(|action| action.as_str() == Some("source-only-rebuild"))),
        "incident should block source-only rebuilds that would shrink coverage: {incidents:#?}"
    );

    let status_out = cass_cmd(test_home)
        .args([
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass status --json");
    assert!(
        status_out.status.success(),
        "cass status --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_payload: Value = serde_json::from_slice(&status_out.stdout).expect("status json");
    assert_eq!(
        status_payload["coverage_risk"]["status"].as_str(),
        Some("unchecked_fast_health"),
        "status should keep coverage bounded and route deep analysis to doctor: {status_payload:#}"
    );
    assert_eq!(
        status_payload["doctor_summary"]["archive_coverage_state"].as_str(),
        Some("not_checked"),
        "status doctor_summary should not claim checked archive coverage: {status_payload:#}"
    );
    assert_eq!(
        status_payload["doctor_summary"]["coverage_source"]["status"].as_str(),
        Some("not_checked"),
        "status doctor_summary should label bounded coverage provenance: {status_payload:#}"
    );
    assert_eq!(
        status_payload["doctor_summary"]["coverage_source"]["source"].as_str(),
        Some("status-fast-state"),
        "status doctor_summary should explain that deep coverage was not collected inline: {status_payload:#}"
    );
    assert_eq!(
        status_payload["doctor_summary"]["doctor_check_recommended"].as_bool(),
        Some(true),
        "unchecked status coverage should route operators toward doctor inspection: {status_payload:#}"
    );
    assert_eq!(
        status_payload["doctor_summary"]["repair_recommended"].as_bool(),
        Some(false),
        "status must not claim repair is needed without doctor coverage evidence: {status_payload:#}"
    );
    assert!(
        status_payload["doctor_summary"]["quarantine_summary"].is_object(),
        "status doctor_summary should reuse the status quarantine summary instead of omitting cleanup context: {status_payload:#}"
    );

    let health_out = cass_cmd(test_home)
        .args([
            "health",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass health --json");
    assert!(
        !health_out.stdout.is_empty(),
        "cass health --json should emit JSON even if health exits non-zero: stderr={}",
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health_payload: Value = serde_json::from_slice(&health_out.stdout).expect("health json");
    assert_eq!(
        health_payload["coverage_risk"]["status"].as_str(),
        Some("unchecked_fast_health"),
        "health stays fast and points callers at doctor for expensive coverage analysis"
    );
    assert!(
        health_payload["coverage_risk"]["recommended_action"]
            .as_str()
            .is_some_and(|text| text.contains("cass doctor --json")),
        "health coverage risk should tell operators where to get the full ledger: {health_payload:#}"
    );
    assert_eq!(
        health_payload["doctor_summary"]["archive_coverage_state"].as_str(),
        Some("not_checked"),
        "health must stay fast and explicitly mark archive coverage as not checked: {health_payload:#}"
    );
    assert_eq!(
        health_payload["doctor_summary"]["coverage_source"]["source"].as_str(),
        Some("health-fast-state"),
        "health doctor_summary should identify its fast-path provenance: {health_payload:#}"
    );
    assert_eq!(
        health_payload["doctor_summary"]["coverage_source"]["status"].as_str(),
        Some("not_checked"),
        "health doctor_summary should not imply doctor coverage collectors ran: {health_payload:#}"
    );
    assert_eq!(
        health_payload["doctor_summary"]["quarantine_summary"],
        Value::Null,
        "health should not run quarantine cleanup inventory while serving the fast readiness surface"
    );
}

#[test]
fn doctor_fix_backfills_legacy_raw_mirror_metadata_without_touching_provider_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let session_dir = test_home.join(".codex/sessions/project");
    fs::create_dir_all(&session_dir).expect("session dir");
    let live_source = session_dir.join("live-session.jsonl");
    let changed_source = session_dir.join("changed-session.jsonl");
    let live_bytes = b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"live source\"}\n";
    let old_changed_bytes =
        b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"old raw evidence\"}\n";
    let current_changed_bytes =
        b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"changed live source\"}\n";
    fs::write(&live_source, live_bytes).expect("write live source");
    fs::write(&changed_source, current_changed_bytes).expect("write changed source");

    let _unlinked_manifest = write_raw_mirror_fixture_with_db_links(
        &data_dir,
        "codex",
        "local",
        "local",
        &changed_source,
        old_changed_bytes,
        json!([]),
    );

    let db_path = data_dir.join("agent_search.db");
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open db");
    let agent_id = ensure_codex_agent(&conn);
    let live_source_str = live_source.to_string_lossy().into_owned();
    let changed_source_str = changed_source.to_string_lossy().into_owned();
    conn.execute_compat(
        "INSERT INTO conversations (id, agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (101, ?1, 'local', 'live-backfill', 'live backfill', ?2, 1700000000000)",
        coding_agent_search::franken_sync::params![agent_id, live_source_str.as_str()],
    )
    .expect("insert live conversation");
    conn.execute_compat(
        "INSERT INTO conversations (id, agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (102, ?1, 'local', 'changed-backfill', 'changed backfill', ?2, 1700000001000)",
        coding_agent_search::franken_sync::params![agent_id, changed_source_str.as_str()],
    )
    .expect("insert changed conversation");
    for (conversation_id, content) in [
        (101_i64, "live archived message"),
        (102_i64, "changed archived message"),
    ] {
        conn.execute_compat(
            "INSERT INTO messages (conversation_id, idx, role, content)
             VALUES (?1, 0, 'user', ?2)",
            coding_agent_search::franken_sync::params![conversation_id, content],
        )
        .expect("insert message");
    }
    drop(conn);

    let read_only = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");
    assert!(
        read_only.status.success(),
        "read-only doctor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&read_only.stdout),
        String::from_utf8_lossy(&read_only.stderr)
    );
    let read_only_payload: Value =
        serde_json::from_slice(&read_only.stdout).expect("read-only doctor json");
    assert_eq!(
        read_only_payload["raw_mirror_backfill"]["status"].as_str(),
        Some("planned")
    );
    assert_eq!(
        read_only_payload["raw_mirror_backfill"]["eligible_live_source_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        read_only_payload["raw_mirror_backfill"]["existing_raw_manifest_link_count"].as_u64(),
        Some(1)
    );

    let fixed = cass_cmd(test_home)
        .args([
            "doctor",
            "--fix",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --fix --json");
    assert!(
        fixed.status.success(),
        "doctor --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fixed.stdout),
        String::from_utf8_lossy(&fixed.stderr)
    );
    assert_eq!(fs::read(&live_source).expect("live bytes"), live_bytes);
    assert_eq!(
        fs::read(&changed_source).expect("changed bytes"),
        current_changed_bytes
    );
    let fixed_stdout = String::from_utf8_lossy(&fixed.stdout);
    assert!(
        !fixed_stdout.contains(&live_source.display().to_string()),
        "doctor --fix JSON must redact exact live source paths"
    );
    assert!(
        !fixed_stdout.contains(&changed_source.display().to_string()),
        "doctor --fix JSON must redact exact changed source paths"
    );

    let fixed_payload: Value = serde_json::from_slice(&fixed.stdout).expect("fixed doctor json");
    let backfill = &fixed_payload["raw_mirror_backfill"];
    assert_eq!(backfill["status"].as_str(), Some("applied"));
    assert_eq!(
        backfill["forensic_bundle"]["status"].as_str(),
        Some("captured"),
        "raw mirror backfill should capture a forensic bundle before mutating cass raw-mirror state"
    );
    assert!(
        backfill["forensic_bundle"]["manifest_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).exists()),
        "raw mirror backfill forensic bundle manifest should exist on disk: {backfill:#}"
    );
    assert_eq!(backfill["captured_live_source_count"].as_u64(), Some(1));
    let mut expected_bundle_reference = backfill["forensic_bundle"].clone();
    assert!(
        !expected_bundle_reference["artifacts"]
            .as_array()
            .expect("full backfill forensic inventory")
            .is_empty(),
        "the report must retain the full pre-mutation inventory"
    );
    expected_bundle_reference["artifacts"] = json!([]);
    let mut referencing_receipts = 0;
    for receipt in backfill["receipts"].as_array().expect("backfill receipts") {
        if receipt["raw_source_captured"].as_bool() == Some(true)
            || receipt["raw_mirror_db_linked"].as_bool() == Some(true)
        {
            referencing_receipts += 1;
            assert_eq!(
                receipt["forensic_bundle"], expected_bundle_reference,
                "each capture/link receipt must reference the bundle without copying its artifact list"
            );
        }
    }
    assert_eq!(referencing_receipts, 2);
    assert_eq!(
        backfill["existing_raw_manifest_link_count"].as_u64(),
        Some(1)
    );
    assert_eq!(backfill["changed_source_hash_count"].as_u64(), Some(1));
    assert_eq!(backfill["external_source_mutation_count"].as_u64(), Some(0));
    assert_eq!(
        fixed_payload["raw_mirror"]["summary"]["manifest_count"].as_u64(),
        Some(2)
    );
    let fixed_coverage = &fixed_payload["coverage_summary"];
    assert_eq!(
        fixed_coverage["archive_conversation_count"].as_u64(),
        Some(2)
    );
    assert_eq!(fixed_coverage["archived_message_count"].as_u64(), Some(2));
    assert_eq!(
        fixed_coverage["raw_mirror_db_link_count"].as_u64(),
        Some(2),
        "post-fix ledger should count both captured and linked raw mirror DB links: {fixed_coverage:#}"
    );
    assert_eq!(
        fixed_coverage["db_without_raw_mirror_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        fixed_coverage["mirror_without_db_link_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        fixed_coverage["visible_current_source_count"].as_u64(),
        Some(2)
    );
    assert_eq!(
        fixed_coverage["coverage_reducing_live_source_rebuild_refused"].as_bool(),
        Some(false)
    );
    assert_eq!(
        fixed_payload["coverage_risk"]["status"].as_str(),
        Some("current_sources_newer_than_archive"),
        "current live files are newer than archived started_at timestamps, so status should remain cautious: {fixed_coverage:#}"
    );
    assert_eq!(
        fixed_payload["coverage_risk"]["db_without_raw_mirror_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        fixed_payload["coverage_risk"]["mirror_without_db_link_count"].as_u64(),
        Some(0)
    );
    assert!(
        fixed_payload["coverage_risk"]["current_source_newer_than_archive_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "risk summary should expose current-source freshness deltas: {fixed_coverage:#}"
    );
    assert!(
        fixed_payload["sole_copy_warnings"]
            .as_array()
            .expect("sole copy warnings")
            .is_empty(),
        "visible upstream files with verified raw mirror links should not create sole-copy warnings"
    );
    let candidate_staging = &fixed_payload["candidate_staging"];
    assert_eq!(
        candidate_staging["latest_build"]["status"].as_str(),
        Some("completed"),
        "doctor --fix should build one isolated candidate after verified mirror coverage is available: {candidate_staging:#}"
    );
    assert_eq!(
        candidate_staging["latest_build"]["live_inventory_unchanged"].as_bool(),
        Some(true),
        "candidate build must prove live archive/index inventories were unchanged: {candidate_staging:#}"
    );
    assert_eq!(
        candidate_staging["latest_build"]["candidate_conversation_count"].as_u64(),
        Some(2)
    );
    assert_eq!(
        candidate_staging["latest_build"]["candidate_message_count"].as_u64(),
        Some(2)
    );
    let coverage_gate = &candidate_staging["latest_build"]["coverage_gate"];
    assert_eq!(coverage_gate["status"].as_str(), Some("pass"));
    assert_eq!(coverage_gate["promote_allowed"].as_bool(), Some(true));
    assert_eq!(coverage_gate["safe_to_inspect"].as_bool(), Some(true));
    assert_eq!(coverage_gate["conversation_delta"].as_i64(), Some(0));
    assert_eq!(coverage_gate["message_delta"].as_i64(), Some(0));
    assert_eq!(
        coverage_gate["selected_authority"].as_str(),
        Some("canonical_archive_db")
    );
    let candidate_manifest_path = candidate_staging["latest_build"]["manifest_path"]
        .as_str()
        .expect("candidate manifest path");
    assert!(
        Path::new(candidate_manifest_path).exists(),
        "candidate manifest should exist on disk: {candidate_staging:#}"
    );
    let candidate_manifest: Value = serde_json::from_slice(
        &fs::read(candidate_manifest_path).expect("read candidate manifest"),
    )
    .expect("candidate manifest json");
    assert_eq!(
        candidate_manifest["coverage_gate"]["promote_allowed"].as_bool(),
        Some(true),
        "candidate manifest should persist the same promotion gate evidence as robot output"
    );
    assert!(
        candidate_staging["latest_build"]["checksum_count"]
            .as_u64()
            .unwrap_or_default()
            >= 4,
        "candidate should record checksums for DB, logs, and index metadata: {candidate_staging:#}"
    );
    assert_eq!(
        candidate_staging["latest_build"]["parse_error_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        candidate_staging["completed_candidate_count"].as_u64(),
        Some(1)
    );
    let candidate_check = fixed_payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("candidate_staging"))
        .expect("candidate_staging check");
    assert_eq!(candidate_check["status"].as_str(), Some("pass"));
    assert_eq!(candidate_check["fix_applied"].as_bool(), Some(true));
    let expected_changed_live_hash = blake3::hash(current_changed_bytes).to_hex().to_string();
    assert!(
        backfill["receipts"]
            .as_array()
            .expect("receipts")
            .iter()
            .any(
                |receipt| receipt["action"].as_str() == Some("captured_live_source")
                    && receipt["raw_source_captured"].as_bool() == Some(true)
                    && receipt["raw_mirror_db_linked"].as_bool() == Some(true)
                    && receipt["parse_loss_unknown"].as_bool() == Some(true)
                    && receipt["forensic_bundle"]["status"].as_str() == Some("captured")
            ),
        "live source should be captured with explicit after-the-fact provenance: {backfill:#}"
    );
    assert!(
        backfill["receipts"]
            .as_array()
            .expect("receipts")
            .iter()
            .any(|receipt| receipt["action"].as_str()
                == Some("linked_existing_raw_manifest_live_source_changed")
                && receipt["raw_source_captured"].as_bool() == Some(true)
                && receipt["raw_mirror_db_linked"].as_bool() == Some(true)
                && receipt["source_stat_snapshot"]["content_blake3"].as_str()
                    == Some(expected_changed_live_hash.as_str())),
        "changed source should link existing raw evidence and flag the live hash change: {backfill:#}"
    );

    let second = cass_cmd(test_home)
        .args([
            "doctor",
            "--fix",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("rerun cass doctor --fix --json");
    assert!(
        second.status.success(),
        "second doctor --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let second_payload: Value = serde_json::from_slice(&second.stdout).expect("second doctor json");
    assert_eq!(
        second_payload["raw_mirror_backfill"]["status"].as_str(),
        Some("warn"),
        "idempotent rerun should keep reporting changed live-source evidence without applying new backfill actions"
    );
    assert_eq!(
        second_payload["raw_mirror_backfill"]["captured_live_source_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        second_payload["raw_mirror_backfill"]["existing_raw_manifest_link_count"].as_u64(),
        Some(0)
    );
    assert_eq!(
        second_payload["raw_mirror_backfill"]["already_raw_source_captured_count"].as_u64(),
        Some(2)
    );
    assert_eq!(
        second_payload["raw_mirror"]["summary"]["manifest_count"].as_u64(),
        Some(2),
        "idempotent rerun must not duplicate raw mirror manifests"
    );
    assert_eq!(
        second_payload["candidate_staging"]["completed_candidate_count"].as_u64(),
        Some(1),
        "idempotent rerun should not create duplicate candidates when an inspectable completed candidate already exists"
    );
    assert!(
        second_payload["candidate_staging"]["latest_build"].is_null(),
        "idempotent rerun should report existing candidates instead of building another one"
    );
}

#[test]
fn doctor_fix_refuses_lower_coverage_candidate_with_gate_details() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let session_dir = test_home.join(".codex/sessions/coverage-gate");
    fs::create_dir_all(&session_dir).expect("create session dir");
    let live_source = session_dir.join("live-session.jsonl");
    let live_bytes = b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"coverage gate\"}\n";
    fs::write(&live_source, live_bytes).expect("write live source");

    let db_path = data_dir.join("agent_search.db");
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open db");
    let agent_id = ensure_codex_agent(&conn);
    let live_source_str = live_source.to_string_lossy().into_owned();
    conn.execute_compat(
        "INSERT INTO conversations (id, agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (201, ?1, 'local', 'coverage-gate-live', 'coverage gate live', ?2, 1700000000000)",
        coding_agent_search::franken_sync::params![agent_id, live_source_str.as_str()],
    )
    .expect("insert live conversation");
    conn.execute_compat(
        "INSERT INTO messages (conversation_id, idx, role, content)
         VALUES (201, 0, 'user', 'coverage gate archived message')",
        coding_agent_search::franken_sync::params![],
    )
    .expect("insert message");
    drop(conn);

    let out = cass_cmd(test_home)
        .env(
            "CASS_TEST_DOCTOR_COVERAGE_GATE_FAULT",
            "candidate_message_loss",
        )
        .args([
            "doctor",
            "--fix",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --fix --json with coverage gate fault");
    assert!(
        !out.status.success(),
        "coverage-reducing candidate should be refused: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&live_source).expect("live bytes"), live_bytes);
    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    let latest_build = &payload["candidate_staging"]["latest_build"];
    assert_eq!(latest_build["status"].as_str(), Some("blocked"));
    let coverage_gate = &latest_build["coverage_gate"];
    assert_eq!(coverage_gate["status"].as_str(), Some("blocked"));
    assert_eq!(coverage_gate["promote_allowed"].as_bool(), Some(false));
    assert_eq!(coverage_gate["safe_to_inspect"].as_bool(), Some(true));
    assert_eq!(coverage_gate["candidate_message_count"].as_u64(), Some(0));
    assert_eq!(coverage_gate["message_delta"].as_i64(), Some(-1));
    assert!(
        coverage_gate["blocking_reasons"]
            .as_array()
            .expect("blocking reasons")
            .iter()
            .any(|reason| reason
                .as_str()
                .is_some_and(|text| text.contains("archived message"))),
        "gate should explain the exact canonical coverage loss: {coverage_gate:#}"
    );
    let manifest_path = latest_build["manifest_path"]
        .as_str()
        .expect("candidate manifest path");
    let manifest: Value = serde_json::from_slice(&fs::read(manifest_path).expect("read manifest"))
        .expect("manifest json");
    assert_eq!(
        manifest["coverage_gate"]["promote_allowed"].as_bool(),
        Some(false),
        "manifest should retain blocked coverage-gate evidence for future repair/reconstruct/restore promotion decisions"
    );
    let checks = payload["checks"].as_array().expect("checks");
    assert!(
        checks.iter().any(
            |check| check["name"].as_str() == Some("coverage_comparison_gate")
                && check["status"].as_str() == Some("fail")
        ),
        "doctor output should include a dedicated coverage gate failure check: {checks:#?}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(&live_source.display().to_string()),
        "coverage gate JSON must not leak exact source paths"
    );
}

#[test]
fn doctor_json_verifies_raw_mirror_after_upstream_source_is_pruned() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let missing_source = test_home.join(".codex/sessions/secret-project/pruned-session.jsonl");
    let mirrored_bytes =
        b"{\"type\":\"message\",\"role\":\"user\",\"content\":\"RAW_MIRROR_SECRET_PROMPT\"}\n";
    let manifest = write_raw_mirror_fixture(
        &data_dir,
        "codex",
        "local",
        "local",
        &missing_source,
        mirrored_bytes,
    );

    let db_path = data_dir.join("agent_search.db");
    let conn = FrankenConnection::open(db_path.to_string_lossy().into_owned()).expect("open db");
    let agent_id: i64 = conn
        .query_row_map(
            "SELECT id FROM agents WHERE slug = 'codex' LIMIT 1",
            &[],
            |row: &coding_agent_search::franken_sync::Row| row.get_typed(0),
        )
        .or_else(|_| {
            let next_id: i64 =
                conn.query_row_map("SELECT COALESCE(MAX(id), 0) + 1 FROM agents", &[], |row| {
                    row.get_typed(0)
                })?;
            conn.execute_compat(
                "INSERT INTO agents (id, slug, name, version, kind, created_at, updated_at)
                 VALUES (?1, 'codex', 'Codex', 'test', 'agent', 0, 0)",
                coding_agent_search::franken_sync::params![next_id],
            )?;
            Ok::<i64, coding_agent_search::franken_sync::FrankenError>(next_id)
        })
        .expect("codex agent id");
    let missing_source_str = missing_source.to_string_lossy().into_owned();
    conn.execute_compat(
        "INSERT INTO conversations (agent_id, source_id, external_id, title, source_path, started_at)
         VALUES (?1, 'local', 'raw-mirrored-missing-source', 'raw mirrored fixture', ?2, 1700000000000)",
        coding_agent_search::franken_sync::params![agent_id, missing_source_str.as_str()],
    )
    .expect("insert conversation");
    drop(conn);

    assert!(
        !missing_source.exists(),
        "fixture precondition: upstream source must be absent before doctor runs"
    );
    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");

    assert!(
        out.status.success(),
        "cass doctor --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !missing_source.exists(),
        "doctor must verify mirror evidence without recreating the pruned upstream path"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("RAW_MIRROR_SECRET_PROMPT"),
        "default doctor robot JSON must not contain raw mirrored session bytes"
    );
    assert!(
        !stdout.contains(&missing_source.display().to_string()),
        "default doctor robot JSON must not contain exact raw source paths"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    let raw_mirror = &payload["raw_mirror"];
    assert_eq!(raw_mirror["status"].as_str(), Some("verified"));
    assert_eq!(
        raw_mirror["sensitive_paths_included"].as_bool(),
        Some(false)
    );
    assert_eq!(raw_mirror["raw_content_included"].as_bool(), Some(false));
    assert!(
        raw_mirror.get("root_path").is_none(),
        "raw mirror exact root path should not serialize in default robot JSON: {raw_mirror:#}"
    );
    assert_eq!(raw_mirror["summary"]["manifest_count"].as_u64(), Some(1));
    assert_eq!(
        raw_mirror["summary"]["verified_blob_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        raw_mirror["summary"]["total_blob_bytes"].as_u64(),
        Some(mirrored_bytes.len() as u64)
    );
    assert_eq!(
        raw_mirror["manifests"][0]["manifest_id"].as_str(),
        manifest["manifest_id"].as_str()
    );
    assert_eq!(
        raw_mirror["manifests"][0]["blob_checksum_status"].as_str(),
        Some("matched")
    );
    assert_eq!(
        raw_mirror["manifests"][0]["upstream_path_exists"].as_bool(),
        Some(false)
    );
    assert!(
        raw_mirror["manifests"][0].get("manifest_path").is_none(),
        "exact manifest paths are internal-only in default raw mirror reports"
    );
    assert!(
        raw_mirror["manifests"][0].get("blob_path").is_none(),
        "exact blob paths are internal-only in default raw mirror reports"
    );
    assert!(
        raw_mirror["manifests"][0].get("original_path").is_none(),
        "exact original source paths are internal-only in default raw mirror reports"
    );
    assert_eq!(
        raw_mirror["manifests"][0]["redacted_original_path"].as_str(),
        Some("[external]/pruned-session.jsonl")
    );
    assert_eq!(
        raw_mirror["manifests"][0]["compression"]["state"].as_str(),
        Some("none")
    );
    assert_eq!(
        raw_mirror["manifests"][0]["encryption"]["state"].as_str(),
        Some("none")
    );
    assert_eq!(
        raw_mirror["policy"]["support_bundle_policy"]["default_mode"].as_str(),
        Some("manifest-only")
    );
    assert_eq!(
        raw_mirror["policy"]["support_bundle_policy"]["include_blob_bytes"].as_bool(),
        Some(false)
    );
    assert_eq!(
        raw_mirror["policy"]["public_export_policy"]["pages_exports_include_raw_mirror"].as_bool(),
        Some(false)
    );
    assert_eq!(
        raw_mirror["policy"]["public_export_policy"]["html_exports_include_raw_mirror"].as_bool(),
        Some(false)
    );

    let raw_mirror_check = payload["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["name"].as_str() == Some("raw_mirror"))
        .expect("raw_mirror check");
    assert_eq!(raw_mirror_check["status"].as_str(), Some("pass"));
    assert!(
        raw_mirror_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("Raw mirror verified")),
        "raw_mirror check should report verified evidence: {raw_mirror_check:#}"
    );
    let source_authority = &payload["source_authority"];
    assert_eq!(
        source_authority["selected_authority"].as_str(),
        Some("canonical_archive_db")
    );
    assert!(
        source_authority["selected_authorities"]
            .as_array()
            .expect("selected authorities")
            .iter()
            .any(
                |candidate| candidate["authority"].as_str() == Some("verified_raw_mirror")
                    && candidate["decision"].as_str() == Some("candidate_only")
                    && candidate["checksum_status"].as_str() == Some("matched")
            ),
        "verified raw mirror should be a candidate-only authority after upstream pruning: {source_authority:#}"
    );
    assert_eq!(
        source_authority["coverage_delta"]["raw_mirror_db_link_count"].as_u64(),
        Some(1)
    );
    assert_eq!(
        source_authority["checksum_evidence"]["summary_status"].as_str(),
        Some("matched")
    );
    let coverage = &payload["coverage_summary"];
    assert_eq!(coverage["archive_conversation_count"].as_u64(), Some(1));
    assert_eq!(coverage["raw_mirror_db_link_count"].as_u64(), Some(1));
    assert_eq!(coverage["missing_current_source_count"].as_u64(), Some(1));
    assert_eq!(coverage["db_without_raw_mirror_count"].as_u64(), Some(0));
    assert_eq!(coverage["sole_copy_candidate_count"].as_u64(), Some(1));
    assert_eq!(
        coverage["confidence_tier"].as_str(),
        Some("sole_copy_verified_raw_mirror")
    );
    assert_eq!(
        payload["coverage_risk"]["status"].as_str(),
        Some("sole_copy_risk")
    );
    let incidents = payload["incidents"].as_array().expect("incidents array");
    assert!(
        !incidents.is_empty(),
        "doctor should report root-cause incidents for pruned-source mirror cases: {payload:#}"
    );
    assert_eq!(
        payload["primary_incident_id"].as_str(),
        incidents[0]["incident_id"].as_str()
    );
    assert_eq!(
        incidents[0]["root_cause_kind"].as_str(),
        Some("source-pruned-with-mirror-intact"),
        "verified mirror evidence should distinguish source pruning from archive loss: {incidents:#?}"
    );
    assert_eq!(incidents[0]["confidence"].as_str(), Some("high"));
    assert!(
        incidents[0]["evidence_check_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some("source_coverage"))),
        "incident should identify the source coverage evidence check: {incidents:#?}"
    );
    let sole_copy_warning = payload["sole_copy_warnings"]
        .as_array()
        .expect("sole copy warnings")
        .first()
        .expect("verified mirror sole-copy warning");
    assert_eq!(
        sole_copy_warning["raw_source_captured"].as_bool(),
        Some(true)
    );
    assert_eq!(
        sole_copy_warning["db_projection_only"].as_bool(),
        Some(false)
    );
    assert_eq!(
        sole_copy_warning["confidence_tier"].as_str(),
        Some("verified_raw_mirror")
    );
}

#[test]
fn doctor_json_does_not_count_quarantined_artifacts_as_reclaimable() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    let quarantined_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined-reclaimable");
    write_quarantined_reclaimable_shard_manifest(&quarantined_dir);
    fs::write(
        quarantined_dir.join("segment-abandoned"),
        b"quarantined abandoned generation bytes",
    )
    .expect("write quarantined generation artifact");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --json");
    assert!(
        out.status.success(),
        "cass doctor --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let quarantine = &payload["quarantine"];
    assert_eq!(
        quarantine["summary"]["cleanup_dry_run_reclaimable_bytes"].as_u64(),
        Some(0),
        "quarantined generations should not contribute to dry-run reclaimable bytes"
    );
    assert_eq!(
        quarantine["summary"]["cleanup_dry_run_reclaim_candidate_count"].as_u64(),
        Some(0),
        "quarantined generations should not create cleanup reclaim candidates"
    );
    assert_eq!(
        quarantine["summary"]["gc_eligible_bytes"].as_u64(),
        Some(0),
        "quarantined generations requiring inspection are retained, not gc eligible"
    );

    let inventories = quarantine["lexical_cleanup_dry_run"]["inventories"]
        .as_array()
        .expect("cleanup inventories");
    let inventory = inventories
        .iter()
        .find(|entry| entry["generation_id"].as_str() == Some("gen-quarantined-reclaimable"))
        .expect("quarantined inventory");
    assert_eq!(
        inventory["disposition"].as_str(),
        Some("quarantined_retained")
    );
    assert_eq!(inventory["reclaimable_bytes"].as_u64(), Some(0));
    assert_eq!(inventory["retained_bytes"].as_u64(), Some(512));
    assert_eq!(
        inventory["shards"][0]["disposition"].as_str(),
        Some("quarantined_retained"),
        "shard-level dry-run JSON should also honor the generation quarantine hold"
    );
    assert_eq!(
        inventory["shards"][0]["reclaimable_bytes"].as_u64(),
        Some(0)
    );
    assert_eq!(inventory["shards"][0]["retained_bytes"].as_u64(), Some(512));
    assert_eq!(
        quarantine["lexical_cleanup_dry_run"]["shard_disposition_summaries"]
            ["quarantined_retained"]["reclaimable_bytes"]
            .as_u64(),
        Some(0),
        "quarantined shard summaries should not expose reclaimable bytes"
    );
    assert!(
        quarantine["lexical_cleanup_dry_run"]["shard_disposition_summaries"]["failed_reclaimable"]
            .is_null(),
        "quarantined shards must not leak into failed_reclaimable summaries"
    );
}

#[test]
fn doctor_cleanup_apply_preserves_pinned_superseded_generation() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    let pinned_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-partly-pinned");
    write_superseded_partly_pinned_manifest(&pinned_dir, "gen-partly-pinned");
    let reclaimable_segment = pinned_dir.join("segment-old");
    fs::write(&reclaimable_segment, b"unpinned superseded bytes")
        .expect("write reclaimable segment");
    let pinned_segment = pinned_dir.join("segment-pinned");
    fs::write(&pinned_segment, b"pinned superseded bytes").expect("write pinned segment");

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    assert!(
        pinned_dir.exists(),
        "cleanup apply must preserve a generation that still contains pinned artifacts"
    );
    assert!(
        reclaimable_segment.exists(),
        "whole-generation cleanup must not remove the unpinned shard while pinned siblings remain"
    );
    assert!(
        pinned_segment.exists(),
        "cleanup apply must preserve pinned shard artifacts"
    );

    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["requested"].as_bool(), Some(true));
    assert_eq!(cleanup["apply_allowed"].as_bool(), Some(true));
    assert_eq!(cleanup["applied"].as_bool(), Some(false));
    assert_eq!(cleanup["before_reclaim_candidate_count"].as_u64(), Some(1));
    assert_eq!(cleanup["after_reclaim_candidate_count"].as_u64(), Some(1));
    assert_eq!(cleanup["before_reclaimable_bytes"].as_u64(), Some(128));
    assert_eq!(cleanup["before_retained_bytes"].as_u64(), Some(256));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(0));
    assert_eq!(cleanup["skipped_asset_count"].as_u64(), Some(1));
    assert!(
        cleanup["warnings"]
            .as_array()
            .expect("cleanup warnings")
            .iter()
            .any(|warning| {
                warning
                    .as_str()
                    .unwrap_or_default()
                    .contains("cleanup apply only prunes whole lexical generations")
            }),
        "cleanup result should explain why the pinned generation was not pruned"
    );

    let before_inventories = cleanup["before_inventory"]["lexical_cleanup_inventories"]
        .as_array()
        .expect("before lexical inventories");
    let pinned_inventory = before_inventories
        .iter()
        .find(|entry| entry["generation_id"].as_str() == Some("gen-partly-pinned"))
        .expect("partly pinned inventory");
    assert_eq!(
        pinned_inventory["disposition"].as_str(),
        Some("superseded_reclaimable")
    );
    assert_eq!(pinned_inventory["reclaimable_bytes"].as_u64(), Some(128));
    assert_eq!(pinned_inventory["retained_bytes"].as_u64(), Some(256));
    assert!(
        pinned_inventory["shards"]
            .as_array()
            .expect("shard inventories")
            .iter()
            .any(|shard| {
                shard["shard_id"].as_str() == Some("shard-pinned")
                    && shard["disposition"].as_str() == Some("pinned_retained")
                    && shard["retained_bytes"].as_u64() == Some(256)
            }),
        "inventory should retain the pinned shard as protected context"
    );

    let actions = cleanup["actions"].as_array().expect("cleanup actions");
    assert_eq!(actions.len(), 1);
    let action = &actions[0];
    assert_eq!(action["artifact_kind"].as_str(), Some("lexical_generation"));
    assert_eq!(action["generation_id"].as_str(), Some("gen-partly-pinned"));
    assert_eq!(
        action["asset_class"].as_str(),
        Some("reclaimable_derived_cache")
    );
    assert_eq!(
        action["safety_classification"].as_str(),
        Some("derived_reclaimable")
    );
    assert_eq!(action["applied"].as_bool(), Some(false));
    assert_eq!(action["skipped"].as_bool(), Some(true));
    assert!(
        action["skip_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("retained_bytes=256"),
        "skip reason should surface the pinned retained byte count"
    );
}

#[test]
fn doctor_cleanup_apply_prunes_safe_derivative_cleanup_candidates() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"old backup bytes")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let superseded_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&superseded_dir, "gen-superseded");
    fs::write(
        superseded_dir.join("segment-old"),
        b"superseded generation bytes",
    )
    .expect("write superseded generation artifact");

    let quarantined_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined");
    write_quarantined_manifest(&quarantined_dir);
    fs::write(
        quarantined_dir.join("segment-a"),
        b"quarantined generation bytes",
    )
    .expect("write quarantined generation artifact");

    let legacy_fix_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "--json",
            "--fix",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run cass doctor --json --fix");
    assert!(
        !legacy_fix_out.stdout.is_empty(),
        "legacy --fix should still emit JSON while proving it does not enter cleanup: stderr={}",
        String::from_utf8_lossy(&legacy_fix_out.stderr)
    );
    let legacy_payload: Value =
        serde_json::from_slice(&legacy_fix_out.stdout).expect("valid legacy doctor JSON");
    assert!(
        legacy_payload.get("cleanup_apply").is_none(),
        "legacy --fix must not enter fingerprinted cleanup apply: {legacy_payload:#}"
    );
    assert!(
        older_backup.exists(),
        "legacy --fix must not prune retained publish backups without cleanup fingerprint approval"
    );
    assert!(
        superseded_dir.exists(),
        "legacy --fix must not prune superseded generations without cleanup fingerprint approval"
    );

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    let run_id = payload["cleanup_apply"]["journal_run_id"]
        .as_str()
        .expect("cleanup run");
    let journal = data_dir
        .join("doctor/runs")
        .join(run_id)
        .join("actions.jsonl");
    let records = fs::read_to_string(journal)
        .expect("cleanup journal")
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()
        .expect("records");
    let [start, first, first_done, second, second_done, end]: &[Value; 6] = records
        .as_slice()
        .try_into()
        .expect("expected exactly two journalled targets");
    assert_eq!(start["kind"], "run-started");
    assert_eq!(end["kind"], "run-ended");
    assert_ne!(first["action_id"], second["action_id"]);
    for (intent, done, expected) in [
        (first, first_done, &older_backup),
        (second, second_done, &superseded_dir),
    ] {
        assert_eq!(intent["kind"], "cleanup-intent");
        assert_eq!(intent["operation_id"], fingerprint);
        assert_eq!(intent["path"], expected.to_str().expect("fixture path"));
        assert_eq!(done["kind"], "mutation");
        assert_eq!(done["path"], intent["path"]);
        assert_eq!(done["fm_id"], intent["operation_id"]);
        assert_eq!(done["started_at_ms"], intent["started_at_ms"]);
    }

    assert!(
        !older_backup.exists(),
        "older retained publish backup outside cap should be pruned"
    );
    assert!(
        newer_backup.exists(),
        "newest retained publish backup should remain protected"
    );
    assert!(
        !superseded_dir.exists(),
        "fully reclaimable superseded lexical generation should be pruned"
    );
    assert!(
        quarantined_dir.exists(),
        "quarantined lexical generation must remain for inspection"
    );

    assert_eq!(payload["auto_fix_applied"].as_bool(), Some(true));
    assert!(
        payload["auto_fix_actions"]
            .as_array()
            .expect("auto fix actions")
            .iter()
            .any(|action| action
                .as_str()
                .unwrap_or_default()
                .contains("Pruned 2 derivative cleanup artifact(s)")),
        "doctor top-level auto_fix_actions should report derivative cleanup"
    );
    assert!(
        payload["issues_fixed"].as_u64().unwrap_or(0) >= 1,
        "doctor should count derivative cleanup as a fixed issue"
    );
    assert_eq!(
        payload["operation_outcome"]["kind"].as_str(),
        Some("fixed"),
        "top-level doctor outcome should report fixed when cleanup apply completes"
    );
    assert_eq!(
        payload["operation_outcome"]["exit_code_kind"].as_str(),
        Some("success")
    );
    let derivative_cleanup = payload["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("derivative_cleanup"))
        .expect("derivative_cleanup check");
    assert_eq!(derivative_cleanup["status"].as_str(), Some("pass"));
    assert_eq!(derivative_cleanup["fix_available"].as_bool(), Some(true));
    assert_eq!(derivative_cleanup["fix_applied"].as_bool(), Some(true));
    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["mode"].as_str(), Some("cleanup_apply"));
    assert_eq!(
        cleanup["approval_requirement"].as_str(),
        Some("approval_fingerprint")
    );
    assert_eq!(cleanup["outcome_kind"].as_str(), Some("applied"));
    assert_eq!(cleanup["operation_outcome"]["kind"].as_str(), Some("fixed"));
    assert_eq!(
        cleanup["operation_outcome"]["artifact_manifest_path"].as_str(),
        Some("cleanup_apply.receipt.artifact_manifest")
    );
    assert_eq!(cleanup["retry_safety"].as_str(), Some("safe_to_retry"));
    assert_eq!(cleanup["requested"].as_bool(), Some(true));
    assert_eq!(cleanup["applied"].as_bool(), Some(true));
    assert_eq!(cleanup["before_reclaim_candidate_count"].as_u64(), Some(1));
    assert_eq!(cleanup["after_reclaim_candidate_count"].as_u64(), Some(0));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(2));
    assert!(
        cleanup["reclaimed_bytes"].as_u64().unwrap_or(0) > 0,
        "apply result should summarize reclaimed bytes"
    );
    let before_inventory = &cleanup["before_inventory"];
    let after_inventory = &cleanup["after_inventory"];
    assert_eq!(
        before_inventory["summary"]["retained_publish_backup_count"].as_u64(),
        Some(2),
        "before inventory should report both retained publish backups"
    );
    assert_eq!(
        after_inventory["summary"]["retained_publish_backup_count"].as_u64(),
        Some(1),
        "after inventory should report the protected retained publish backup that remains"
    );
    assert!(
        before_inventory["retained_publish_backups"]
            .as_array()
            .expect("before retained publish backups")
            .iter()
            .any(|entry| entry["path"]
                .as_str()
                .unwrap_or_default()
                .contains("prior-live-older")),
        "before inventory should include the retained backup that will be pruned"
    );
    assert!(
        !after_inventory["retained_publish_backups"]
            .as_array()
            .expect("after retained publish backups")
            .iter()
            .any(|entry| entry["path"]
                .as_str()
                .unwrap_or_default()
                .contains("prior-live-older")),
        "after inventory should omit the pruned retained backup"
    );
    assert!(
        before_inventory["lexical_cleanup_inventories"]
            .as_array()
            .expect("before lexical inventories")
            .iter()
            .any(|entry| entry["generation_id"].as_str() == Some("gen-superseded")),
        "before inventory should include the superseded generation candidate"
    );
    assert!(
        !after_inventory["lexical_cleanup_inventories"]
            .as_array()
            .expect("after lexical inventories")
            .iter()
            .any(|entry| entry["generation_id"].as_str() == Some("gen-superseded")),
        "after inventory should omit the pruned superseded generation"
    );
    assert_eq!(
        before_inventory["reclaim_candidates"]
            .as_array()
            .expect("before reclaim candidates")
            .len(),
        1,
        "before inventory should expose the generation reclaim candidate"
    );
    assert!(
        after_inventory["reclaim_candidates"]
            .as_array()
            .expect("after reclaim candidates")
            .is_empty(),
        "after inventory should show no remaining reclaim candidates"
    );
    let actions = cleanup["actions"].as_array().expect("cleanup actions");
    let planned_actions = cleanup["planned_actions"]
        .as_array()
        .expect("planned cleanup actions");
    assert_eq!(
        planned_actions.len(),
        actions.len(),
        "cleanup_apply should carry planned_actions alongside applied/skipped action results"
    );
    let receipt = &cleanup["receipt"];
    let mut expected_bundle_reference = cleanup["forensic_bundle"].clone();
    assert!(
        !expected_bundle_reference["artifacts"]
            .as_array()
            .expect("full cleanup forensic inventory")
            .is_empty(),
        "the cleanup result must retain the full pre-mutation inventory"
    );
    expected_bundle_reference["artifacts"] = json!([]);
    for reference in [
        &cleanup["plan"]["forensic_bundle"],
        &receipt["forensic_bundle"],
    ] {
        assert_eq!(reference, &expected_bundle_reference);
    }
    for action in actions {
        assert_eq!(
            action["mutation_receipt"]["forensic_bundle"], expected_bundle_reference,
            "cleanup actions must not duplicate the forensic inventory"
        );
    }
    assert_eq!(
        receipt["receipt_kind"].as_str(),
        Some("doctor_cleanup_apply_v1")
    );
    assert_eq!(receipt["mode"].as_str(), Some("cleanup_apply"));
    assert_eq!(receipt["outcome_kind"].as_str(), Some("applied"));
    assert_eq!(
        cleanup["plan"]["forensic_bundle"]["status"].as_str(),
        Some("captured"),
        "cleanup plan should reference the pre-mutation forensic bundle"
    );
    assert_eq!(
        receipt["forensic_bundle"]["status"].as_str(),
        Some("captured"),
        "cleanup receipt should carry the same captured bundle metadata"
    );
    assert_eq!(
        receipt["forensic_bundle"]["manifest_path"].as_str(),
        cleanup["plan"]["forensic_bundle"]["manifest_path"].as_str(),
        "plan and receipt should agree on the forensic bundle manifest"
    );
    assert!(
        receipt["forensic_bundle"]["sidecar_complete"]
            .as_bool()
            .unwrap_or(false),
        "bundle should prove existing SQLite sidecars were either copied or explicitly recorded"
    );
    assert_eq!(
        receipt["approval_fingerprint"].as_str(),
        cleanup["approval_fingerprint"].as_str()
    );
    assert_eq!(receipt["planned_action_count"].as_u64(), Some(2));
    assert_eq!(receipt["applied_action_count"].as_u64(), Some(2));
    assert_eq!(
        receipt["bytes_pruned"].as_u64(),
        cleanup["reclaimed_bytes"].as_u64()
    );
    assert_eq!(
        receipt["drift_detection_status"].as_str(),
        Some("not_checked")
    );
    assert!(
        receipt["started_at_ms"].as_i64().is_some(),
        "mutating doctor receipt should record a start timestamp"
    );
    assert!(
        receipt["finished_at_ms"].as_i64().is_some(),
        "mutating doctor receipt should record a finish timestamp"
    );
    let plan = cleanup["plan"].as_object().expect("cleanup plan object");
    assert_eq!(
        plan["approval_fingerprint"].as_str(),
        cleanup["approval_fingerprint"].as_str()
    );
    assert_eq!(
        receipt["plan_fingerprint"].as_str(),
        plan["plan_fingerprint"].as_str()
    );
    assert!(
        plan["actions"]
            .as_array()
            .expect("plan actions")
            .iter()
            .all(|action| action["status"].as_str() == Some("planned")),
        "dry-run plan actions should stay planned even when receipt actions applied"
    );
    assert!(
        receipt["actions"]
            .as_array()
            .expect("receipt actions")
            .iter()
            .any(|action| {
                action["status"].as_str() == Some("applied")
                    && action["redacted_target_path"]
                        .as_str()
                        .is_some_and(|path| path.starts_with("[cass-data]/"))
            }),
        "receipt actions should expose applied status and support-bundle redacted paths"
    );
    assert_eq!(
        payload["event_log"]["status"].as_str(),
        Some("embedded_receipt_events"),
        "mutating doctor top-level event_log should link to the cleanup receipt event stream"
    );
    let receipt_event_log = &receipt["event_log"];
    assert_eq!(
        receipt_event_log["status"].as_str(),
        Some("embedded_receipt_events")
    );
    let receipt_events = receipt_event_log["events"]
        .as_array()
        .expect("receipt event log events");
    assert_eq!(
        receipt_events
            .first()
            .and_then(|event| event["phase"].as_str()),
        Some("operation_started")
    );
    assert!(
        receipt_events
            .iter()
            .any(|event| event["phase"].as_str() == Some("action_applied")
                && event["receipt_correlation_id"].as_str() == Some("doctor_cleanup_apply_v1")),
        "receipt event log should correlate applied cleanup actions with the cleanup receipt"
    );
    assert_eq!(
        receipt_event_log["hash_chain_tip"].as_str(),
        receipt_events
            .last()
            .and_then(|event| event["event_id"].as_str())
    );
    assert!(
        actions.iter().any(|action| {
            action["artifact_kind"].as_str() == Some("retained_publish_backup")
                && action["asset_class"].as_str() == Some("retained_publish_backup")
                && action["safety_classification"].as_str() == Some("derived_reclaimable")
                && action["safe_to_gc_allowed"].as_bool() == Some(true)
                && action["applied"].as_bool() == Some(true)
        }),
        "apply result should include retained publish backup prune action"
    );
    assert!(
        actions.iter().any(|action| {
            action["artifact_kind"].as_str() == Some("lexical_generation")
                && action["generation_id"].as_str() == Some("gen-superseded")
                && action["asset_class"].as_str() == Some("reclaimable_derived_cache")
                && action["safety_classification"].as_str() == Some("derived_reclaimable")
                && action["safe_to_gc_allowed"].as_bool() == Some(true)
                && action["applied"].as_bool() == Some(true)
        }),
        "apply result should include superseded generation prune action"
    );
}

#[test]
fn doctor_cleanup_apply_prunes_failed_derived_generation_but_preserves_archive_evidence() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    let failed_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-failed-reclaimable");
    write_failed_reclaimable_manifest(&failed_dir, "gen-failed-reclaimable");
    fs::write(
        failed_dir.join("segment-failed"),
        b"failed derived generation bytes",
    )
    .expect("write failed derived generation artifact");

    let candidate_dir = data_dir
        .join("doctor")
        .join("candidates")
        .join("candidate-completed");
    fs::create_dir_all(&candidate_dir).expect("create completed candidate dir");
    let candidate_db = candidate_dir.join("candidate.db");
    fs::write(&candidate_db, b"candidate archive bytes").expect("write candidate DB evidence");
    let candidate_manifest = candidate_dir.join("manifest.json");
    fs::write(
        &candidate_manifest,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "manifest_kind": "cass_doctor_reconstruct_candidate_v1",
            "candidate_id": "candidate-completed",
            "lifecycle_status": "completed",
            "artifact_count": 1,
            "checksum_set": {
                "candidate.db": "fixture-candidate-db-checksum"
            },
            "selected_authority": "verified_raw_mirror",
            "created_at_ms": 1_733_000_001_000_i64,
            "updated_at_ms": 1_733_000_001_111_i64
        }))
        .expect("candidate manifest JSON"),
    )
    .expect("write completed candidate manifest");

    let raw_mirror_blob = data_dir
        .join("raw-mirror")
        .join("v1")
        .join("blobs")
        .join("aa")
        .join("blob.raw");
    fs::create_dir_all(raw_mirror_blob.parent().expect("raw mirror blob parent"))
        .expect("create raw mirror blob parent");
    fs::write(&raw_mirror_blob, b"raw mirror session bytes").expect("write raw mirror blob");
    let backup_file = data_dir
        .join("backups")
        .join("doctor-backup")
        .join("agent_search.db.bak");
    fs::create_dir_all(backup_file.parent().expect("backup parent")).expect("create backup parent");
    fs::write(&backup_file, b"archive backup bytes").expect("write archive backup");
    let receipt_file = data_dir
        .join("doctor")
        .join("receipts")
        .join("receipt.json");
    fs::create_dir_all(receipt_file.parent().expect("receipt parent"))
        .expect("create receipt parent");
    fs::write(&receipt_file, b"prior repair receipt").expect("write prior repair receipt");
    let support_bundle = data_dir
        .join("doctor")
        .join("support-bundles")
        .join("bundle.json");
    fs::create_dir_all(support_bundle.parent().expect("support bundle parent"))
        .expect("create support bundle parent");
    fs::write(&support_bundle, b"support bundle evidence").expect("write support bundle");
    let sources_config = data_dir.join("sources.toml");
    fs::write(&sources_config, b"# source config").expect("write sources config");
    let bookmarks = data_dir.join("bookmarks.json");
    fs::write(&bookmarks, b"[]").expect("write bookmarks");

    let protected_files = [
        (&candidate_db, b"candidate archive bytes".as_slice()),
        (&raw_mirror_blob, b"raw mirror session bytes".as_slice()),
        (&backup_file, b"archive backup bytes".as_slice()),
        (&receipt_file, b"prior repair receipt".as_slice()),
        (&support_bundle, b"support bundle evidence".as_slice()),
        (&sources_config, b"# source config".as_slice()),
        (&bookmarks, b"[]".as_slice()),
    ];

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    assert_eq!(
        preview["quarantine"]["summary"]["cleanup_dry_run_reclaim_candidate_count"].as_u64(),
        Some(1),
        "preview should identify exactly the failed derived generation as reclaimable: {preview:#}"
    );
    assert!(
        preview["quarantine"]["lexical_cleanup_dry_run"]["inventories"]
            .as_array()
            .expect("preview lexical inventories")
            .iter()
            .any(|entry| {
                entry["generation_id"].as_str() == Some("gen-failed-reclaimable")
                    && entry["disposition"].as_str() == Some("failed_reclaimable")
            }),
        "preview must classify the failed generation as failed_reclaimable: {preview:#}"
    );

    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    assert!(
        !failed_dir.exists(),
        "fingerprint-approved cleanup should prune the failed derived generation"
    );
    for (path, expected_bytes) in protected_files {
        assert!(
            path.exists(),
            "cleanup must preserve precious evidence/config path {}",
            path.display()
        );
        assert_eq!(
            fs::read(path).expect("read protected file"),
            expected_bytes,
            "cleanup must not rewrite precious evidence/config path {}",
            path.display()
        );
    }

    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["requested"].as_bool(), Some(true));
    assert_eq!(cleanup["applied"].as_bool(), Some(true));
    assert_eq!(cleanup["before_reclaim_candidate_count"].as_u64(), Some(1));
    assert_eq!(cleanup["after_reclaim_candidate_count"].as_u64(), Some(0));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(1));
    let actions = cleanup["actions"].as_array().expect("cleanup actions");
    assert_eq!(
        actions.len(),
        1,
        "only the failed derived generation should be acted on: {cleanup:#}"
    );
    let action = &actions[0];
    assert_eq!(action["artifact_kind"].as_str(), Some("lexical_generation"));
    assert_eq!(
        action["generation_id"].as_str(),
        Some("gen-failed-reclaimable")
    );
    assert_eq!(
        action["asset_class"].as_str(),
        Some("reclaimable_derived_cache")
    );
    assert_eq!(
        action["safety_classification"].as_str(),
        Some("derived_reclaimable")
    );
    assert_eq!(action["disposition"].as_str(), Some("failed_reclaimable"));
    assert_eq!(action["safe_to_gc_allowed"].as_bool(), Some(true));
    assert_eq!(action["applied"].as_bool(), Some(true));

    let candidate_staging = &payload["candidate_staging"];
    assert_eq!(
        candidate_staging["total_candidate_count"].as_u64(),
        Some(1),
        "cleanup apply should continue reporting completed candidate evidence: {candidate_staging:#}"
    );
    assert_eq!(
        candidate_staging["completed_candidate_count"].as_u64(),
        Some(1),
        "completed reconstruct candidates are preserved evidence, not cleanup candidates"
    );
    assert!(
        candidate_staging["candidates"]
            .as_array()
            .expect("candidate staging candidates")
            .iter()
            .all(|candidate| {
                candidate["candidate_id"].as_str() == Some("candidate-completed")
                    && candidate["safe_to_delete_automatically"].as_bool() == Some(false)
            }),
        "candidate staging must remain explicitly non-auto-deletable: {candidate_staging:#}"
    );
}

#[test]
fn doctor_cleanup_apply_refuses_mismatched_fingerprint_without_pruning() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"old backup bytes")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let superseded_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&superseded_dir, "gen-superseded");
    fs::write(
        superseded_dir.join("segment-old"),
        b"superseded generation bytes",
    )
    .expect("write superseded generation artifact");

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "cleanup",
            "--yes",
            "--plan-fingerprint",
            "cleanup-v1-stale-fingerprint",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor cleanup with stale fingerprint");
    assert!(
        !out.stdout.is_empty(),
        "cleanup fingerprint refusal should still emit JSON: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        older_backup.exists(),
        "retained backup must remain when cleanup fingerprint mismatches"
    );
    assert!(
        superseded_dir.exists(),
        "superseded generation must remain when cleanup fingerprint mismatches"
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["requested"].as_bool(), Some(true));
    assert_eq!(cleanup["apply_allowed"].as_bool(), Some(false));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(0));
    assert!(
        cleanup["blocker_codes"]
            .as_array()
            .expect("cleanup blocker codes")
            .iter()
            .any(|code| code.as_str() == Some("approval_fingerprint_mismatched")),
        "stale cleanup fingerprint should be branchable without prose parsing: {cleanup:#}"
    );
}

#[test]
fn doctor_cleanup_apply_reports_verification_failed_when_post_repair_probe_fails() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"old backup bytes")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);

    let out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "cleanup",
            "--yes",
            "--plan-fingerprint",
            &fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .env(
            "CASS_TEST_DOCTOR_POST_REPAIR_PROBE_FAULT",
            "archive_db_read_mismatch",
        )
        .output()
        .expect("run cass doctor cleanup apply with forced post-repair probe failure");
    assert!(
        !out.status.success(),
        "doctor cleanup apply must fail when post-repair verification fails: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        payload["operation_outcome"]["kind"].as_str(),
        Some("verification-failed")
    );
    assert_eq!(
        payload["operation_outcome"]["exit_code_kind"].as_str(),
        Some("repair-failure")
    );
    assert_eq!(
        payload["post_repair_probes"]["requested"].as_bool(),
        Some(true)
    );
    assert_eq!(
        payload["post_repair_probes"]["status"].as_str(),
        Some("fail")
    );
    assert_eq!(
        payload["post_repair_probes"]["blocks_success"].as_bool(),
        Some(true)
    );
    assert!(
        payload["post_repair_probes"]["manifest_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).exists()),
        "post-repair probe manifest should be written: {payload:#}"
    );
    let failed_probe = payload["post_repair_probes"]["probes"]
        .as_array()
        .expect("probe array")
        .iter()
        .find(|probe| probe["status"].as_str() == Some("fail"))
        .expect("failed probe");
    assert_eq!(
        failed_probe["probe_id"].as_str(),
        Some("archive-db-rollback-write-read")
    );
    assert!(
        failed_probe["failure_context_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).exists()),
        "failed post-repair probe should write context artifact: {failed_probe:#}"
    );
    let failure_context_path = failed_probe["failure_context_path"]
        .as_str()
        .expect("failure context path");
    let failure_context: Value =
        serde_json::from_slice(&fs::read(failure_context_path).expect("read failure context"))
            .expect("failure context json");
    assert_eq!(
        failure_context["context_kind"].as_str(),
        Some("cass_doctor_post_repair_probe_failure_context")
    );
    assert_eq!(
        failure_context["failed_phase"].as_str(),
        Some("post_repair_probe")
    );
    assert_eq!(
        failure_context["repro"]["safety"].as_str(),
        Some("read-only-redacted-template")
    );
    assert_eq!(
        failure_context["repro"]["mutates_live_archive"].as_bool(),
        Some(false)
    );
    assert_eq!(
        failure_context["repro"]["target"].as_str(),
        Some("[cass-data]")
    );
    assert!(
        failure_context["repro"]["shell_command"]
            .as_str()
            .is_some_and(|command| {
                command.contains("doctor check")
                    && command.contains("--json")
                    && command.contains("[cass-data]")
            }),
        "failure context should include a read-only repro command template: {failure_context:#}"
    );
    assert!(
        !failure_context
            .to_string()
            .contains(test_home.path().to_string_lossy().as_ref()),
        "shareable failure context should not leak temp paths: {failure_context:#}"
    );
    assert!(
        payload["failure_marker_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).exists()),
        "verification failure should leave a durable repair failure marker"
    );
    assert!(
        payload["repair_failure_marker"]["failed_checks"]
            .as_array()
            .expect("failure marker failed checks")
            .iter()
            .any(|check| check
                .as_str()
                .unwrap_or_default()
                .contains("post_repair_probes")),
        "failure marker should name the post-repair probe failure: {payload:#}"
    );
    assert_eq!(
        payload["cleanup_apply"]["receipt"]["forensic_bundle"]["status"].as_str(),
        Some("captured"),
        "original pre-mutation forensic bundle should remain linked from the repair receipt"
    );
    assert!(
        !older_backup.exists(),
        "the cleanup mutation should have happened before the forced post-repair probe failure"
    );
    assert!(
        newer_backup.exists(),
        "retention-protected backup should remain even when post-repair probe fails"
    );
}

#[test]
fn gh607_cleanup_requires_a_writable_journal_before_pruning() {
    let home = tempfile::tempdir().expect("home");
    let data = home.path().join("cass-data");
    seed_healthy_empty_index(home.path(), &data);
    let index = expected_index_dir(&data);
    let target = index
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&target, "gen-superseded");
    fs::write(target.join("segment.idx"), b"retain until journalled").expect("segment");
    let preview = run_doctor_cleanup_preview(home.path(), &data);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    fs::create_dir_all(data.join("doctor")).expect("doctor dir");
    fs::write(data.join("doctor/runs"), b"unavailable").expect("obstruct runs directory");
    let before = doctor_no_write_snapshot(&target);
    let payload = run_doctor_cleanup_apply(home.path(), &data, &fingerprint);
    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["applied"], false);
    assert_eq!(cleanup["apply_allowed"], false);
    assert_eq!(cleanup["pruned_asset_count"], 0);
    assert_eq!(cleanup["outcome_kind"], "blocked");
    assert!(
        cleanup["journal_error"]
            .as_str()
            .is_some_and(|msg| msg.contains("run-started"))
    );
    assert!(!before.is_empty());
    assert_eq!(doctor_no_write_snapshot(&target), before);
}

#[test]
fn gh607_legacy_prune_refuses_undo_even_if_the_directory_reappears() {
    let home = tempfile::tempdir().expect("home");
    let data = home.path().join("cass-data");
    let run = "2026-10-30T00-00-00Z__123abc";
    let dir = data.join("doctor/runs").join(run);
    fs::create_dir_all(&dir).expect("run dir");
    let target = data.join("generation");
    let start = json!({"kind":"run-started","run_id":run,"mode":"cleanup-apply","schema_version":1,"target_sha":"test","started_at_ms":1});
    let prune = json!({"kind":"mutation","run_id":run,"fm_id":"plan","path":target,
        "op":"prune-cleanup-target","before_blake3":null,"after_blake3":null,"started_at_ms":2,"ended_at_ms":3});
    fs::write(dir.join("actions.jsonl"), format!("{start}\n{prune}\n")).expect("legacy journal");
    let invoke = |flag: &str| {
        cass_cmd(home.path())
            .args(["doctor", flag, run, "--json", "--data-dir"])
            .arg(&data)
            .output()
            .expect("doctor reader")
    };
    for status in ["still-absent", "appeared-after-delete"] {
        if status == "appeared-after-delete" {
            fs::create_dir(&target).expect("replacement");
        }
        let before = doctor_no_write_snapshot(&data);
        let output = invoke("--diff");
        assert!(output.status.success());
        let diff: Value = serde_json::from_slice(&output.stdout).expect("diff");
        assert_eq!(diff["entries"][0]["status"], status);
        assert_eq!(diff["entries"][0]["reversible"], false);
        assert_eq!(
            diff["next_command"],
            format!("cass doctor --explain {run} --json")
        );
        assert_eq!(invoke("--undo").status.code(), Some(4));
        assert_eq!(before, doctor_no_write_snapshot(&data));
    }
}

#[test]
fn gh607_undo_and_diff_refuse_invalid_journals_before_effects() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let data = home.path().join("cass-data");
    let runs = data.join("doctor/runs");
    let control = "2026-10-30T00-00-00Z__123abc";
    let start_only = "2026-10-30T00-00-01Z__123abc";
    let torn = "2026-10-30T00-00-02Z__123abc";
    let foreign = "2026-10-30T00-00-03Z__123abc";
    let mixed = "2026-10-30T00-00-04Z__123abc";
    let missing = "2026-10-30T00-00-05Z__123abc";
    fs::create_dir_all(runs.join(missing))?;
    let target = data.join("new-file");
    let payload = b"preserve this independent write";
    fs::write(&target, payload)?;
    for id in [control, start_only, torn, foreign, mixed] {
        let dir = runs.join(id);
        fs::create_dir(&dir)?;
        let mut file = fs::File::create_new(dir.join("actions.jsonl"))?;
        let start = json!({"kind":"run-started","run_id":id,"mode":"fix",
            "schema_version":2,"target_sha":"test","started_at_ms":1});
        writeln!(file, "{start}")?;
        if id == torn {
            file.write_all(b"{\"kind\":")?;
        } else if id == mixed || id == foreign {
            // In reverse order the write comes first. A late refusal of
            // the rename would already have quarantined the new file.
            let op = |run: &str, op: &str, path: &Path| {
                json!({"kind":"mutation","run_id":run,"op":op,"fm_id":"test",
                    "path":path,"before_blake3":null,"after_blake3":blake3::hash(payload).to_hex().as_str(),
                    "started_at_ms":2,"ended_at_ms":3})
            };
            if id == mixed {
                writeln!(file, "{}", op(id, "rename", &data.join("moved")))?;
            }
            let owner = if id == foreign { control } else { id };
            writeln!(file, "{}", op(owner, "write", &target))?;
        } else if id == control {
            let end = json!({"kind":"run-ended","run_id":id,"exit_code":0,
                "exit_code_kind":"success","ended_at_ms":4});
            writeln!(file, "{end}")?;
        }
        file.sync_all()?;
    }
    let before = doctor_no_write_snapshot(&data);
    let invoke = |opt: &str, arg: &str, code: i32, kind: Option<&str>| -> anyhow::Result<Value> {
        let started = std::time::Instant::now();
        let out = cass_cmd(home.path())
            .args(["doctor", opt, arg, "--json", "--data-dir"])
            .arg(&data)
            .output()?;
        let result = if out.stdout.is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
        let value: Value = serde_json::from_slice(result)?;
        eprintln!(
            "{}",
            json!({"command":opt,"run":arg,"elapsed_ms":started.elapsed().as_millis(),
                "exit":out.status.code(),"kind":test_error_kind(&value)})
        );
        anyhow::ensure!(
            out.status.code() == Some(code),
            "wrong exit for {opt} {arg}"
        );
        anyhow::ensure!(
            test_error_kind(&value) == kind,
            "wrong kind for {opt} {arg}"
        );
        anyhow::ensure!(doctor_no_write_snapshot(&data) == before, "changed data");
        Ok(value)
    };
    let valid = format!("{control}..{control}");
    let diff = invoke("--diff", &valid, 0, Some("diff-run-to-run"))?;
    anyhow::ensure!(diff["summary"]["added"] == 0);
    let compare = |id: &str| -> anyhow::Result<()> {
        let pair = format!("{control}..{id}");
        invoke("--diff", &pair, 5, Some("data-corruption"))?;
        invoke("--undo", id, 5, Some("data-corruption"))?;
        Ok(())
    };
    compare(torn)?;
    compare(foreign)?;
    compare(missing)?;
    let single = invoke("--diff", foreign, 0, Some("diff"))?;
    anyhow::ensure!(single["summary"]["total_mutations"] == 0);
    anyhow::ensure!(single["summary"]["actions_jsonl_parse_errors"] == 1);
    anyhow::ensure!(single["target_run"]["status"] == "incomplete");
    invoke("--undo", start_only, 13, Some("not-found"))?;
    invoke("--undo", control, 13, Some("not-found"))?;
    invoke("--undo", mixed, 4, Some("refused-unsafe"))?;
    anyhow::ensure!(fs::read(target)? == payload);
    Ok(())
}

#[test]
fn gh607_undo_checks_paths_and_operation_evidence_before_touching_siblings() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let data = home.path().join("cass-data");
    let id = "2026-10-30T00-00-01Z__123abc";
    let run = data.join("doctor/runs").join(id);
    fs::create_dir_all(run.join("backups"))?;
    let sibling = data.join("sibling");
    let payload = b"created by the original run";
    fs::write(&sibling, payload)?;
    let outside = home.path().join("outside");
    fs::write(&outside, payload)?;
    let cases = vec![
        ("outside", outside.clone(), "write"),
        ("parent", data.join("../outside"), "write"),
        ("duplicate", sibling.clone(), "write"),
        ("unknown", data.join("unrecognized"), "future-op"),
        ("journal", run.join("actions.jsonl"), "write"),
    ];
    #[cfg(unix)]
    let cases = {
        use std::os::unix::fs::symlink;
        let mut cases = cases;
        symlink(&outside, data.join("link"))?;
        symlink(home.path(), data.join("alias"))?;
        symlink(&outside, run.join("backups/restore"))?;
        cases.extend([
            ("file-link", data.join("link"), "write"),
            ("ancestor-link", data.join("alias/outside"), "write"),
            ("backup-link", data.join("restore"), "quarantine"),
        ]);
        cases
    };
    let hash = blake3::hash(payload).to_hex().to_string();
    let mutation = |path: &Path, op: &str| {
        json!({"kind":"mutation","run_id":id,"fm_id":"test","path":path,"op":op,
            "before_blake3":(op == "quarantine").then_some(&hash),
            "after_blake3":(op == "write").then_some(&hash),
            "started_at_ms":1,"ended_at_ms":2})
    };
    for (case, path, op) in cases {
        let first = mutation(&path, op);
        let last = mutation(&sibling, "write");
        let mut journal = fs::File::create(run.join("actions.jsonl"))?;
        writeln!(journal, "{first}")?;
        writeln!(journal, "{last}")?;
        journal.sync_all()?;
        drop(journal);
        let before = doctor_no_write_snapshot(&data);
        for flag in ["--diff", "--undo"] {
            let out = cass_cmd(home.path())
                .args(["doctor", flag, id, "--json", "--data-dir"])
                .arg(&data)
                .output()?;
            let value: Value = serde_json::from_slice(if out.stdout.is_empty() {
                &out.stderr
            } else {
                &out.stdout
            })?;
            if flag == "--diff" {
                anyhow::ensure!(out.status.success(), "{case} diff failed");
                anyhow::ensure!(
                    value["next_command"]
                        .as_str()
                        .is_some_and(|command| command.contains("--explain")),
                    "{case} prompted an unsafe undo"
                );
            } else {
                anyhow::ensure!(out.status.code() == Some(4), "{case} undo exit");
                anyhow::ensure!(test_error_kind(&value) == Some("refused-unsafe"));
            }
            anyhow::ensure!(doctor_no_write_snapshot(&data) == before, "{case} changed");
            anyhow::ensure!(fs::read(&outside)? == payload);
        }
    }
    Ok(())
}

#[test]
fn gh607_interrupted_cleanup_is_read_only_and_irreversible_across_restarts() -> anyhow::Result<()> {
    let home = tempfile::tempdir().expect("home");
    let data = home.path().join("cass-data");
    let run = "2026-10-30T00-00-00Z__123abc";
    let dir = data.join("doctor/runs").join(run);
    fs::create_dir_all(&dir).expect("run dir");
    let present = data.join("generation-present");
    fs::create_dir_all(&present).expect("surviving target");
    let gone = data.join("generation-absent");
    let journal = dir.join("actions.jsonl");
    let mut file = fs::File::create_new(&journal).expect("journal");
    let records = [
        json!({"kind":"run-started","run_id":run,"mode":"cleanup-apply","schema_version":2,"target_sha":"test","started_at_ms":1}),
        json!({"kind":"cleanup-intent","run_id":run,"operation_id":"plan","action_id":"one","path":present,"started_at_ms":2}),
        json!({"kind":"cleanup-intent","run_id":run,"operation_id":"plan","action_id":"two","path":gone,"started_at_ms":3}),
    ];
    for record in records {
        writeln!(file, "{record}").expect("intent");
    }
    file.sync_all().expect("durable intent");
    drop(file);
    let before = doctor_no_write_snapshot(&dir);
    let invoke = |args: &[&str]| {
        cass_cmd(home.path())
            .arg("doctor")
            .args(args)
            .args(["--json", "--data-dir"])
            .arg(&data)
            .output()
            .expect("doctor reader")
    };
    let comparison = format!("{run}..{run}");
    for _ in 0..2 {
        for args in [&["--ls"][..], &["--diff", run], &["--explain", run]] {
            let output = invoke(args);
            assert!(output.status.success());
            let payload: Value = serde_json::from_slice(&output.stdout).expect("reader JSON");
            let result = if args == ["--ls"] {
                assert_eq!(payload["runs"][0]["status"], "incomplete");
                assert_eq!(payload["runs"][0]["action_count"], 0);
                &payload["runs"][0]
            } else {
                &payload
            };
            let pending = result["unconfirmed_cleanup"]
                .as_array()
                .expect("pending actions");
            assert_eq!(pending.len(), 2);
            assert!(pending.contains(&json!({"action_id":"one","target_state":"present"})));
            assert!(pending.contains(&json!({"action_id":"two","target_state":"absent"})));
            if args[0] == "--diff" {
                assert_eq!(result["summary"]["total_mutations"], 0);
                assert!(
                    result["next_command"]
                        .as_str()
                        .is_some_and(|cmd| cmd.contains("--explain"))
                );
            }
        }
        let pair = invoke(&["--diff", &comparison]);
        anyhow::ensure!(pair.status.code() == Some(4));
        let error: Value = serde_json::from_slice(if pair.stdout.is_empty() {
            &pair.stderr
        } else {
            &pair.stdout
        })?;
        anyhow::ensure!(test_error_kind(&error) == Some("refused-unsafe"));
        let triage = invoke(&["--robot-triage"]);
        assert!(triage.status.success());
        let advice: Value = serde_json::from_slice(&triage.stdout).expect("triage JSON");
        assert!(
            advice["recommended_command"]
                .as_str()
                .is_some_and(|cmd| cmd.contains("--explain") && cmd.contains(run))
        );
        assert_eq!(invoke(&["--undo", run]).status.code(), Some(4));
    }
    assert_eq!(before, doctor_no_write_snapshot(&dir));
    assert_eq!(
        fs::read_dir(data.join("doctor/runs"))
            .expect("runs")
            .count(),
        1
    );
    assert!(present.is_dir());
    assert!(!gone.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn doctor_cleanup_apply_blocks_cleanup_when_forensic_bundle_capture_fails() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"old backup bytes")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let outside_bundle_target = test_home.path().join("outside-forensic-bundles");
    fs::create_dir_all(&outside_bundle_target).expect("create outside target");
    let doctor_dir = data_dir.join("doctor");
    fs::create_dir_all(&doctor_dir).expect("create doctor dir");
    std::os::unix::fs::symlink(&outside_bundle_target, doctor_dir.join("forensic-bundles"))
        .expect("create symlinked forensic bundle root");

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    assert!(
        older_backup.exists(),
        "cleanup candidate must remain untouched when pre-mutation bundle capture fails"
    );
    assert!(
        newer_backup.exists(),
        "protected retained backup should remain untouched"
    );

    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["requested"].as_bool(), Some(true));
    assert_eq!(cleanup["apply_allowed"].as_bool(), Some(false));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(0));
    assert_eq!(cleanup["outcome_kind"].as_str(), Some("blocked"));
    assert!(
        cleanup["blocked_reasons"]
            .as_array()
            .expect("blocked reasons")
            .iter()
            .any(|reason| {
                reason
                    .as_str()
                    .unwrap_or_default()
                    .contains("forensic bundle capture failed before cleanup mutation")
            }),
        "cleanup should name forensic capture failure as the mutation blocker: {cleanup:#}"
    );
    let plan_bundle = &cleanup["plan"]["forensic_bundle"];
    assert_eq!(plan_bundle["status"].as_str(), Some("failed"));
    assert!(
        plan_bundle["blocked_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("unsafe forensic bundle root"),
        "failed plan bundle should explain the root cause: {plan_bundle:#}"
    );
    let receipt_bundle = &cleanup["receipt"]["forensic_bundle"];
    assert_eq!(receipt_bundle["status"].as_str(), Some("failed"));
    assert!(
        cleanup["receipt"]["actions"]
            .as_array()
            .expect("receipt actions")
            .iter()
            .all(|action| action["status"].as_str() != Some("applied")),
        "no receipt action may claim applied status after bundle capture refusal"
    );
}

/// `coding_agent_session_search-ibuuh.23` lifecycle invariant:
/// `cass doctor cleanup --yes --plan-fingerprint <fp> --json` is idempotent
/// across consecutive invocations. Once the first cleanup apply has reclaimed
/// every safe derivative artifact, the second cleanup apply on the same data dir
/// MUST report no additional cleanup work — `auto_fix_actions`
/// contains no `Pruned N derivative cleanup artifact(s)` line, the
/// top-level `cleanup_apply` payload reports `pruned_asset_count: 0`,
/// and `before_reclaim_candidate_count == 0` (matching the after-state
/// of the first run).
///
/// This is the "do no harm" property of explicit cleanup apply that the bead
/// requires for long-running maintenance: an operator running
/// `cass doctor cleanup` on a maintenance schedule must not see spurious
/// "fixed N issues" output every cycle when the disk is already
/// clean. Without this pin, a regression in cleanup state tracking
/// (e.g., a re-discovery of already-pruned generations) could ship
/// silently and pollute operator dashboards.
///
#[test]
fn doctor_cleanup_apply_is_idempotent_across_consecutive_invocations() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    // Seed: two retained publish backups (older outside cap=1 → reclaimable)
    // + one superseded reclaimable lexical generation. After the FIRST
    // cleanup apply, both should be pruned; the SECOND cleanup apply
    // should observe a clean state and report no additional work.
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"old backup bytes")
        .expect("write older retained publish backup");
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let superseded_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&superseded_dir, "gen-superseded");
    fs::write(
        superseded_dir.join("segment-old"),
        b"superseded generation bytes",
    )
    .expect("write superseded generation artifact");

    let quarantined_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined");
    write_quarantined_manifest(&quarantined_dir);
    fs::write(
        quarantined_dir.join("segment-a"),
        b"quarantined generation bytes",
    )
    .expect("write quarantined generation artifact");

    let invoke_cleanup_apply = || -> Value {
        let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
        let fingerprint = cleanup_fingerprint_from_preview(&preview);
        run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint)
    };

    // First invocation: must DO work — at least 1 prune applied.
    let first = invoke_cleanup_apply();
    let first_actions = first["auto_fix_actions"]
        .as_array()
        .expect("auto_fix_actions array on first run");
    assert!(
        first_actions
            .iter()
            .any(|a| a.as_str().unwrap_or_default().contains("Pruned ")),
        "first cleanup apply MUST report at least one Pruned action; payload: {first:#}"
    );
    let first_cleanup = first["checks"]
        .as_array()
        .expect("checks on first run")
        .iter()
        .find(|c| c["name"].as_str() == Some("derivative_cleanup"))
        .expect("derivative_cleanup check on first run");
    assert_eq!(
        first_cleanup["fix_applied"].as_bool(),
        Some(true),
        "first cleanup apply MUST flip derivative_cleanup.fix_applied to true"
    );
    let first_cleanup_apply = &first["cleanup_apply"];
    assert!(
        first_cleanup_apply["pruned_asset_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "first cleanup apply MUST prune at least 1 asset; cleanup_apply: {first_cleanup_apply:#}"
    );

    // Second invocation: idempotent — no additional Pruned actions,
    // pruned_asset_count == 0, before_reclaim_candidate_count == 0.
    let second = invoke_cleanup_apply();
    let second_actions = second["auto_fix_actions"]
        .as_array()
        .expect("auto_fix_actions array on second run");
    assert!(
        !second_actions
            .iter()
            .any(|a| a.as_str().unwrap_or_default().contains("Pruned ")),
        "second cleanup apply MUST be a no-op for pruning — no new Pruned action allowed; \
         got actions: {second_actions:#?}\nfull payload: {second:#}"
    );
    let second_cleanup = second["checks"]
        .as_array()
        .expect("checks on second run")
        .iter()
        .find(|c| c["name"].as_str() == Some("derivative_cleanup"))
        .expect("derivative_cleanup check on second run");
    assert_eq!(
        second_cleanup["fix_applied"].as_bool(),
        Some(false),
        "second cleanup apply MUST leave derivative_cleanup.fix_applied false"
    );
    let cleanup_apply = &second["cleanup_apply"];
    assert_eq!(
        cleanup_apply["before_reclaim_candidate_count"]
            .as_u64()
            .unwrap_or(u64::MAX),
        0,
        "second cleanup apply MUST observe zero reclaim candidates after first run; \
         cleanup_apply: {cleanup_apply:#}"
    );
    assert_eq!(
        cleanup_apply["pruned_asset_count"]
            .as_u64()
            .unwrap_or(u64::MAX),
        0,
        "second cleanup apply MUST prune zero additional assets; cleanup_apply: {cleanup_apply:#}"
    );

    // The cumulative issues_fixed counter is allowed to vary by
    // implementation choice (some implementations return the same
    // count, some return 0 on no-op). The HARD invariant is that
    // the second run does NO additional work — pinned above by
    // the actions array + pruned_asset_count assertions.

    // Filesystem check: protected backup + freshly-pruned ones stay
    // in their post-first-run state across the second invocation.
    assert!(
        !older_backup.exists(),
        "older retained backup MUST stay pruned across consecutive cleanup apply runs"
    );
    assert!(
        newer_backup.exists(),
        "protected newer retained backup MUST survive consecutive cleanup apply runs"
    );
    assert!(
        !superseded_dir.exists(),
        "superseded generation MUST stay pruned across consecutive cleanup apply runs"
    );
    assert!(
        quarantined_dir.exists(),
        "quarantined generation MUST remain for inspection across consecutive cleanup apply runs"
    );
}

#[cfg(unix)]
#[test]
fn doctor_cleanup_apply_refuses_symlinked_retained_publish_backup_targets() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");

    let external_target = test_home.path().join("external-backup-target");
    fs::create_dir_all(&external_target).expect("create external symlink target");
    let external_sentinel = external_target.join("sentinel");
    fs::write(&external_sentinel, b"must remain outside cleanup roots")
        .expect("write external sentinel");
    let older_backup = retained_publish_dir.join("prior-live-older");
    std::os::unix::fs::symlink(&external_target, &older_backup)
        .expect("create symlinked retained backup");

    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"new backup bytes")
        .expect("write newer retained publish backup");

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    assert!(
        external_sentinel.exists(),
        "cleanup must never follow a symlink outside the retained backup root"
    );
    assert!(
        fs::symlink_metadata(&older_backup)
            .expect("symlinked backup metadata")
            .file_type()
            .is_symlink(),
        "unsafe symlinked backup should remain for operator inspection"
    );
    assert!(
        newer_backup.exists(),
        "newest retained publish backup should remain protected"
    );

    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["applied"].as_bool(), Some(false));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(0));
    let actions = cleanup["actions"].as_array().expect("cleanup actions");
    assert!(
        actions.iter().any(|action| {
            action["artifact_kind"].as_str() == Some("retained_publish_backup")
                && action["asset_class"].as_str() == Some("retained_publish_backup")
                && action["path"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("prior-live-older")
                && action["skipped"].as_bool() == Some(true)
                && action["skip_reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("unsafe cleanup target")
        }),
        "doctor cleanup apply should report symlinked retained backups as unsafe cleanup targets"
    );
}

#[test]
fn doctor_cleanup_apply_preserves_reclaimable_generations_when_active_work_exists() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);
    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");

    let superseded_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&superseded_dir, "gen-superseded");
    fs::write(
        superseded_dir.join("segment-old"),
        b"superseded generation bytes",
    )
    .expect("write superseded generation artifact");

    let active_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-active");
    write_active_manifest(&active_dir, "gen-active");
    fs::write(
        active_dir.join("segment-active"),
        b"active generation bytes",
    )
    .expect("write active generation artifact");

    let preview = run_doctor_cleanup_preview(test_home.path(), &data_dir);
    let fingerprint = cleanup_fingerprint_from_preview(&preview);
    let payload = run_doctor_cleanup_apply(test_home.path(), &data_dir, &fingerprint);

    assert!(
        superseded_dir.exists(),
        "cleanup apply must preserve reclaimable generations while active work exists"
    );
    assert!(
        active_dir.exists(),
        "cleanup apply must preserve active scratch/resumable work"
    );

    let cleanup = &payload["cleanup_apply"];
    assert_eq!(cleanup["applied"].as_bool(), Some(false));
    assert_eq!(cleanup["pruned_asset_count"].as_u64(), Some(0));
    assert!(
        cleanup["blocked_reasons"]
            .as_array()
            .expect("blocked reasons")
            .iter()
            .any(|reason| {
                reason
                    .as_str()
                    .unwrap_or_default()
                    .contains("active generation work")
            }),
        "apply result should explain active-work safety block"
    );
}

// ========================================================================
// Bead coding_agent_session_search-ibuuh.23 (lifecycle validation matrix:
// long-running maintenance story end-to-end via real CLI invocations).
//
// The bead's SCOPE explicitly calls for "at least one CLI/robot/E2E
// script that demonstrates a long-running maintenance story end to end:
// work starts, pauses under pressure, resumes, publishes, marks
// superseded artifacts, and cleans up conservatively." A sibling test
// in tests/lifecycle_matrix.rs
// (maintenance_publish_pause_resume_cleanup_story_is_artifact_backed)
// exercises the simulation harness; this test exercises the REAL `cass`
// binary across four sequential invocations operators actually run when
// triaging a real install:
//
//   1. cass diag --json --quarantine  → inventory the seeded state
//   2. cass doctor cleanup --json     → preview the cleanup plan (read-only)
//   3. cass doctor cleanup --yes --plan-fingerprint <fp> --json
//                                      → apply the conservative cleanup
//   4. cass diag --json --quarantine  → verify the post-state
//
// The contract pinned across all four invocations:
//   - The diag inventory and the doctor preview AGREE on what's eligible
//     for reclaim (cross-command consistency, complementing bead p1x0z's
//     empty-state agreement test and the seeded-state companion in
//     tests/cli_diag.rs).
//   - `doctor cleanup --yes --plan-fingerprint <fp>` removes ONLY the assets the preview marked
//     reclaimable: the older retained publish backup (over the
//     retention cap) and the fully-reclaimable superseded generation.
//   - `doctor cleanup --yes --plan-fingerprint <fp>` PRESERVES the newer retained publish backup
//     (within cap) and the quarantined generation (operator inspection
//     required).
//   - The post-fix diag inventory shows the expected counter deltas
//     (failed_seed_bundle_count unchanged, retained_publish_backup_count
//     dropped from 2 to 1, lexical_quarantined_generation_count
//     unchanged at 1, lexical_generation_count dropped by the
//     reclaimed superseded generation).
//
// This is the "demonstrates a long-running maintenance story end to
// end" gate the bead asks for, expressed as four sequential
// machine-readable JSON exchanges instead of a simulation harness
// trace. A regression in any single invocation's contract trips a
// specific assertion that names which step diverged.
// ========================================================================

#[test]
fn long_running_maintenance_story_end_to_end_across_diag_doctor_cleanup_diag() {
    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    seed_healthy_empty_index(test_home.path(), &data_dir);

    // Seed: same fixture pattern as
    // tests/cli_diag.rs::diag_and_doctor_agree_on_quarantine_summary_on_seeded_state.
    // Four artifact classes:
    //   * 2 failed seed bundles (main + WAL sidecar) — quarantined,
    //     never reclaimed.
    //   * 2 retained publish backups (older + newer) — retention cap=1
    //     means the older one is reclaimable.
    //   * 1 superseded reclaimable lexical generation — fully
    //     reclaimable.
    //   * 1 quarantined lexical generation — never reclaimed.
    let backups_dir = data_dir.join("backups");
    fs::create_dir_all(&backups_dir).expect("create backups dir");
    let failed_seed_root =
        backups_dir.join("agent_search.db.20260423T120000.12345.deadbeef.failed-baseline-seed.bak");
    fs::write(&failed_seed_root, b"seed-backup").expect("write failed seed bundle");
    fs::write(
        failed_seed_root.with_file_name(format!(
            "{}-wal",
            failed_seed_root
                .file_name()
                .and_then(|name| name.to_str())
                .expect("file name")
        )),
        b"seed-wal",
    )
    .expect("write failed seed wal");

    let index_path = expected_index_dir(&data_dir);
    fs::create_dir_all(&index_path).expect("create expected index dir");
    let retained_publish_dir = index_path
        .parent()
        .expect("index parent")
        .join(".lexical-publish-backups");
    fs::create_dir_all(&retained_publish_dir).expect("create retained publish dir");
    let older_backup = retained_publish_dir.join("prior-live-older");
    fs::create_dir_all(&older_backup).expect("create older retained backup");
    fs::write(older_backup.join("segment-a"), b"retained-live-segment-old")
        .expect("write older retained publish backup");
    // Distinct mtimes so retention picks a deterministic winner; without
    // the sleep, filesystem-coarse timestamps tie and the test flakes.
    std::thread::sleep(Duration::from_millis(20));
    let newer_backup = retained_publish_dir.join("prior-live-newer");
    fs::create_dir_all(&newer_backup).expect("create newer retained backup");
    fs::write(newer_backup.join("segment-b"), b"retained-live-segment-new")
        .expect("write newer retained publish backup");

    let superseded_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-superseded");
    write_superseded_reclaimable_manifest(&superseded_dir, "gen-superseded");
    fs::write(
        superseded_dir.join("segment-old"),
        b"superseded generation bytes",
    )
    .expect("write superseded generation artifact");

    let quarantined_dir = index_path
        .parent()
        .expect("index parent")
        .join("generation-quarantined");
    write_quarantined_manifest(&quarantined_dir);
    fs::write(
        quarantined_dir.join("segment-a"),
        b"quarantined generation bytes",
    )
    .expect("write quarantined generation artifact");

    // ─── Step 1: cass diag --json --quarantine (initial inventory) ─────
    let diag_initial_out = cass_cmd(test_home.path())
        .args([
            "diag",
            "--json",
            "--quarantine",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run initial cass diag");
    assert!(
        diag_initial_out.status.success(),
        "step 1 cass diag --json --quarantine failed: stderr={}",
        String::from_utf8_lossy(&diag_initial_out.stderr)
    );
    let diag_initial_payload: Value =
        serde_json::from_slice(&diag_initial_out.stdout).expect("step 1 diag JSON parses");
    let diag_initial_summary = diag_initial_payload["quarantine"]["summary"]
        .as_object()
        .expect("step 1 diag summary present");
    assert_eq!(
        diag_initial_summary["failed_seed_bundle_count"].as_u64(),
        Some(2),
        "step 1: 2 failed seed bundles seeded"
    );
    assert_eq!(
        diag_initial_summary["retained_publish_backup_count"].as_u64(),
        Some(2),
        "step 1: 2 retained publish backups seeded"
    );
    assert_eq!(
        diag_initial_summary["lexical_quarantined_generation_count"].as_u64(),
        Some(1),
        "step 1: 1 quarantined lexical generation seeded"
    );

    // ─── Step 2: cass doctor cleanup --json (read-only preview) ────────
    let doctor_preview_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "cleanup",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run doctor preview");
    let doctor_preview_payload: Value =
        serde_json::from_slice(&doctor_preview_out.stdout).expect("step 2 doctor JSON parses");
    let doctor_preview_summary = doctor_preview_payload["quarantine"]["summary"]
        .as_object()
        .expect("step 2 doctor summary present");

    // CONTRACT: diag and doctor preview AGREE on every shared scalar.
    // (Cross-command consistency on populated state — sibling test in
    // tests/cli_diag.rs pins the same set; this end-to-end test pins
    // it again at the FIRST step of the operator workflow because a
    // divergence here would mean the operator's diag-based decision
    // doesn't match what doctor will preview.)
    for field in [
        "failed_seed_bundle_count",
        "retained_publish_backup_count",
        "retained_publish_backup_retention_limit",
        "lexical_generation_count",
        "lexical_quarantined_generation_count",
        "lexical_quarantined_shard_count",
        "cleanup_dry_run_reclaim_candidate_count",
        "cleanup_dry_run_reclaimable_bytes",
        "cleanup_dry_run_protected_generation_count",
        "cleanup_apply_allowed",
    ] {
        assert_eq!(
            diag_initial_summary.get(field),
            doctor_preview_summary.get(field),
            "step 1↔2 cross-command divergence on {field}: diag={:?} doctor={:?}",
            diag_initial_summary.get(field),
            doctor_preview_summary.get(field)
        );
    }
    // Preview MUST identify reclaim candidates (the older publish
    // backup + the superseded generation = 2). A regression that
    // missed either would tell the operator nothing is reclaimable.
    let preview_reclaim_count = doctor_preview_summary["cleanup_dry_run_reclaim_candidate_count"]
        .as_u64()
        .expect("preview must report reclaim candidate count");
    assert!(
        preview_reclaim_count >= 1,
        "step 2: preview must identify ≥1 reclaim candidate (older publish backup + \
         superseded generation); got {preview_reclaim_count}"
    );

    let cleanup_fingerprint = cleanup_fingerprint_from_preview(&doctor_preview_payload);

    // ─── Step 3: cass doctor cleanup --yes --plan-fingerprint <fp> ─────
    let doctor_apply_out = cass_cmd(test_home.path())
        .args([
            "doctor",
            "cleanup",
            "--yes",
            "--plan-fingerprint",
            &cleanup_fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run doctor cleanup apply");
    assert!(
        doctor_apply_out.status.success(),
        "step 3 cass doctor cleanup apply failed despite successful cleanup outcome: stdout={} stderr={}",
        String::from_utf8_lossy(&doctor_apply_out.stdout),
        String::from_utf8_lossy(&doctor_apply_out.stderr)
    );
    let doctor_apply_payload: Value =
        serde_json::from_slice(&doctor_apply_out.stdout).expect("step 3 doctor JSON parses");
    assert_eq!(
        doctor_apply_payload["operation_outcome"]["exit_code_kind"].as_str(),
        Some("success"),
        "step 3 cleanup apply should report a successful cleanup operation even when unrelated health checks remain degraded"
    );

    // CONTRACT: filesystem post-state matches the safety policy:
    //   * older publish backup PRUNED (over retention cap)
    //   * newer publish backup PRESERVED (within cap)
    //   * superseded generation PRUNED (fully reclaimable)
    //   * quarantined generation PRESERVED (operator inspection)
    //   * failed seed bundles PRESERVED (separate quarantine class)
    assert!(
        !older_backup.exists(),
        "step 3: older retained publish backup MUST be pruned (over retention cap)"
    );
    assert!(
        newer_backup.exists(),
        "step 3: newer retained publish backup MUST be preserved (within cap)"
    );
    assert!(
        !superseded_dir.exists(),
        "step 3: fully-reclaimable superseded generation MUST be pruned"
    );
    assert!(
        quarantined_dir.exists(),
        "step 3: quarantined generation MUST be preserved for operator inspection"
    );
    assert!(
        failed_seed_root.exists(),
        "step 3: failed seed bundle MUST be preserved (separate quarantine class)"
    );

    // ─── Step 4: cass diag --json --quarantine (verify post-state) ─────
    let diag_post_out = cass_cmd(test_home.path())
        .args([
            "diag",
            "--json",
            "--quarantine",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "1")
        .output()
        .expect("run post-fix diag");
    assert!(
        diag_post_out.status.success(),
        "step 4 cass diag --json --quarantine failed: stderr={}",
        String::from_utf8_lossy(&diag_post_out.stderr)
    );
    let diag_post_payload: Value =
        serde_json::from_slice(&diag_post_out.stdout).expect("step 4 diag JSON parses");
    let diag_post_summary = diag_post_payload["quarantine"]["summary"]
        .as_object()
        .expect("step 4 diag summary present");

    // CONTRACT: post-state counter deltas match the apply policy.
    assert_eq!(
        diag_post_summary["failed_seed_bundle_count"].as_u64(),
        Some(2),
        "step 4: failed seed bundles preserved (count unchanged from step 1)"
    );
    assert_eq!(
        diag_post_summary["retained_publish_backup_count"].as_u64(),
        Some(1),
        "step 4: retained publish backup count drops 2→1 (older pruned, newer kept)"
    );
    assert_eq!(
        diag_post_summary["lexical_quarantined_generation_count"].as_u64(),
        Some(1),
        "step 4: quarantined generation preserved (count unchanged from step 1)"
    );
    // The superseded generation is no longer in the inventory; the
    // total lexical_generation_count should have dropped by 1
    // relative to step 1 (only the quarantined generation remains).
    let initial_gen_count = diag_initial_summary["lexical_generation_count"]
        .as_u64()
        .unwrap_or_default();
    let post_gen_count = diag_post_summary["lexical_generation_count"]
        .as_u64()
        .unwrap_or_default();
    assert_eq!(
        post_gen_count + 1,
        initial_gen_count,
        "step 4: lexical_generation_count must drop by 1 after pruning the superseded \
         generation; initial={initial_gen_count} post={post_gen_count}"
    );
}

fn seed_archive_export_fixture(data_dir: &Path) {
    fs::create_dir_all(data_dir).expect("create archive export data dir");
    write_test_sqlite_db(&data_dir.join("agent_search.db"), "archive-export");
    fs::write(
        data_dir.join("agent_search.db-wal"),
        b"fixture wal sidecar bytes",
    )
    .expect("write wal sidecar");
    fs::write(
        data_dir.join("agent_search.db-shm"),
        b"fixture shm sidecar bytes",
    )
    .expect("write shm sidecar");
    fs::create_dir_all(data_dir.join("raw-mirror/v1/manifests")).expect("raw mirror manifests dir");
    fs::create_dir_all(data_dir.join("raw-mirror/v1/blobs")).expect("raw mirror blobs dir");
    fs::write(
        data_dir.join("raw-mirror/v1/manifests/session.json"),
        b"{\"manifest_kind\":\"cass_raw_session_mirror_v1\"}\n",
    )
    .expect("write raw mirror manifest");
    fs::write(
        data_dir.join("raw-mirror/v1/blobs/session.raw"),
        b"raw mirror session bytes",
    )
    .expect("write raw mirror blob");
    fs::create_dir_all(data_dir.join("backups/backup-1")).expect("backup dir");
    fs::write(
        data_dir.join("backups/backup-1/manifest.json"),
        b"{\"backup_id\":\"backup-1\"}\n",
    )
    .expect("write backup manifest");
    fs::create_dir_all(data_dir.join("doctor/receipts")).expect("receipts dir");
    fs::write(
        data_dir.join("doctor/receipts/receipt.json"),
        b"{\"receipt_kind\":\"doctor_fixture\"}\n",
    )
    .expect("write doctor receipt");
    fs::create_dir_all(data_dir.join("index/lexical")).expect("derived lexical dir");
    fs::write(
        data_dir.join("index/lexical/segment"),
        b"derived lexical bytes",
    )
    .expect("write derived lexical asset");
}

#[test]
fn doctor_archive_export_plans_applies_verifies_and_retains_old_archive() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    let target_root = test_home.join("exports/archive-copy");
    fs::create_dir_all(target_root.parent().expect("target parent")).expect("target parent dir");
    seed_archive_export_fixture(&data_dir);
    let old_db_blake3 = test_file_blake3(&data_dir.join("agent_search.db"));

    let plan_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            target_root.to_str().expect("target utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export plan");
    assert!(
        plan_out.status.success(),
        "archive export plan failed: stdout={} stderr={}",
        String::from_utf8_lossy(&plan_out.stdout),
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan: Value = serde_json::from_slice(&plan_out.stdout).expect("plan json");
    assert_eq!(plan["status"].as_str(), Some("planned"));
    assert_eq!(plan["old_archive_retained"].as_bool(), Some(true));
    assert_eq!(plan["will_delete_old_archive"].as_bool(), Some(false));
    assert!(plan["required_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(
        plan["verified_asset_classes"]
            .as_array()
            .expect("verified classes")
            .iter()
            .any(|class| class.as_str() == Some("canonical_archive_db")),
        "plan must include canonical archive DB: {plan:#}"
    );
    assert!(
        plan["skipped_asset_classes"]
            .as_array()
            .expect("skipped classes")
            .iter()
            .any(|class| class.as_str() == Some("derived_lexical_index")),
        "plan should skip rebuildable derived lexical assets by default: {plan:#}"
    );
    let fingerprint = plan["plan_fingerprint"].as_str().expect("fingerprint");

    let apply_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            target_root.to_str().expect("target utf8"),
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export apply");
    assert!(
        apply_out.status.success(),
        "archive export apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply: Value = serde_json::from_slice(&apply_out.stdout).expect("apply json");
    assert_eq!(apply["status"].as_str(), Some("applied"), "{apply:#}");
    assert_eq!(
        apply["verify_status"]["status"].as_str(),
        Some("verified"),
        "{apply:#}"
    );
    assert_eq!(apply["old_archive_retained"].as_bool(), Some(true));
    assert_eq!(
        apply["config_update_status"].as_str(),
        Some("not_requested")
    );
    assert!(apply["copied_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(target_root.join("data/agent_search.db").exists());
    assert!(
        target_root
            .join("data/raw-mirror/v1/blobs/session.raw")
            .exists()
    );
    assert!(
        target_root
            .join("data/backups/backup-1/manifest.json")
            .exists()
    );
    assert!(!target_root.join("data/index/lexical/segment").exists());
    assert_eq!(
        test_file_blake3(&data_dir.join("agent_search.db")),
        old_db_blake3,
        "archive export must retain the old archive bytes"
    );

    let verify_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            "verify",
            target_root.to_str().expect("target utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export verify");
    assert!(
        verify_out.status.success(),
        "archive export verify failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify: Value = serde_json::from_slice(&verify_out.stdout).expect("verify json");
    assert_eq!(verify["status"].as_str(), Some("verified"), "{verify:#}");
    assert_eq!(
        verify["verify_status"]["frankensqlite_probe"]["status"].as_str(),
        Some("ok"),
        "{verify:#}"
    );
}

#[test]
fn doctor_archive_export_refuses_unsafe_targets_and_bad_fingerprints() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_archive_export_fixture(&data_dir);

    let inside_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            data_dir
                .join("nested-export")
                .to_str()
                .expect("target utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run unsafe target plan");
    assert!(
        !inside_out.status.success(),
        "target inside source must fail usage: stdout={} stderr={}",
        String::from_utf8_lossy(&inside_out.stdout),
        String::from_utf8_lossy(&inside_out.stderr)
    );
    let usage_json = if inside_out.stdout.is_empty() {
        inside_out.stderr.as_slice()
    } else {
        inside_out.stdout.as_slice()
    };
    let inside_payload = doctor_error_json(usage_json);
    assert_eq!(test_error_kind(&inside_payload), Some("usage"));

    let target_root = test_home.join("exports/bad-fingerprint");
    fs::create_dir_all(target_root.parent().expect("target parent")).expect("target parent dir");
    let bad_apply = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            target_root.to_str().expect("target utf8"),
            "--yes",
            "--plan-fingerprint",
            "wrong-fingerprint",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run bad fingerprint apply");
    assert!(bad_apply.status.success());
    let payload: Value = serde_json::from_slice(&bad_apply.stdout).expect("bad apply json");
    assert_eq!(payload["status"].as_str(), Some("blocked"), "{payload:#}");
    assert!(
        payload["blocked_reasons"]
            .as_array()
            .expect("blocked reasons")
            .iter()
            .any(|reason| reason
                .as_str()
                .is_some_and(|text| text.contains("fingerprint"))),
        "{payload:#}"
    );
    assert!(
        !target_root.join("data/agent_search.db").exists(),
        "bad fingerprint must not copy archive files"
    );
}

#[test]
fn doctor_archive_export_verify_reports_checksum_missing_and_extra_drift() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    let target_root = test_home.join("exports/drifted");
    fs::create_dir_all(target_root.parent().expect("target parent")).expect("target parent dir");
    seed_archive_export_fixture(&data_dir);

    let plan_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            target_root.to_str().expect("target utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export plan");
    let plan: Value = serde_json::from_slice(&plan_out.stdout).expect("plan json");
    let fingerprint = plan["plan_fingerprint"].as_str().expect("fingerprint");
    let apply_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            target_root.to_str().expect("target utf8"),
            "--yes",
            "--plan-fingerprint",
            fingerprint,
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export apply");
    assert!(apply_out.status.success());

    fs::write(
        target_root.join("data/raw-mirror/v1/blobs/session.raw"),
        b"RAW mirror session bytes",
    )
    .expect("tamper copied raw mirror");
    fs::write(target_root.join("unexpected.txt"), b"extra").expect("write extra file");
    let manifest_path = target_root.join("archive-export-manifest.json");
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read manifest"))
            .expect("manifest json");
    manifest["assets"]
        .as_array_mut()
        .expect("manifest assets")
        .push(json!({
            "asset_id": "fixture-missing",
            "redacted_source_path": "[fixture]",
            "source_path_blake3": "fixture",
            "relative_path": "data/missing-sidecar",
            "asset_class": "archive_db_sidecar",
            "size_bytes": 12,
            "blake3": "missing",
            "included": true,
            "skip_reason": Value::Null,
        }));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("manifest bytes"),
    )
    .expect("rewrite manifest with missing asset");

    let verify_out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive",
            "export",
            "verify",
            target_root.to_str().expect("target utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("data utf8"),
        ])
        .output()
        .expect("run archive export drift verify");
    assert!(verify_out.status.success());
    let payload: Value = serde_json::from_slice(&verify_out.stdout).expect("verify json");
    assert_eq!(payload["status"].as_str(), Some("failed"), "{payload:#}");
    let issue_kinds = payload["verify_status"]["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .filter_map(|issue| issue["kind"].as_str())
        .collect::<Vec<_>>();
    assert!(
        issue_kinds.contains(&"checksum_mismatch"),
        "checksum drift should be reported: {payload:#}"
    );
    assert!(
        issue_kinds.contains(&"missing_asset"),
        "manifest missing asset should be reported: {payload:#}"
    );
    assert!(
        issue_kinds.contains(&"extra_file"),
        "extra target file should be reported: {payload:#}"
    );
}

/// WS-B.5 (z2uon): `doctor` must make an untruncated WAL visible. Positive
/// observable: on a freshly seeded archive the `archive_wal` check passes and
/// names the sidecar size. Planted negative: a WAL sidecar grown past the
/// 64 MiB bound (sparse, so the test costs no disk) turns the check into a
/// `warn` with `fix_available`, and the read-only doctor leaves the sidecar
/// exactly as it found it. No-claim: the `--fix` checkpoint of a real
/// oversized WAL is not exercised here (the sparse tail is not valid WAL
/// content), only the observation and the read-only contract.
#[test]
fn doctor_reports_oversized_wal_sidecar_without_touching_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let run_doctor = || -> Value {
        let out = cass_cmd(test_home)
            .args([
                "doctor",
                "--json",
                "--data-dir",
                data_dir.to_str().expect("utf8"),
            ])
            .output()
            .expect("run cass doctor --json");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
            panic!(
                "doctor json: {err}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    };
    let archive_wal_check = |payload: &Value| -> Value {
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"].as_str() == Some("archive_wal"))
            .cloned()
            .expect("archive_wal check present")
    };

    let baseline = archive_wal_check(&run_doctor());
    assert_eq!(baseline["status"].as_str(), Some("pass"), "{baseline}");
    assert!(
        baseline["message"]
            .as_str()
            .is_some_and(|message| message.contains("bytes")),
        "{baseline}"
    );

    // Grow the sidecar past the bound without writing 65 MiB: a sparse tail
    // of zeros is ignored by the engine (invalid frame checksums) but counts
    // in the metadata the check reads.
    let wal_path = data_dir.join("agent_search.db-wal");
    let oversized: u64 = 65 * 1024 * 1024;
    let wal = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&wal_path)
        .expect("open wal sidecar");
    wal.set_len(oversized).expect("grow wal sidecar");
    drop(wal);
    let before = fs::metadata(&wal_path).expect("wal metadata").len();
    assert_eq!(before, oversized);

    let oversized_check = archive_wal_check(&run_doctor());
    assert_eq!(
        oversized_check["status"].as_str(),
        Some("warn"),
        "{oversized_check}"
    );
    assert_eq!(oversized_check["fix_available"].as_bool(), Some(true));
    assert_eq!(oversized_check["fix_applied"].as_bool(), Some(false));
    assert!(
        oversized_check["message"]
            .as_str()
            .is_some_and(|message| message.contains(&oversized.to_string())),
        "the warning must name the observed size: {oversized_check}"
    );
    assert_eq!(
        fs::metadata(&wal_path).expect("wal metadata").len(),
        oversized,
        "a read-only doctor must not checkpoint or truncate the sidecar"
    );
}

/// GH #382 / #515: doctor cannot return a checkpoint failure report while
/// its timed-out writer keeps running after the repair guard is released.
/// A non-cancellable checkpoint now ends the owning process with exit 70 at
/// the same deadline. The explicit stderr receipt replaces the old partial
/// stdout report; a separate unparked repair must recover and checkpoint the
/// preserved archive successfully.
#[test]
fn doctor_fix_wal_checkpoint_fails_truthfully_when_it_exceeds_its_deadline() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let db_path = data_dir.join("agent_search.db");
    let wal_path = data_dir.join("agent_search.db-wal");
    // Produce real committed WAL frames, not sparse padding: the unparked
    // retry below must recover and checkpoint this exact database. Rewriting
    // one small scratch row grows the WAL without populating the canonical
    // corpus or making the main database large.
    let fixture = FrankenConnection::open(db_path.to_string_lossy().into_owned())
        .expect("open checkpoint fixture");
    fixture
        .execute("PRAGMA wal_autocheckpoint = 0")
        .expect("retain every committed fixture frame");
    fixture
        .execute(
            "CREATE TABLE wal_checkpoint_probe(
                id INTEGER PRIMARY KEY,
                generation INTEGER NOT NULL,
                payload TEXT NOT NULL
            )",
        )
        .expect("create checkpoint probe");
    fixture
        .execute("INSERT INTO wal_checkpoint_probe VALUES (1, -1, '')")
        .expect("seed checkpoint probe");
    let mut expected_generation = -1_i64;
    let mut expected_payload = String::new();
    for generation in 0_i64..512 {
        let payload = if generation % 2 == 0 { "a" } else { "b" }.repeat(256 * 1024);
        fixture
            .execute_compat(
                "UPDATE wal_checkpoint_probe SET generation = ?1, payload = ?2 WHERE id = 1",
                coding_agent_search::franken_sync::params![generation, payload.as_str()],
            )
            .expect("commit another generation of real WAL frames");
        expected_generation = generation;
        expected_payload = payload;
        if fs::metadata(&wal_path).expect("fixture WAL metadata").len() >= 65 * 1024 * 1024 {
            break;
        }
    }
    fixture
        .close_without_checkpoint()
        .expect("close fixture while preserving its committed WAL");
    let oversized = fs::metadata(&wal_path).expect("fixture WAL metadata").len();
    assert!(
        oversized >= 65 * 1024 * 1024,
        "bounded fixture writes must cross the real 64 MiB doctor threshold: {oversized} bytes"
    );

    let started = std::time::Instant::now();
    let out = cass_cmd(test_home)
        .env("CASS_TEST_WAL_CHECKPOINT_PARK_MS", "20000")
        .env("CASS_DOCTOR_WAL_CHECKPOINT_TIMEOUT_SECS", "1")
        .args([
            "doctor",
            "--fix",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor --fix --json");
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(70),
        "doctor must terminate its checkpoint owner at the deadline; stdout={} stderr={stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let timeout = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|value| value["kind"] == "wal-checkpoint-timeout")
        .unwrap_or_else(|| panic!("no checkpoint-timeout envelope on stderr:\n{stderr}"));
    assert_eq!(timeout["success"], false, "{timeout}");
    assert_eq!(timeout["code"], 70, "{timeout}");
    assert_eq!(timeout["retryable"], true, "{timeout}");
    assert_eq!(timeout["context"], "doctor --fix", "{timeout}");
    assert_eq!(timeout["deadline_ms"], 1_000, "{timeout}");
    assert!(
        test_paths_equivalent(timeout["db_path"].as_str().unwrap(), &db_path),
        "{timeout}"
    );
    let message = timeout["message"].as_str().unwrap_or_default();
    assert!(
        !message.is_empty(),
        "the failure must explain why its owning process terminated: {timeout}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "doctor --fix must return once the deadline passes, not wait for the parked \
         checkpoint; elapsed={elapsed:?}"
    );
    assert_eq!(
        fs::metadata(&wal_path).expect("wal metadata").len(),
        oversized,
        "a timed-out checkpoint must leave the sidecar as it found it"
    );

    let recovered = cass_cmd(test_home)
        .args([
            "doctor",
            "--fix",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("retry doctor without the parked checkpoint");
    let payload: Value = serde_json::from_slice(&recovered.stdout).unwrap_or_else(|error| {
        panic!(
            "doctor recovery json: {error}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&recovered.stdout),
            String::from_utf8_lossy(&recovered.stderr)
        )
    });
    let check = payload["checks"]
        .as_array()
        .expect("recovery checks")
        .iter()
        .find(|check| check["name"] == "archive_wal")
        .expect("archive_wal recovery check");
    assert_eq!(check["status"], "pass", "{check}");
    assert_eq!(check["fix_applied"], true, "{check}");
    assert!(
        fs::metadata(&wal_path).map_or(0, |metadata| metadata.len()) <= 32,
        "the admitted retry must checkpoint the preserved WAL"
    );
    use coding_agent_search::franken_sync::compat::{OpenFlags, open_with_flags};
    let connection = open_with_flags(&db_path.to_string_lossy(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read the recovered canonical archive strictly read-only");
    for row in connection.query("PRAGMA integrity_check").unwrap() {
        assert_eq!(row.get_typed::<String>(0).unwrap(), "ok");
    }
    assert!(
        connection
            .query("PRAGMA foreign_key_check")
            .unwrap()
            .is_empty()
    );
    for table in ["conversations", "messages"] {
        assert_eq!(
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"))
                .unwrap()
                .get_typed::<i64>(0)
                .unwrap(),
            0,
            "checkpoint recovery must preserve the seeded empty archive"
        );
    }
    let rows = connection
        .query("SELECT id, generation, payload FROM wal_checkpoint_probe")
        .expect("read the committed checkpoint sentinel after recovery");
    assert_eq!(
        rows.len(),
        1,
        "recovery must retain exactly one scratch row"
    );
    assert_eq!(rows[0].get_typed::<i64>(0).unwrap(), 1);
    assert_eq!(rows[0].get_typed::<i64>(1).unwrap(), expected_generation);
    assert_eq!(rows[0].get_typed::<String>(2).unwrap(), expected_payload);
    connection.close_without_checkpoint().unwrap();
}

/// GH #497: a deferred deep page-integrity probe cannot certify health.
/// The deferred shape yields `reason_code == "integrity_unchecked"` next to
/// the `database` warn, `status == "unknown"`, and `healthy == false`. The same
/// archive as a regular file gets a `database` pass and no reason codes. The
/// deferral is planted the cheap way — the probe refuses a non-regular file —
/// so no multi-hundred-megabyte fixture is needed. No-claim: this does not
/// make the probe run on large archives; it makes the skip visible.
#[cfg(unix)]
#[test]
fn doctor_reports_integrity_unchecked_reason_code_when_the_deep_probe_is_deferred() {
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    let data_dir = test_home.join("cass-data");
    seed_healthy_empty_index(test_home, &data_dir);

    let run_doctor = || -> Value {
        let out = cass_cmd(test_home)
            .args([
                "doctor",
                "--json",
                "--data-dir",
                data_dir.to_str().expect("utf8"),
            ])
            .output()
            .expect("run cass doctor --json");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
            panic!(
                "doctor json: {err}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    };
    let database_check = |payload: &Value| -> Value {
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"].as_str() == Some("database"))
            .cloned()
            .expect("database check present")
    };

    let verified = run_doctor();
    assert_eq!(verified["status"].as_str(), Some("healthy"), "{verified:#}");
    assert_eq!(verified["healthy"], true, "{verified:#}");
    assert_eq!(
        database_check(&verified)["status"].as_str(),
        Some("pass"),
        "{verified:#}"
    );
    assert!(
        verified["reason_code"].is_null()
            && verified["degraded_reason_codes"]
                .as_array()
                .is_some_and(|codes| codes.is_empty()),
        "a verified run carries no reason codes: {verified:#}"
    );

    // Plant the deferral: the deep probe declines anything that is not a
    // regular file, and a symlink is the cheapest such archive. The seed
    // index and the first doctor run left a passing integrity attestation
    // keyed on the archive's size and mtime, which would answer for the
    // deferred probe — bumping the mtime retires it, so the deferred run has
    // no verdict to fall back on (the shape a never-verified large archive
    // presents).
    let db_path = data_dir.join("agent_search.db");
    let real_db_path = data_dir.join("agent_search.real.db");
    fs::rename(&db_path, &real_db_path).expect("move the archive aside");
    std::os::unix::fs::symlink(&real_db_path, &db_path).expect("symlink the archive");
    let archive = fs::OpenOptions::new()
        .write(true)
        .open(&real_db_path)
        .expect("open the archive for a timestamp bump");
    archive
        .set_modified(std::time::SystemTime::now())
        .expect("bump the archive mtime");
    drop(archive);

    let deferred = run_doctor();
    let database = database_check(&deferred);
    assert_eq!(database["status"].as_str(), Some("warn"), "{deferred:#}");
    assert!(
        database["message"]
            .as_str()
            .is_some_and(|message| message.contains("structural integrity is unchecked")),
        "{database}"
    );
    assert_eq!(
        deferred["status"].as_str(),
        Some("unknown"),
        "a deferred integrity probe cannot certify health: {deferred:#}"
    );
    assert_eq!(deferred["healthy"], false, "{deferred:#}");
    assert_eq!(
        deferred["reason_code"].as_str(),
        Some("integrity_unchecked"),
        "the unchecked state must be machine-readable: {deferred:#}"
    );
    assert!(
        deferred["degraded_reason_codes"]
            .as_array()
            .is_some_and(|codes| codes.iter().any(|code| code == "integrity_unchecked")),
        "{deferred:#}"
    );
}

/// GH #391: `doctor --recover-from-archive` quarantines a canonical row whose
/// identity columns were not text (a mis-typed aliased record, not a
/// conversation with one damaged cell) and reports it in both output modes,
/// while a row with only a coerced title is still exported.
#[test]
fn recover_from_archive_reports_quarantined_and_coerced_rows() {
    use coding_agent_search::franken_sync::params;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path().join("home");
    let data_dir = temp.path().join("data");
    fs::create_dir_all(&home).expect("home");
    fs::create_dir_all(&data_dir).expect("data dir");
    let db_path = data_dir.join("agent_search.db");

    let mut ids = BTreeMap::new();
    {
        let storage = FrankenStorage::open(&db_path).expect("open db");
        let conn = storage.raw();
        conn.execute_compat(
            "INSERT INTO agents(slug, name, version, kind, created_at, updated_at) \
             VALUES('claude', 'Claude Code', NULL, 'cli', 1000, 1000)",
            params![],
        )
        .expect("insert agent");
        let agent_id: i64 = conn
            .query_row_map("SELECT last_insert_rowid()", params![], |row| {
                row.get_typed::<i64>(0)
            })
            .expect("agent id");
        for (external_id, source_path) in [
            ("sess-ok", "/orig/ok.jsonl"),
            ("sess-title", "/orig/title.jsonl"),
            ("sess-alias", "/orig/alias.jsonl"),
        ] {
            conn.execute_compat(
                "INSERT INTO conversations(agent_id, external_id, title, source_path, started_at) \
                 VALUES(?1, ?2, 'untitled', ?3, 1000)",
                params![agent_id, external_id, source_path],
            )
            .expect("insert conversation");
            let cid: i64 = conn
                .query_row_map("SELECT last_insert_rowid()", params![], |row| {
                    row.get_typed::<i64>(0)
                })
                .expect("conversation id");
            // One preserved raw line each, so a readable row has something to export.
            let wrapper = json!({
                "__cass_historical_raw_json__":
                    format!(r#"{{"type":"user","uuid":"u{cid}","text":"hi"}}"#)
            })
            .to_string();
            conn.execute_compat(
                "INSERT INTO messages(conversation_id, idx, role, author, created_at, content, extra_json, extra_bin) \
                 VALUES(?1, 0, 'user', NULL, 1000, 'hi', ?2, NULL)",
                params![cid, wrapper],
            )
            .expect("insert message");
            ids.insert(external_id, cid);
        }
        // TEXT affinity converts numerics on write but stores a BLOB as-is, so
        // a blob is the mis-typed value that can be planted through SQL.
        conn.execute_compat(
            "UPDATE conversations SET title = X'DEADBEEF' WHERE id = ?1",
            params![ids["sess-title"]],
        )
        .expect("plant title blob");
        conn.execute_compat(
            "UPDATE conversations SET source_path = X'DEADBEEF' WHERE id = ?1",
            params![ids["sess-alias"]],
        )
        .expect("plant source_path blob");
    }

    let target = temp.path().join("recovered-json");
    let out = cass_cmd(&home)
        .args([
            "doctor",
            "--recover-from-archive",
            target.to_str().expect("utf8"),
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--db",
            db_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("run recover");
    assert!(
        out.status.success(),
        "recover failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("recover JSON");
    assert_eq!(envelope["sessions_written"], json!(2), "{envelope:#}");
    assert_eq!(envelope["sessions_skipped"], json!(1), "{envelope:#}");
    assert_eq!(envelope["rows_unreadable"], json!(0), "{envelope:#}");
    assert_eq!(envelope["rows_quarantined"], json!(1), "{envelope:#}");
    assert_eq!(envelope["rows_coerced"], json!(1), "{envelope:#}");
    let sessions = envelope["sessions"].as_array().expect("sessions array");
    let quarantined = sessions
        .iter()
        .find(|s| s["conversation_id"] == json!(ids["sess-alias"]))
        .expect("quarantined row is listed");
    assert!(quarantined["written_path"].is_null(), "{quarantined:#}");
    assert!(
        quarantined["skipped_reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("quarantined canonical row")),
        "{quarantined:#}"
    );
    assert!(
        quarantined["coercions"][0]
            .as_str()
            .is_some_and(|c| c.starts_with("source_path: 4-byte blob")),
        "{quarantined:#}"
    );
    let coerced = sessions
        .iter()
        .find(|s| s["conversation_id"] == json!(ids["sess-title"]))
        .expect("coerced row is listed");
    assert!(coerced["written_path"].is_string(), "{coerced:#}");
    assert!(coerced["skipped_reason"].is_null(), "{coerced:#}");
    assert!(
        coerced["coercions"][0]
            .as_str()
            .is_some_and(|c| c.starts_with("title: 4-byte blob")),
        "{coerced:#}"
    );

    let target_text = temp.path().join("recovered-text");
    let out = cass_cmd(&home)
        .args([
            "doctor",
            "--recover-from-archive",
            target_text.to_str().expect("utf8"),
            "--data-dir",
            data_dir.to_str().expect("utf8"),
            "--db",
            db_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("run recover (text)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("Recovered 2 session(s)"), "{stdout}");
    assert!(
        stdout.contains(
            "0 unreadable, 1 quarantined (identity columns mis-typed), 1 with coerced column types"
        ),
        "{stdout}"
    );
}

#[test]
fn recover_from_archive_keeps_colliding_sessions_and_reports_existing_destinations() {
    use coding_agent_search::franken_sync::params;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path().join("home");
    let data_dir = temp.path().join("data");
    let target = temp.path().join("recovered");
    fs::create_dir_all(&home).expect("home");
    fs::create_dir_all(&data_dir).expect("data dir");
    fs::create_dir_all(&target).expect("recovery dir");
    let db_path = data_dir.join("agent_search.db");
    let mut expected = BTreeMap::new();
    let blocked_id;
    {
        let storage = FrankenStorage::open(&db_path).expect("open db");
        let conn = storage.raw();
        conn.execute_compat(
            "INSERT INTO agents(slug, name, version, kind, created_at, updated_at) \
             VALUES('claude', 'Claude Code', NULL, 'cli', 1000, 1000)",
            params![],
        )
        .expect("insert agent");
        let agent_id: i64 = conn
            .query_row_map("SELECT last_insert_rowid()", params![], |row| {
                row.get_typed::<i64>(0)
            })
            .expect("agent id");
        conn.execute_compat(
            "INSERT INTO sources(id, kind, host_label, created_at, updated_at) \
             VALUES('recovery-remote', 'ssh', 'remote', 1000, 1000)",
            params![],
        )
        .expect("insert remote source");

        // The first row is blocked by an operator-owned file. The remaining
        // rows must still be recovered, even when their readable hints collide.
        for (source, external_id, source_path) in [
            ("local", "blocked-session", "/orig/existing.jsonl"),
            ("local", "shared-session", "/local/same.jsonl"),
            ("recovery-remote", "shared-session", "/remote/same.jsonl"),
            ("local", "branch/a", "/orig/same.jsonl"),
            ("local", "branch?a", "/orig/same.jsonl"),
        ] {
            conn.execute_compat(
                "INSERT INTO conversations(agent_id, source_id, external_id, source_path, started_at) \
                 VALUES(?1, ?2, ?3, ?4, 1000)",
                params![agent_id, source, external_id, source_path],
            )
            .expect("insert conversation");
            let cid: i64 = conn
                .query_row_map("SELECT last_insert_rowid()", params![], |row| {
                    row.get_typed::<i64>(0)
                })
                .expect("conversation id");
            let raw = format!(r#"{{ "type": "user", "uuid": "u{cid}", "text": "verbatim δ" }}"#);
            let wrapper = json!({ "__cass_historical_raw_json__": raw }).to_string();
            conn.execute_compat(
                "INSERT INTO messages(conversation_id, idx, role, created_at, content, extra_json) \
                 VALUES(?1, 0, 'user', 1000, 'verbatim δ', ?2)",
                params![cid, wrapper],
            )
            .expect("insert preserved message");
            expected.insert(cid, format!("{raw}\n"));
        }
        blocked_id = *expected.keys().next().expect("first conversation");
    }

    let blocked_path = target.join(format!(
        "conversation-{blocked_id}__blocked-session__existing.jsonl"
    ));
    let operator_bytes = b"operator-owned recovery evidence\n";
    fs::write(&blocked_path, operator_bytes).expect("existing evidence");
    let mut recovered_paths = BTreeMap::new();

    for (written, conflicts) in [(4, 1), (0, 5)] {
        let out = cass_cmd(&home)
            .args([
                "doctor",
                "--recover-from-archive",
                target.to_str().expect("utf8"),
                "--json",
                "--data-dir",
                data_dir.to_str().expect("utf8"),
                "--db",
                db_path.to_str().expect("utf8"),
            ])
            .output()
            .expect("run recover");
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let envelope: Value = serde_json::from_slice(&out.stdout).expect("recovery JSON");
        assert_eq!(envelope["sessions_written"], json!(written), "{envelope:#}");
        assert_eq!(envelope["lines_written"], json!(written), "{envelope:#}");
        assert_eq!(
            envelope["sessions_skipped"],
            json!(conflicts),
            "{envelope:#}"
        );
        assert_eq!(
            envelope["sessions_conflicted"],
            json!(conflicts),
            "{envelope:#}"
        );
        assert!(
            envelope["next_action"].as_str().is_some_and(|action| {
                action.contains(&format!(
                    "{conflicts} session(s) were not recovered by this run"
                )) && action.contains("empty target directory")
            }),
            "{envelope:#}"
        );
        let sessions = envelope["sessions"].as_array().expect("sessions");
        assert_eq!(sessions.len(), expected.len(), "{envelope:#}");
        for session in sessions {
            let cid = session["conversation_id"]
                .as_i64()
                .expect("conversation id");
            if let Some(path) = session["written_path"].as_str() {
                assert_ne!(cid, blocked_id, "operator-owned file must be refused");
                assert!(session["skipped_reason"].is_null(), "{session:#}");
                assert_eq!(
                    fs::read(path).expect("recovered bytes"),
                    expected[&cid].as_bytes()
                );
                assert!(
                    recovered_paths
                        .insert(cid, Path::new(path).to_path_buf())
                        .is_none()
                );
            } else {
                assert_eq!(session["line_count"], json!(0), "{session:#}");
                assert!(
                    session["skipped_reason"].as_str().is_some_and(|reason| {
                        reason.starts_with("recovery destination already exists")
                    }),
                    "{session:#}"
                );
            }
        }
        assert_eq!(
            fs::read(&blocked_path).expect("preserved evidence"),
            operator_bytes
        );
        assert_eq!(fs::read_dir(&target).expect("recovery files").count(), 5);
    }

    assert_eq!(
        recovered_paths.len(),
        4,
        "one separate file per unblocked row"
    );
    let unique_paths: std::collections::BTreeSet<_> = recovered_paths.values().collect();
    assert_eq!(
        unique_paths.len(),
        4,
        "source and sanitized-ID collisions stay distinct"
    );
    for (cid, path) in recovered_paths {
        assert_eq!(
            fs::read(path).expect("retry preserved bytes"),
            expected[&cid].as_bytes()
        );
    }
}

/// f3grf: indexing one Claude Code session leaves exactly one raw-mirror
/// manifest, linked to its conversation, so a fresh install's doctor has no
/// unlinked evidence to warn about. On main 387ff6bf the pre-parse capture
/// filed a second manifest under the registry name `claude`, and doctor
/// reported source_coverage `warn` plus a critical `coverage_shrink_refusal`
/// for an archive with nothing wrong (macOS RC smoke, 2026-10-24).
#[test]
fn f3grf_indexing_a_claude_session_leaves_one_linked_raw_mirror_manifest() {
    let tracker = PhaseTracker::new(
        "cli_doctor",
        "f3grf_indexing_a_claude_session_leaves_one_linked_raw_mirror_manifest",
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let test_home = temp.path();
    fs::create_dir_all(test_home.join(".git")).expect("create repo boundary");
    let data_dir = test_home.join("cass-data");

    tracker.phase("fixture", "one Claude Code session on disk", || {
        let session = test_home.join(".claude/projects/f3grf/session-f3grf.jsonl");
        fs::create_dir_all(session.parent().expect("session parent")).expect("session dir");
        let user = json!({
            "type": "user", "sessionId": "f3grf", "uuid": "f3grf-u1",
            "timestamp": "2026-10-24T01:00:01Z", "cwd": "/work/f3grf",
            "message": {"role": "user", "content": "f3grf raw mirror fixture"}
        });
        let assistant = json!({
            "type": "assistant", "sessionId": "f3grf", "uuid": "f3grf-a1",
            "parentUuid": "f3grf-u1", "timestamp": "2026-10-24T01:00:02Z", "cwd": "/work/f3grf",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "mirrored once"}]}
        });
        fs::write(&session, format!("{user}\n{assistant}\n")).expect("write session");
    });

    let phase = tracker.start("index", Some("real binary indexes the session"));
    let out = cass_cmd(test_home)
        .args([
            "index",
            "--full",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass index");
    assert!(
        out.status.success(),
        "index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    tracker.end("index", Some("real binary indexes the session"), phase);

    let phase = tracker.start("doctor", Some("coverage ledger has no unlinked manifest"));
    let payload = doctor_check_payload(test_home, &data_dir);
    let coverage = &payload["coverage_summary"];
    assert_eq!(
        coverage["archive_conversation_count"].as_u64(),
        Some(1),
        "{coverage:#}"
    );
    assert_eq!(
        coverage["raw_mirror_manifest_count"].as_u64(),
        Some(1),
        "one Claude source must leave one manifest: {coverage:#}"
    );
    assert_eq!(
        coverage["raw_mirror_db_link_count"].as_u64(),
        Some(1),
        "{coverage:#}"
    );
    assert_eq!(
        coverage["mirror_without_db_link_count"].as_u64(),
        Some(0),
        "{coverage:#}"
    );
    assert_eq!(
        coverage["mirror_alias_of_linked_count"].as_u64(),
        Some(0),
        "{coverage:#}"
    );
    assert_eq!(
        coverage["coverage_reducing_live_source_rebuild_refused"].as_bool(),
        Some(false),
        "{coverage:#}"
    );
    let source_coverage = payload["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"].as_str() == Some("source_coverage"))
        .expect("source_coverage check");
    assert_eq!(
        source_coverage["status"].as_str(),
        Some("pass"),
        "{source_coverage:#}"
    );
    tracker.end(
        "doctor",
        Some("coverage ledger has no unlinked manifest"),
        phase,
    );

    let phase = tracker.start("archive_scan", Some("no coverage_shrink_refusal finding"));
    let out = cass_cmd(test_home)
        .args([
            "doctor",
            "archive-scan",
            "--json",
            "--data-dir",
            data_dir.to_str().expect("utf8"),
        ])
        .output()
        .expect("run cass doctor archive-scan --json");
    let scan: Value = serde_json::from_slice(&out.stdout).expect("archive-scan json");
    let findings = scan["archive_scan"]["findings"]
        .as_array()
        .expect("archive findings");
    let shrink_refusals: Vec<_> = findings
        .iter()
        .filter(|finding| finding["finding_kind"].as_str() == Some("coverage_shrink_refusal"))
        .collect();
    assert!(
        shrink_refusals.is_empty(),
        "a healthy one-session archive must not raise coverage_shrink_refusal: {shrink_refusals:#?}"
    );
    tracker.end(
        "archive_scan",
        Some("no coverage_shrink_refusal finding"),
        phase,
    );
}
