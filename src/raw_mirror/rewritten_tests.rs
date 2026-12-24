//! Captures of session files that their agent writes anew on every save.
use super::append_tests::read_capture;
use super::*;
use std::fs;
use std::path::Path;

fn input<'a>(data: &'a Path, source: &'a Path, provider: &'a str) -> RawMirrorCaptureInput<'a> {
    RawMirrorCaptureInput {
        data_dir: data,
        provider,
        source_id: "local",
        origin_kind: "local",
        origin_host: None,
        source_path: source,
        db_links: &[],
    }
}

/// Message `id` as one line. The digests keep equal chunks from being chance.
fn message(id: usize) -> String {
    let text = blake3::hash(&id.to_le_bytes()).to_hex();
    format!("{{\"id\":{id},\"text\":\"{text}\"}}")
}

/// The file after one save: a header whose length changes, then the messages.
fn saved(save: usize, ids: impl Iterator<Item = usize>, document: bool) -> Vec<u8> {
    let messages: Vec<_> = ids.map(message).collect();
    let header = format!(
        "\"lastUsedAt\":{save},\"tokens\":{}",
        10_usize.pow(save as u32 % 9)
    );
    if document {
        format!("{{{header},\"messages\":[\n{}\n]}}", messages.join(",\n")).into_bytes()
    } else {
        format!("{{{header}}}\n{}\n", messages.join("\n")).into_bytes()
    }
}

#[test]
fn saves_of_a_rewritten_session_share_what_did_not_change() {
    for (name, provider) in [
        ("session.json", "gemini"),
        ("ui_messages.JSON", "cline"),
        ("session.jsonl", "craft_agent"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (data, fixed) = (dir.path().join("data"), dir.path().join("fixed"));
        let source = dir.path().join(name);
        let mut captures = Vec::new();
        let mut first_bytes = 0;
        for save in 0..12 {
            // Two messages more per save. The eighth save also drops 40 old
            // ones from the middle, as a compaction does.
            let dropped = if save >= 8 { 4_000..4_040 } else { 0..0 };
            let ids = (0..12_000 + 2 * save).filter(|id| !dropped.contains(id));
            let content = saved(save, ids, name != "session.jsonl");
            fs::write(&source, &content).unwrap();
            let capture = capture_source_file(input(&data, &source, provider)).unwrap();
            assert_eq!(capture.storage_kind, "content_chunks_v1", "{name}");
            assert!(!capture.already_present);
            let again = capture_source_file(input(&data, &source, provider)).unwrap();
            assert_eq!(again.manifest_id, capture.manifest_id);
            assert!(again.already_present);
            // Control: the same saves in chunks at fixed offsets.
            capture_source_file_with_chunk_policy(
                input(&fixed, &source, provider),
                256 * 1024,
                256 * 1024,
            )
            .unwrap();
            captures.push((capture, content));
            if save == 0 {
                first_bytes = storage_summary(&data).total_blob_bytes;
            }
        }
        let summary = storage_summary(&data);
        assert_eq!(summary.manifest_count, 12);
        assert_eq!(summary.invalid_manifest_count, 0);
        assert_eq!(summary.missing_blob_count, 0);
        assert_eq!(summary.orphan_blob_count, 0);
        let growth = (summary.total_blob_bytes - first_bytes) / 11;
        assert!(
            growth < first_bytes / 4,
            "{name}: {growth} bytes per save, first capture {first_bytes}"
        );
        let fixed_bytes = storage_summary(&fixed).total_blob_bytes;
        assert!(
            fixed_bytes > 2 * summary.total_blob_bytes,
            "{name}: {} bytes, with fixed offsets {fixed_bytes}",
            summary.total_blob_bytes
        );
        for (capture, content) in &captures {
            assert_eq!(&read_capture(&data, capture), content, "{name}");
            let verified = verify_source_capture(&data, &capture.manifest_id).unwrap();
            assert_eq!(verified.chunk_count, capture.chunk_count);
        }
    }
}

#[test]
fn an_unchanged_file_keeps_the_capture_an_earlier_version_made() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("session.json");
    let content = saved(1, 0..2_000, true);
    fs::write(&source, &content).unwrap();
    let earlier = store::capture_source_file(input(&data, &source, "gemini")).unwrap();
    assert_eq!(earlier.storage_kind, "whole_blob_v1");

    let unchanged = capture_source_file(input(&data, &source, "gemini")).unwrap();
    assert_eq!(unchanged.manifest_id, earlier.manifest_id);
    assert!(unchanged.already_present);
    assert_eq!(storage_summary(&data).manifest_count, 1);

    let grown = saved(2, 0..2_001, true);
    fs::write(&source, &grown).unwrap();
    let next = capture_source_file(input(&data, &source, "gemini")).unwrap();
    assert_eq!(next.storage_kind, "content_chunks_v1");
    assert_eq!(read_capture(&data, &earlier), content);
    assert_eq!(read_capture(&data, &next), grown);
}

