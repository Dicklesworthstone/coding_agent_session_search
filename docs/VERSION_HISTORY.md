# Version History

This document tracks schema versions and breaking changes for cass archives and databases.

## Schema Versions

### Database Schema

The current storage schema is **24**. Each step commits a row to
`_schema_migrations`. The writer then updates `meta.schema_version`.
Read both markers when diagnosing an interrupted upgrade.

| Storage version | Change |
|-----------------|--------|
| 24 | Semantic coverage and per-conversation invalidation tracking |
| 23 | Forgotten conversation tombstones |
| 22 | Forgotten source tombstones |
| 21 | Conversation context index |
| 20 | Conversation external tail lookup |
| 13 | Combined base schema for fresh databases |

See the [full migration table and offline upgrade instructions](../README.md#database-schema-migrations).
The in-place compatibility check starts at v13. For earlier versions,
preserve the original archive and use a compatible writer to inspect it.

### Encryption Config Schema

Encrypted archives use a versioned config.json format.

| Version | Date | Changes |
|---------|------|---------|
| 2 | Current | Added recovery key slots, HKDF support |
| 1 | 2024-Q3 | Initial format with Argon2id + AES-256-GCM |

## Version Compatibility Matrix

| cass Version | DB Schema | Encryption Format | Notes |
|--------------|-----------|-------------------|-------|
| 0.12.0 | 24 | — | Unicode lexical index may require a separate rebuild |
| 0.11.0 | 23 | — | Keep this binary for a v23 snapshot restore |
| 0.1.x | 5-8 | 1-2 | Historical |
| 0.0.x | 1-4 | - | Pre-encryption, requires rebuild |

## Breaking Changes

### 0.1.50 - Source Provenance
- Added `sources` table for tracking import sources
- Migration: Automatic, adds table with default local source

### 0.1.40 - Encryption
- Introduced encrypted export format
- Breaking: Exported archives now require password

### 0.1.30 - Workspace Support
- Added `workspaces` table
- Migration: Automatic, extracts workspaces from conversation paths

## Upgrading

### Database Upgrades

Ordinary writable storage opens apply pending migrations. Rehearse on a
separate complete copy before indexing the live archive. A logical export
uses the [reviewed v20–v23 import paths](LOGICAL_ARCHIVE.md#reviewed-restoration-into-v24)
only with explicit `--allow-compatible-schema`.

### Archive Decryption

Old archives (v1) are compatible with current code:

```rust
use coding_agent_search::pages::encrypt::decrypt_archive;

// Works with both v1 and v2 archives
let data = decrypt_archive(&archive_path, password)?;
```

## Data Preservation

Make an offline snapshot before upgrading. Automatic backups depend on the
operation. Preserve the main file and all sidecars together. Earlier steps
may have committed even when the command returns an error.

## Testing Version Compatibility

The DSR gate can select the `gh596_` library and `cli_index` cases for
version markers, interrupted migration and refusal. The
`unicode_lexical_schema_upgrade_rebuilds_from_canonical_archive` integration
test covers the independent lexical schema change.

## Future Versions

Planned changes for future versions:

### Encryption v3 (Planned)
- Additional KDF algorithms
- Key rotation support

## FAQ

### Can I open old archives with new versions?
Yes, all encryption v1+ archives are forward compatible.

### What if migration fails?
Stop writers, preserve the failed copy and inspect the version markers. For
rollback, restore the entire pre-upgrade snapshot with its matching binary.

### How do I check my database version?

```bash
cass status --json | jq '.database.schema'
```

### Can I downgrade?
Use the old executable on its matching pre-upgrade snapshot. Opening a
newer archive with an older writer risks losing changes.
