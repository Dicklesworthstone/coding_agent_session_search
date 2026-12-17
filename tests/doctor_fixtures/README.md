# Doctor recovery fixtures

The 27 `fm-*` directories describe failure modes. Each contains a README.
The layout tests check these descriptions. The executable recovery cases
live in `tests/doctor_fixtures_round_trip.rs`.

## Round-trip contract

For a reversible repair, reproduce the damage on an isolated copy, inspect
it without writes, authorize the specific repair, then verify the repaired
state. Use the recorded run ID with `cass doctor --undo <run-id> --json`
(`cass doctor undo` in the older specifications). Require a byte-identical
restoration. Check permissions and sidecars separately. Irreversible
cleanup must refuse undo.

These cases start with a saved journal and backup. Separate CLI processes
inspect the run and restore the file. They check a config write, quarantined
TUI state and a synthetic orphan WAL, including a second undo, a WAL that
reappeared, and missing and altered backups. The WAL cases use inert bytes
in a directory without a database. They give no evidence about live WAL
replay, locks or the safety of automatic WAL cleanup.

## Coverage of the named specifications

These groups describe the operation exercised by the corresponding unit
tests in `src/doctor_chokepoint.rs`. Names omit the common `fm-` prefix.

| Operation | Specifications |
| --- | --- |
| Quarantine with CLI undo coverage here | `tui-state-json-corrupt`, `storage-stale-wal-shm` |
| Quarantine in a unit test | `storage-pragma-integrity-fail`, `storage-frankensqlite-openread-cursor`, `indexer-lexical-publish-atomic-swap-failure`, `daemon-stale-pidfile`, `daemon-socket-stale`, `models-missing-files`, `models-checksum-mismatch`, `connectors-malformed-session-json`, `pages-key-management-nonce-type`, `indexer-semantic-vector-partial-build`, `indexer-backup-retention-overflow`, `search-embedder-registry-failure`, `sources-toml-malformed` |
| File or marker write in a unit test | `bookmarks-stale-source-path`, `update_check-clock-rollback`, `storage-db-bloat`, `search-fsvi-not-found`, `analytics-token-rollup-gap`, `cli_robot-introspect-golden-drift`, `storage-fixable-corruption`, `search-empty-fast-unwrap`, `connectors-aider-external-id-collision`, `analytics-frankensqlite-aggregate-only` |
| Directory creation in a unit test | `html_export-output-not-writable` |
| Source text check | `cli_robot-schema-version-missing-doctor-root` |

None of these groups establishes end-to-end diagnosis and automatic
repair for every listed mode. For real CLI refusals, journal interruptions,
repair fingerprints, locks and candidate rollback, see `tests/cli_doctor.rs`
and `tests/doctor_e2e_runner.rs`.