#[test]
fn other_files_keep_their_layout() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let large = saved(1, 0..12_000, true);
    for (name, provider, content, kind) in [
        ("small.json", "gemini", &large[..60_000], "whole_blob_v1"),
        ("empty.json", "gemini", &large[..0], "whole_blob_v1"),
        ("store.db", "opencode", &large[..], "whole_blob_v1"),
        ("log.jsonl", "claude_code", &large[..], "fixed_chunks_v2"),
    ] {
        let source = dir.path().join(name);
        fs::write(&source, content).unwrap();
        let capture = capture_source_file(input(&data, &source, provider)).unwrap();
        assert_eq!(capture.storage_kind, kind, "{name}");
        assert_eq!(read_capture(&data, &capture), content, "{name}");
    }
}

#[test]
fn damaged_content_chunk_metadata_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("session.json");
    fs::write(&source, saved(1, 0..12_000, true)).unwrap();
    let capture = capture_source_file(input(&data, &source, "gemini")).unwrap();
    let descriptor = fs::read(data.join("raw-mirror/v1").join(&capture.blob_relative_path));
    let storage: serde_json::Value = serde_json::from_slice(&descriptor.unwrap()).unwrap();
    validate_content_storage_metadata(&storage).unwrap();

    type Damage = fn(&mut serde_json::Value);
    let damages: [(&str, Damage); 7] = [
        ("unknown kind", |storage| {
            storage["kind"] = "content_chunks_v2".into();
        }),
        // The chunks differ in size, which the fixed layout must not accept.
        ("fixed kind", |storage| {
            storage["kind"] = "fixed_chunks_v2".into();
        }),
        ("chunk above the limit", |storage| {
            storage["chunk_size_bytes"] = 4_096.into();
        }),
        ("limit above the codec's", |storage| {
            storage["chunk_size_bytes"] = (4 * 1024 * 1024 + 1).into();
        }),
        ("missing chunk", |storage| {
            storage["chunks"].as_array_mut().unwrap().pop();
        }),
        ("no encoding", |storage| {
            let chunk = storage["chunks"][0].as_object_mut().unwrap();
            chunk.remove("encoding");
        }),
        ("empty chunk", |storage| {
            storage["chunks"][0]["content_size_bytes"] = 0.into();
        }),
    ];
    for (name, damage) in damages {
        let mut damaged = storage.clone();
        damage(&mut damaged);
        assert!(
            validate_content_storage_metadata(&damaged).is_err(),
            "{name}"
        );
    }
}

/// Prune treats captures cut by content like any other: the chunks a kept
/// capture shares stay, the rest goes, and what is kept still restores.
#[test]
fn prune_keeps_the_chunks_a_kept_capture_shares() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("session.json");
    let mut captures = Vec::new();
    for save in 0..4 {
        let content = saved(save, 0..12_000 + 2 * save, true);
        fs::write(&source, &content).unwrap();
        let capture = capture_source_file(input(&data, &source, "gemini")).unwrap();
        assert_eq!(capture.storage_kind, "content_chunks_v1");
        captures.push((capture, content));
    }
    let before = storage_summary(&data);
    let report = prune(
        &data,
        RawMirrorPruneOptions {
            older_than_ms: None,
            max_size_bytes: None,
            providers: Vec::new(),
            source_path: None,
            keep_tags: Vec::new(),
            keep_latest: Some(1),
            safety_hold_down_ms: 0,
            apply: true,
        },
    )
    .unwrap();
    assert_eq!(report.applied_manifest_count, 3, "{report:?}");
    let after = storage_summary(&data);
    assert_eq!(after.manifest_count, 1);
    assert_eq!(after.invalid_manifest_count, 0);
    // Nothing that the kept capture needs is gone, nothing that only the
    // others needed is left.
    assert_eq!(after.missing_blob_count, 0);
    assert_eq!(after.orphan_blob_count, 0);
    assert!(after.total_blob_bytes < before.total_blob_bytes);
    let (latest, content) = captures.last().unwrap();
    assert_eq!(&read_capture(&data, latest), content);
    let verified = verify_source_capture(&data, &latest.manifest_id).unwrap();
    assert_eq!(verified.chunk_count, latest.chunk_count);
}

/// A chunk whose bytes no longer match their digest is refused, by a restore
/// and by verification.
#[test]
fn a_damaged_chunk_of_a_capture_cut_by_content_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("session.json");
    fs::write(&source, saved(1, 0..12_000, true)).unwrap();
    let capture = capture_source_file(input(&data, &source, "gemini")).unwrap();
    assert_eq!(capture.storage_kind, "content_chunks_v1");
    verify_source_capture(&data, &capture.manifest_id).unwrap();
    let root = data.join("raw-mirror/v1");
    let descriptor = fs::read(root.join(&capture.blob_relative_path)).unwrap();
    let storage: serde_json::Value = serde_json::from_slice(&descriptor).unwrap();
    let chunk = storage["chunks"][1]["blob_relative_path"].as_str().unwrap();
    let mut bytes = fs::read(root.join(chunk)).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(root.join(chunk), bytes).unwrap();
    assert!(read_source_bytes(&data, &capture.manifest_id).is_err());
    assert!(verify_source_capture(&data, &capture.manifest_id).is_err());
}
