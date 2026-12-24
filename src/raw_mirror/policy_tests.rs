use super::*;

const CHUNK: usize = 256 * 1024;
fn policy(max_bytes: u64) -> RawMirrorRetentionPolicy {
    RawMirrorRetentionPolicy {
        max_bytes,
        min_free_bytes: 0,
    }
}
fn input<'a>(data: &'a Path, source: &'a Path) -> RawMirrorCaptureInput<'a> {
    RawMirrorCaptureInput {
        data_dir: data,
        provider: "codex",
        source_id: "local",
        origin_kind: "local",
        origin_host: None,
        source_path: source,
        db_links: &[],
    }
}
fn transcript(round: usize, bytes: usize) -> Vec<u8> {
    let mut result = Vec::new();
    let mut line = 0;
    while result.len() < bytes {
        result.extend(format!("{{\"type\":\"response_item\",\"round\":{round},\"line\":{line},\"text\":\"append regression\"}}\n").as_bytes());
        line += 1;
    }
    result
}
fn contents(data: &Path, record: &RawMirrorCaptureRecord) -> Vec<u8> {
    read_source_bytes(data, &record.manifest_id).unwrap()
}
fn assert_staging_empty(data: &Path) {
    let tmp = raw_mirror_root(data).join("tmp");
    if tmp.exists() {
        assert_eq!(fs::read_dir(tmp).unwrap().count(), 0);
    }
}

fn run_usage_peer(test_name: &str, root_variable: &str, fixture: &Path) -> Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", test_name, "--nocapture"])
        .env(root_variable, fixture)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::sources::configure_child_process_group(&mut command);
    let output = crate::sources::wait_for_child_output_with_limit(
        command.spawn()?,
        Duration::from_secs(30),
        Some(1024 * 1024),
    )?
    .ok_or_else(|| anyhow!("peer operation exceeded its deadline"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "peer operation failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "peer test did not run: {stdout}"
    );
    Ok(())
}

#[test]
fn frequent_appends_reuse_chunks_and_preserve_every_published_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    let mut expected = transcript(0, 400 * 1024);
    fs::write(&source, &expected).unwrap();
    let cap = 16 * 1024 * 1024;
    let first = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(cap)).unwrap();
    let original = expected.clone();
    for round in 1..=40 {
        let append = transcript(round, 16 * 1024);
        OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(&append)
            .unwrap();
        expected.extend(append);
        let record = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(cap)).unwrap();
        assert_eq!(contents(&data, &record), expected);
        assert!(measured_usage(&raw_mirror_root(&data)).unwrap() <= cap);
        assert_staging_empty(&data);
    }
    assert_eq!(contents(&data, &first), original);
    // Whole-file capture would add tens of MB for this workload.
    assert!(measured_usage(&raw_mirror_root(&data)).unwrap() < 10 * 1024 * 1024);
}

#[test]
fn partial_staging_is_removed_when_the_next_chunk_cannot_fit() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    // Preserve the disk-pressure boundary after adding compression: text that
    // now fits the cap would no longer exercise partial-staging cleanup.
    let mut bytes = vec![0_u8; 256 * 1024];
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"raw-mirror partial staging pressure");
    hasher.finalize_xof().fill(&mut bytes);
    assert!(
        crate::raw_mirror::codec::compress_chunk(&bytes[..32 * 1024])
            .unwrap()
            .len()
            >= 32 * 1024
    );
    fs::write(&source, bytes).unwrap();
    let error = capture(input(&data, &source), 1, 32 * 1024, policy(100 * 1024)).unwrap_err();
    assert!(error.is::<RawMirrorCapturePaused>(), "{error:#}");
    assert_staging_empty(&data);
    assert_eq!(storage_summary(&data).unique_blob_count, 0);
    assert_eq!(storage_summary(&data).manifest_count, 0);
}

#[test]
fn an_unchanged_capture_at_the_cap_is_not_an_outage() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 32 * 1024)).unwrap();
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )
    .unwrap();
    let used = measured_usage(&raw_mirror_root(&data)).unwrap();
    for _ in 0..10 {
        let again = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(used)).unwrap();
        assert!(again.already_present);
        assert_eq!(again.manifest_id, first.manifest_id);
    }
    assert_eq!(measured_usage(&raw_mirror_root(&data)).unwrap(), used);
}

#[test]
#[cfg(unix)]
fn gh538_unchanged_watch_captures_do_not_mutate_the_mirror() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 32 * 1024))?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    let generation_path = root.join(USAGE_GENERATION_FILE);
    let generation = fs::read(&generation_path)?;
    let manifest_path = root.join(&first.manifest_relative_path);
    let manifest = fs::read(&manifest_path)?;
    let manifest_metadata = fs::metadata(&manifest_path)?;
    let tmp_metadata = fs::metadata(root.join("tmp"))?;
    let cache_key = raw_mirror_blob_cache_key(
        &input(&data, &source),
        &fs::metadata(&source)?,
        CHUNK as u64,
        CHUNK,
    );
    let cache_path =
        raw_mirror_blob_cache_path(&root, &cache_key).ok_or_else(|| anyhow!("cache path"))?;
    let cache_metadata = fs::metadata(&cache_path)?;
    let walks = measured_usage_walks(&root);

    for _ in 0..24 {
        // A zero budget proves the cached read cannot fall back to writing.
        let again = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(0))?;
        assert!(again.already_present);
        assert_eq!(again.manifest_id, first.manifest_id);
    }
    assert_eq!(
        fs::read(generation_path)?,
        generation,
        "no-op captures must not fence nonexistent mutations"
    );
    assert_eq!(fs::read(manifest_path)?, manifest);
    assert_eq!(
        fs::metadata(root.join(&first.manifest_relative_path))?.modified()?,
        manifest_metadata.modified()?
    );
    assert_eq!(
        fs::metadata(root.join("tmp"))?.modified()?,
        tmp_metadata.modified()?,
        "no-op capture must not churn staging directories"
    );
    assert_eq!(
        fs::metadata(cache_path)?.modified()?,
        cache_metadata.modified()?
    );
    assert_eq!(measured_usage_walks(&root), walks);
    assert_eq!(contents(&data, &first), fs::read(source)?);
    Ok(())
}

#[test]
fn gh538_refused_watch_captures_do_not_mutate_the_mirror() -> Result<()> {
    type MirrorSnapshot = Vec<(PathBuf, SystemTime, Option<Vec<u8>>)>;
    fn snapshot(root: &Path) -> Result<MirrorSnapshot> {
        let mut entries = Vec::new();
        for entry in walkdir::WalkDir::new(root) {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            let bytes = metadata
                .is_file()
                .then(|| fs::read(entry.path()))
                .transpose()?;
            entries.push((
                entry.path().strip_prefix(root)?.to_path_buf(),
                metadata.modified()?,
                bytes,
            ));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(entries)
    }

    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    let original = transcript(0, 2048);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    let before = snapshot(&root)?;
    let next = temp.path().join("next.jsonl");
    fs::write(&next, transcript(1, 2048))?;

    for refused_policy in [
        policy(0),
        RawMirrorRetentionPolicy {
            max_bytes: u64::MAX,
            min_free_bytes: u64::MAX,
        },
    ] {
        for _ in 0..3 {
            let error = capture(input(&data, &next), CHUNK as u64, CHUNK, refused_policy)
                .expect_err("a new capture must obey both retention and free-space limits");
            assert!(error.is::<RawMirrorCapturePaused>(), "{error:#}");
            assert_eq!(
                snapshot(&root)?,
                before,
                "refused writes must leave files and directory times intact"
            );
        }
    }

    // A cached blob still needs admission before adding a canonical DB link.
    let links = [RawMirrorDbLink {
        conversation_id: Some(538),
        message_count: Some(1),
        source_path: None,
        started_at_ms: None,
    }];
    let error = capture(
        RawMirrorCaptureInput {
            db_links: &links,
            ..input(&data, &source)
        },
        CHUNK as u64,
        CHUNK,
        policy(0),
    )
    .expect_err("manifest growth must be admitted too");
    assert!(error.is::<RawMirrorCapturePaused>(), "{error:#}");
    assert_eq!(
        snapshot(&root)?,
        before,
        "refused metadata must not advance the generation fence"
    );

    OpenOptions::new()
        .append(true)
        .open(&source)?
        .write_all(&transcript(2, 2048))?;
    let error = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(0))
        .expect_err("an appended source must not consume a full mirror");
    assert!(error.is::<RawMirrorCapturePaused>(), "{error:#}");
    assert_eq!(snapshot(&root)?, before);
    assert_eq!(
        contents(&data, &first),
        original,
        "every prior recovery copy remains valid"
    );

    let resumed = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    assert_eq!(contents(&data, &resumed), fs::read(&source)?);
    assert_ne!(
        fs::read(root.join(USAGE_GENERATION_FILE))?,
        before
            .iter()
            .find(|entry| entry.0 == Path::new(USAGE_GENERATION_FILE))
            .and_then(|entry| entry.2.as_ref())
            .expect("baseline generation")
            .as_slice()
    );
    assert_eq!(contents(&data, &first), original);
    Ok(())
}

/// Match the reporter's filesystem cardinality and logical mirror size without
/// allocating 11 GiB: valid manifests share a verified small blob, and sparse
/// abandoned staging represents recoverable work from interrupted captures.
/// The real capture path must account for all of it, not parse or hash it.
#[test]
#[cfg(unix)]
fn gh538_large_mirror_near_cap_reuses_inventory_across_watch_cycles() -> Result<()> {
    const FILES: usize = 20_816;
    const MANIFESTS: usize = 9_523;
    const MIRROR_BYTES: u64 = 11 * 1024 * 1024 * 1024;
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(u64::MAX))?;
    let root = raw_mirror_root(&data);
    let template = read_validated_raw_mirror_manifest(&root, &first.manifest_id)?;
    for index in 1..MANIFESTS {
        let mut manifest = template.clone();
        manifest.original_path = temp
            .path()
            .join(format!("historical-{index}.jsonl"))
            .display()
            .to_string();
        manifest.original_path_blake3 = raw_mirror_original_path_blake3(&manifest.original_path);
        manifest.manifest_id = raw_mirror_manifest_id(
            &manifest.provider,
            &manifest.source_id,
            &manifest.origin_kind,
            manifest.origin_host.as_deref(),
            &manifest.original_path_blake3,
            &manifest.blob_blake3,
        );
        manifest.manifest_blake3 = Some(raw_mirror_manifest_blake3(&manifest));
        fs::write(
            root.join(raw_mirror_manifest_relative_path(&manifest.manifest_id)),
            serde_json::to_vec(&manifest)?,
        )?;
    }
    let existing_files = walkdir::WalkDir::new(&root)
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| entry.file_type().is_file())
        .count();
    let additional_files = FILES
        .checked_sub(existing_files)
        .ok_or_else(|| anyhow!("fixture exceeds file target"))?;
    let remaining = MIRROR_BYTES
        .checked_sub(measured_usage(&root)?)
        .ok_or_else(|| anyhow!("fixture exceeds byte target"))?;
    let abandoned = root.join("tmp/capture.538.1793331900000000000.0");
    fs::create_dir(&abandoned)?;
    for index in 0..additional_files {
        let size = remaining / additional_files as u64
            + u64::from((index as u64) < remaining % additional_files as u64);
        File::create(abandoned.join(format!(".blob.538.{index}.0.tmp")))?.set_len(size)?;
    }
    assert_eq!(measured_usage(&root)?, MIRROR_BYTES);
    let summary = storage_summary(&data);
    assert_eq!(summary.manifest_count, MANIFESTS as u64);
    assert_eq!(summary.invalid_manifest_count, 0);
    forget_measured_usage(&root);

    // Less than 1/8 of the cap remains: the old margin forced a complete walk
    // before every one of these tiny writes despite the conservative budget.
    let cap = MIRROR_BYTES + 128 * 1024 * 1024;
    let mut expected = original.clone();
    let started = std::time::Instant::now();
    for cycle in 1..=12 {
        let append = transcript(cycle, 1024);
        OpenOptions::new()
            .append(true)
            .open(&source)?
            .write_all(&append)?;
        expected.extend(append);
        let record = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(cap))?;
        assert_eq!(
            contents(&data, &record),
            expected,
            "cycle {cycle} must preserve the complete source"
        );
        let generation = fs::read(root.join(USAGE_GENERATION_FILE))?;
        let again = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(cap))?;
        assert_eq!(again.manifest_id, record.manifest_id);
        assert_eq!(fs::read(root.join(USAGE_GENERATION_FILE))?, generation);
    }
    assert_eq!(
        measured_usage_walks(&root),
        1,
        "near-cap watch cycles must reuse the proven upper bound"
    );
    assert_eq!(
        contents(&data, &first),
        original,
        "old recovery evidence survives all cycles"
    );
    assert!(measured_usage(&root)? < cap);

    let used = measured_usage(&root)?;
    let refused_source = temp.path().join("refused.jsonl");
    fs::write(&refused_source, transcript(99, 8192))?;
    for cycle in 0..12 {
        let error = capture(
            input(&data, &refused_source),
            CHUNK as u64,
            CHUNK,
            policy(used + 512),
        )
        .expect_err("a near-cap capture must preserve the resource limit");
        assert!(
            error.is::<RawMirrorCapturePaused>(),
            "cycle {cycle}: {error:#}"
        );
    }
    assert_eq!(
        measured_usage_walks(&root),
        2,
        "one exact refresh must serve repeated proven refusals"
    );
    assert_eq!(
        measured_usage(&root)?,
        used,
        "refused captures must not grow the mirror"
    );
    assert_eq!(
        fs::read_dir(root.join("tmp"))?.count(),
        1,
        "only the original interrupted capture remains"
    );
    eprintln!(
        "GH538 inventory regression: {FILES} seed files, {MANIFESTS} seed manifests, {MIRROR_BYTES} logical bytes; 12 append/no-op cycles and 12 refusals; 2 inventory walks; elapsed={:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn gh538_replacement_shrink_invalidates_a_cached_lower_bound() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 1024))?;
    capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    let auxiliary = root.join("replaceable-cache");
    let _mutation = acquire_raw_mirror_mutation_lock(&root)?;
    note_mutation(&root)?;
    replace_raw_mirror_bytes(&root, &auxiliary, &vec![b'x'; 192 * 1024])?;
    let over_cap = shared_usage(&root, policy(96 * 1024), 4096)?;
    assert!(over_cap > 96 * 1024);
    replace_raw_mirror_bytes(&root, &auxiliary, b"small")?;
    let after = measured_usage(&root)?;
    let cached = shared_usage(&root, policy(96 * 1024), 4096)?;
    assert!(
        cached >= after,
        "the admitted total must remain a conservative upper bound"
    );
    assert!(
        cached + 8192 <= 96 * 1024,
        "a removed cache payload cannot cause a stale refusal"
    );
    Ok(())
}

#[test]
fn gh538_inventory_rejects_excessive_depth_without_unbounded_descriptors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut nested = temp.path().to_path_buf();
    for _ in 0..65 {
        nested.push("d");
        fs::create_dir(&nested)?;
    }
    let error = measured_usage(temp.path()).expect_err("hostile depth must be bounded");
    assert!(
        error.to_string().contains("64 directory levels"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn gh538_cancelled_inventory_is_not_cached_and_does_not_hold_global_mutex() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = ensure_raw_mirror_root(temp.path())?;
    for index in 0..1024 {
        fs::write(root.join(format!("fixture-{index}")), b"x")?;
    }
    let _mutation = acquire_raw_mirror_mutation_lock(&root)?;
    note_mutation(&root)?;
    let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cache_was_locked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress_counter = std::sync::Arc::clone(&completed);
    let cancelled_counter = std::sync::Arc::clone(&completed);
    let locked = std::sync::Arc::clone(&cache_was_locked);
    let (try_cache_tx, try_cache_rx) = std::sync::mpsc::channel();
    let (cache_ready_tx, cache_ready_rx) = std::sync::mpsc::channel();
    let cache_ready_rx = Mutex::new(cache_ready_rx);
    let cache_worker = std::thread::spawn(move || {
        try_cache_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("inventory start");
        let _cache = measured_usage_cache();
        cache_ready_tx.send(()).expect("report cache availability");
    });
    let scope = observe_raw_mirror_io(
        std::sync::Arc::new(move || {
            if progress_counter.fetch_add(1, Ordering::Relaxed) == 0 {
                try_cache_tx
                    .send(())
                    .expect("request independent cache access");
                let available = cache_ready_rx
                    .lock()
                    .expect("cache probe receiver")
                    .recv_timeout(Duration::from_secs(5))
                    .is_ok();
                locked.store(!available, Ordering::Relaxed);
            }
        }),
        std::sync::Arc::new(move || cancelled_counter.load(Ordering::Relaxed) >= 32),
    );
    let error = shared_usage(&root, policy(1024 * 1024), 1)
        .expect_err("inventory must honor cancellation between filesystem operations");
    cache_worker.join().expect("cache access probe");
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::Interrupted)),
        "{error:#}"
    );
    assert_eq!(completed.load(Ordering::Relaxed), 32);
    assert!(
        !cache_was_locked.load(Ordering::Relaxed),
        "slow filesystem I/O must not hold the process-wide usage mutex"
    );
    assert!(
        measured_usage_cache()
            .get(&root)
            .is_none_or(|entry| entry.measured_at.is_none())
    );
    drop(scope);
    assert_eq!(shared_usage(&root, policy(1024 * 1024), 1)?, 1024 + 16);
    assert_eq!(
        measured_usage_walks(&root),
        1,
        "restart must measure all bytes, not reuse a partial walk"
    );
    Ok(())
}

#[test]
fn refused_append_leaves_the_last_recovery_copy_intact() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    let original = transcript(0, 32 * 1024);
    fs::write(&source, &original).unwrap();
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )
    .unwrap();
    let used = measured_usage(&raw_mirror_root(&data)).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(&transcript(1, 16 * 1024))
        .unwrap();
    let error = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(used + 8192),
    )
    .unwrap_err();
    assert!(error.is::<RawMirrorCapturePaused>());
    assert_eq!(contents(&data, &first), original);
    assert_eq!(measured_usage(&raw_mirror_root(&data)).unwrap(), used);
    assert_staging_empty(&data);
}

#[test]
fn growing_source_reads_only_the_admitted_length_and_publishes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, b"initial transcript\n").unwrap();
    let metadata = fs::metadata(&source).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(&transcript(1, 1024 * 1024))
        .unwrap();
    let root = ensure_raw_mirror_root(&data).unwrap();
    let mut staging = Staging::new(&root);
    let mut budget = Budget {
        root: &root,
        source_bytes: metadata.len(),
        policy: policy(2 * 1024 * 1024),
        used: 0,
        reserved: 0,
        inventoried: true,
    };
    let result = prepare_bounded(
        &root,
        &input(&data, &source),
        CaptureSource {
            metadata: &metadata,
            prefix: None,
            rewritten: false,
        },
        1,
        CHUNK,
        &mut staging,
        &mut budget,
    );
    assert!(result.is_err());
    let staged: u64 = staging
        .files
        .iter()
        .map(|(path, _)| fs::metadata(path).unwrap().len())
        .sum();
    assert_eq!(
        staged,
        metadata.len(),
        "do not chase the new megabyte to EOF"
    );
    drop(staging);
    assert_staging_empty(&data);
    assert_eq!(storage_summary(&data).manifest_count, 0);
}

#[test]
fn disk_pressure_pauses_capture_and_recovery_resumes_it() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 1024)).unwrap();
    let pressured = RawMirrorRetentionPolicy {
        max_bytes: u64::MAX,
        min_free_bytes: u64::MAX,
    };
    let error = capture(input(&data, &source), 1, CHUNK, pressured).unwrap_err();
    let diagnostic = error.downcast_ref::<RawMirrorCapturePaused>().unwrap();
    assert!(diagnostic.available_bytes < diagnostic.min_free_bytes);
    assert!(diagnostic.to_string().contains("cass mirror prune"));
    assert_staging_empty(&data);
    let recovered = capture(input(&data, &source), 1, CHUNK, policy(1024 * 1024)).unwrap();
    assert_eq!(contents(&data, &recovered), fs::read(&source).unwrap());
}

#[test]
fn concurrent_captures_share_one_disk_budget() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let mut handles = Vec::new();
    for round in 0..2 {
        let source = temp.path().join(format!("session-{round}.jsonl"));
        fs::write(&source, transcript(round, 64 * 1024)).unwrap();
        let data = data.clone();
        handles.push(std::thread::spawn(move || {
            capture(
                input(&data, &source),
                CHUNK as u64,
                CHUNK,
                policy(110 * 1024),
            )
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|e| e.is::<RawMirrorCapturePaused>())
    );
    assert!(measured_usage(&raw_mirror_root(&data)).unwrap() <= 110 * 1024);
    assert_staging_empty(&data);
}

#[test]
fn whole_blob_and_chunked_captures_remain_mutually_readable() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    let original = transcript(0, 128 * 1024);
    fs::write(&source, &original).unwrap();
    let legacy = super::super::capture_source_file_with_chunk_policy(
        input(&data, &source),
        8 * 1024 * 1024,
        4 * 1024 * 1024,
    )
    .unwrap();
    let bounded = capture(input(&data, &source), 1, 32 * 1024, policy(1024 * 1024)).unwrap();
    assert_eq!(legacy.storage_kind, "whole_blob_v1");
    assert_eq!(bounded.storage_kind, "fixed_chunks_v2");
    assert_eq!(contents(&data, &legacy), original);
    assert_eq!(contents(&data, &bounded), original);
}

#[cfg(unix)]
#[test]
fn persisted_cache_is_still_usable_without_a_source_copy() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 512 * 1024)).unwrap();
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(4 * 1024 * 1024),
    )
    .unwrap();
    let key = raw_mirror_blob_cache_key(
        &input(&data, &source),
        &fs::metadata(&source).unwrap(),
        CHUNK as u64,
        CHUNK,
    );
    BLOB_CAPTURE_CACHE
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .remove(&raw_mirror_blob_source_key(&key));
    let cached = cached_record(&raw_mirror_root(&data), &key).expect("persisted cache hit");
    assert_eq!(cached.source_content_blake3, first.source_content_blake3);
}

#[test]
fn budget_math_fails_closed_on_overflow_and_low_space() {
    let temp = tempfile::tempdir().unwrap();
    let mut budget = Budget {
        root: temp.path(),
        source_bytes: 80,
        policy: policy(u64::MAX),
        used: u64::MAX - 4,
        reserved: 0,
        inventoried: true,
    };
    assert!(budget.reserve_with_available(8, u64::MAX).is_err());
    budget.used = 0;
    budget.policy.min_free_bytes = 100;
    assert!(budget.reserve_with_available(1, 100).is_err());
    assert!(budget.reserve_with_available(1, 4197).is_ok());
    for cap in [4096, 4097, 4098] {
        budget.used = 0;
        budget.policy.max_bytes = cap;
        let result = budget.reserve_with_available(1, 4197);
        if cap < 4097 {
            let error = result.unwrap_err();
            let paused = error.downcast_ref::<RawMirrorCapturePaused>().unwrap();
            assert_eq!(paused.requested_bytes, 4097);
            assert_eq!(paused.source_bytes, 80);
            assert_eq!(budget.used, 0);
        } else {
            result.unwrap();
            assert_eq!(budget.used, 4097);
        }
    }
}

#[cfg(unix)]
#[test]
fn admission_refuses_symlinked_inventory_without_following_it() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    fs::write(&outside, b"private evidence").unwrap();
    let data = temp.path().join("data");
    let root = ensure_raw_mirror_root(&data).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("unexpected")).unwrap();
    assert!(measured_usage(&root).is_err());
    assert_eq!(fs::read(outside).unwrap(), b"private evidence");
}

/// Indexing captured every session after walking the whole mirror, which made
/// a full index quadratic in mirror files. Captures far from the cap share one
/// walk; the shared total still refuses past the cap.
#[test]
fn captures_far_from_the_cap_share_one_inventory_walk() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let cap = 1024 * 1024 * 1024;
    for session in 0..40 {
        let source = temp.path().join(format!("session-{session}.jsonl"));
        fs::write(&source, transcript(session, 2 * 1024)).unwrap();
        capture(input(&data, &source), CHUNK as u64, CHUNK, policy(cap)).unwrap();
    }
    let root = raw_mirror_root(&data);
    assert_eq!(
        measured_usage_walks(&root),
        1,
        "one walk for 40 new sessions"
    );
    assert_eq!(storage_summary(&data).manifest_count, 40);

    // Admission close to the cap measures again, and refuses on the measured
    // total rather than the shared one.
    let used = measured_usage(&root).unwrap();
    let source = temp.path().join("one-more.jsonl");
    fs::write(&source, transcript(99, 16 * 1024)).unwrap();
    let error = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(used + 8192),
    )
    .unwrap_err();
    let paused = error
        .downcast_ref::<RawMirrorCapturePaused>()
        .expect("paused");
    assert_eq!(paused.used_bytes, used);
    assert_eq!(measured_usage_walks(&root), 2);

    // A mirror already far over the cap refuses on the walked bytes without
    // walking again: every capture of a paused archive used to walk it.
    let error = capture(input(&data, &source), CHUNK as u64, CHUNK, policy(used / 4)).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<RawMirrorCapturePaused>()
            .expect("paused")
            .used_bytes,
        used
    );
    assert_eq!(measured_usage_walks(&root), 2);
}

/// A separate writer must invalidate a long-lived process's low inventory.
/// Exercise real capture/publication in both processes, not a synthetic total.
#[test]
fn a_peer_capture_refreshes_usage_before_admitting_another_snapshot() -> Result<()> {
    const PEER_ROOT: &str = "CASS_TEST_RAW_MIRROR_USAGE_PEER_ROOT";
    let peer_root = match dotenvy::var(PEER_ROOT) {
        Ok(path) => Some(PathBuf::from(path)),
        Err(dotenvy::Error::EnvVar(std::env::VarError::NotPresent)) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(fixture) = peer_root {
        let data = fixture.join("data");
        let source = fixture.join("peer.jsonl");
        capture(
            input(&data, &source),
            CHUNK as u64,
            CHUNK,
            policy(1024 * 1024 * 1024),
        )?;
        assert_eq!(storage_summary(&data).manifest_count, 2);
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("original.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(96 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    assert_eq!(measured_usage_walks(&root), 1);
    fs::write(temp.path().join("peer.jsonl"), transcript(1, 192 * 1024))?;

    run_usage_peer(
        "raw_mirror::store::policy::tests::a_peer_capture_refreshes_usage_before_admitting_another_snapshot",
        PEER_ROOT,
        temp.path(),
    )?;

    let after_peer = measured_usage(&root)?;
    assert!(
        after_peer > 96 * 1024,
        "peer must exceed the parent's admission cap"
    );
    let next = temp.path().join("next.jsonl");
    let next_bytes = transcript(2, 1024);
    fs::write(&next, &next_bytes)?;
    let error = capture(input(&data, &next), CHUNK as u64, CHUNK, policy(96 * 1024))
        .expect_err("a peer's bytes must count before another snapshot is admitted");
    let paused = error
        .downcast_ref::<RawMirrorCapturePaused>()
        .ok_or_else(|| anyhow!("expected budget refusal, got {error:#}"))?;
    assert_eq!(paused.used_bytes, after_peer);
    assert_eq!(storage_summary(&data).manifest_count, 2);
    assert_eq!(contents(&data, &first), original);
    assert_eq!(
        measured_usage_walks(&root),
        2,
        "handoff requires a fresh inventory"
    );
    assert_staging_empty(&data);

    let admitted = capture(
        input(&data, &next),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024 * 1024),
    )?;
    assert_eq!(contents(&data, &admitted), next_bytes);
    assert_eq!(storage_summary(&data).manifest_count, 3);
    assert_eq!(
        measured_usage_walks(&root),
        2,
        "same-process capture reuses the new total"
    );
    Ok(())
}

#[test]
fn a_path_alias_cannot_reuse_another_inventory_of_the_same_store() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("first.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(96 * 1024),
    )?;
    let peer = temp.path().join("alias.jsonl");
    fs::write(&peer, transcript(1, 192 * 1024))?;
    let alias = data.join("..").join("data");
    capture(
        input(&alias, &peer),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024 * 1024),
    )?;
    let used = measured_usage(&raw_mirror_root(&data))?;
    assert!(used > 96 * 1024);
    let next = temp.path().join("next.jsonl");
    fs::write(&next, transcript(2, 1024))?;
    let error = capture(input(&data, &next), CHUNK as u64, CHUNK, policy(96 * 1024))
        .expect_err("an alias must not hide another writer's bytes");
    let paused = error
        .downcast_ref::<RawMirrorCapturePaused>()
        .ok_or_else(|| anyhow!("expected budget refusal: {error:#}"))?;
    assert_eq!(paused.used_bytes, used);
    assert_eq!(storage_summary(&data).manifest_count, 2);
    assert_eq!(contents(&data, &first), original);
    Ok(())
}

#[test]
fn a_peer_prune_refreshes_a_cached_refusal_before_the_next_capture() -> Result<()> {
    const PEER_ROOT: &str = "CASS_TEST_RAW_MIRROR_PRUNE_PEER_ROOT";
    let peer_root = match dotenvy::var(PEER_ROOT) {
        Ok(path) => Some(PathBuf::from(path)),
        Err(dotenvy::Error::EnvVar(std::env::VarError::NotPresent)) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(fixture) = peer_root {
        let report = prune(
            &fixture.join("data"),
            RawMirrorPruneOptions {
                older_than_ms: Some(0),
                max_size_bytes: None,
                providers: Vec::new(),
                source_path: None,
                keep_tags: Vec::new(),
                keep_latest: None,
                safety_hold_down_ms: 0,
                apply: true,
            },
        )?;
        assert_eq!(report.applied_manifest_count, 1);
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("first.jsonl");
    fs::write(&source, transcript(0, 192 * 1024))?;
    capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024 * 1024),
    )?;
    let next = temp.path().join("next.jsonl");
    let next_bytes = transcript(1, 1024);
    fs::write(&next, &next_bytes)?;
    let error = capture(input(&data, &next), CHUNK as u64, CHUNK, policy(96 * 1024))
        .expect_err("prime an actual over-budget inventory");
    assert!(error.is::<RawMirrorCapturePaused>());
    run_usage_peer(
        "raw_mirror::store::policy::tests::a_peer_prune_refreshes_a_cached_refusal_before_the_next_capture",
        PEER_ROOT,
        temp.path(),
    )?;
    let root = raw_mirror_root(&data);
    assert!(measured_usage(&root)? < 96 * 1024);
    assert_eq!(storage_summary(&data).manifest_count, 0);
    let captured = capture(input(&data, &next), CHUNK as u64, CHUNK, policy(96 * 1024))?;
    assert_eq!(contents(&data, &captured), next_bytes);
    assert_eq!(storage_summary(&data).manifest_count, 1);
    assert!(measured_usage(&root)? <= 96 * 1024);
    Ok(())
}

#[test]
fn direct_manifest_link_growth_counts_before_the_next_admission() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("first.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(96 * 1024),
    )?;
    let links = (1..=2048)
        .map(|id| RawMirrorDbLink {
            conversation_id: Some(id),
            message_count: Some(1),
            source_path: None,
            started_at_ms: None,
        })
        .collect::<Vec<_>>();
    merge_manifest_db_links(&data, &first.manifest_relative_path, &links)?;
    let root = raw_mirror_root(&data);
    let used = measured_usage(&root)?;
    assert!(
        used > 96 * 1024,
        "the real metadata update must exceed the cap"
    );
    let next = temp.path().join("next.jsonl");
    fs::write(&next, transcript(1, 1024))?;
    let error = capture(input(&data, &next), CHUNK as u64, CHUNK, policy(96 * 1024))
        .expect_err("metadata growth must count against capture admission");
    let paused = error
        .downcast_ref::<RawMirrorCapturePaused>()
        .ok_or_else(|| anyhow!("expected budget refusal: {error:#}"))?;
    assert_eq!(paused.used_bytes, used);
    assert_eq!(measured_usage_walks(&root), 2);
    assert_eq!(storage_summary(&data).manifest_count, 1);
    assert_eq!(contents(&data, &first), original);
    Ok(())
}

#[test]
fn malformed_or_exhausted_usage_generations_preserve_existing_snapshots() -> Result<()> {
    let mut exhausted = b"CASSRMU1".to_vec();
    exhausted.extend_from_slice(&u64::MAX.to_le_bytes());
    for invalid in [b"bad".to_vec(), b"WRONGTAG00000000".to_vec(), exhausted] {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let source = temp.path().join("first.jsonl");
        let original = transcript(0, 1024);
        fs::write(&source, &original)?;
        let first = capture(
            input(&data, &source),
            CHUNK as u64,
            CHUNK,
            policy(1024 * 1024),
        )?;
        let path = raw_mirror_root(&data).join(USAGE_GENERATION_FILE);
        fs::write(&path, &invalid)?;
        let error = capture(
            input(&data, &source),
            CHUNK as u64,
            CHUNK,
            policy(1024 * 1024),
        )
        .expect_err("an invalid coordination record cannot authorize mutation");
        assert!(
            error.to_string().contains("raw-mirror usage generation"),
            "{error:#}"
        );
        assert_eq!(
            fs::read(&path)?,
            invalid,
            "invalid evidence must stay intact"
        );
        assert_eq!(contents(&data, &first), original);
        assert_eq!(storage_summary(&data).manifest_count, 1);
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_symlinked_usage_generation_is_refused_and_preserves_its_target() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("first.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    let generation = root.join(USAGE_GENERATION_FILE);
    fs::rename(&generation, root.join("generation-retained"))?;
    let outside = temp.path().join("outside-evidence");
    let mut bytes = b"CASSRMU1".to_vec();
    bytes.extend_from_slice(&41_u64.to_le_bytes());
    fs::write(&outside, &bytes)?;
    std::os::unix::fs::symlink(&outside, &generation)?;
    let error = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )
    .expect_err("coordination cannot follow a symlink");
    assert!(
        error.to_string().contains("raw-mirror usage generation"),
        "{error:#}"
    );
    assert_eq!(fs::read(&outside)?, bytes);
    assert_eq!(contents(&data, &first), original);
    assert_eq!(storage_summary(&data).manifest_count, 1);
    Ok(())
}

#[test]
#[cfg(unix)]
fn replacing_a_hardlinked_usage_generation_preserves_the_other_file() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let source = temp.path().join("first.jsonl");
    let original = transcript(0, 1024);
    fs::write(&source, &original)?;
    let first = capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    let root = raw_mirror_root(&data);
    let generation = root.join(USAGE_GENERATION_FILE);
    fs::rename(&generation, root.join("generation-retained"))?;
    let outside = temp.path().join("outside-evidence");
    let mut bytes = b"CASSRMU1".to_vec();
    bytes.extend_from_slice(&41_u64.to_le_bytes());
    fs::write(&outside, &bytes)?;
    fs::hard_link(&outside, &generation)?;
    fs::write(&source, transcript(1, 2048))?;
    capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024),
    )?;
    assert_eq!(
        fs::read(&outside)?,
        bytes,
        "publication must never write through a hard link"
    );
    assert_ne!(fs::read(&generation)?, bytes);
    assert_eq!(contents(&data, &first), original);
    assert_eq!(storage_summary(&data).manifest_count, 2);
    Ok(())
}

/// A prune in this process deletes files the shared total still counts, so the
/// next admission must walk again instead of refusing on the stale total.
#[test]
fn a_prune_drops_the_shared_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.jsonl");
    fs::write(&source, transcript(0, 4 * 1024)).unwrap();
    capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024 * 1024),
    )
    .unwrap();
    let root = raw_mirror_root(&data);
    assert_eq!(measured_usage_walks(&root), 1);
    let report = prune(
        &data,
        RawMirrorPruneOptions {
            older_than_ms: Some(0),
            max_size_bytes: None,
            providers: Vec::new(),
            source_path: None,
            keep_tags: Vec::new(),
            keep_latest: None,
            safety_hold_down_ms: 0,
            apply: true,
        },
    )
    .unwrap();
    assert_eq!(report.applied_manifest_count, 1, "{report:?}");
    assert_eq!(
        measured_usage_walks(&root),
        0,
        "the prune dropped the shared total"
    );
    fs::write(&source, transcript(1, 4 * 1024)).unwrap();
    capture(
        input(&data, &source),
        CHUNK as u64,
        CHUNK,
        policy(1024 * 1024 * 1024),
    )
    .unwrap();
    assert_eq!(
        measured_usage_walks(&root),
        1,
        "the next admission walked again"
    );
}

/// GH #542: a refused capture removes what it staged, so it must not count
/// against the next one. That one would be refused although it fits, and its
/// source read again on every run.
#[test]
fn gh542_a_refused_capture_leaves_room_for_a_smaller_one() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let (large, small) = (
        temp.path().join("large.jsonl"),
        temp.path().join("small.jsonl"),
    );
    // Incompressible, so that one chunk takes more than the whole small copy.
    let mut noise = vec![0_u8; 2 * CHUNK];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    fs::write(&large, noise).unwrap();
    fs::write(&small, transcript(1, 1024)).unwrap();
    let refusal = |source: &Path, cap: u64| {
        let error = capture(input(&data, source), 1, CHUNK, policy(cap)).unwrap_err();
        assert_staging_empty(&data);
        *error.downcast_ref::<RawMirrorCapturePaused>().unwrap()
    };
    // Room for one chunk of the large source and the first of the small one.
    let first_chunk = refusal(&large, 1).requested_bytes;
    let cap = first_chunk + refusal(&small, 1).requested_bytes + 1024;
    let refused = refusal(&large, cap);
    assert_eq!(
        refused.needed_bytes - refused.requested_bytes,
        first_chunk,
        "the large capture staged one chunk before its refusal"
    );
    let stored = capture(input(&data, &small), 1, CHUNK, policy(cap))
        .expect("the refused capture holds no space");
    assert_eq!(contents(&data, &stored), fs::read(&small).unwrap());
    assert!(measured_usage(&raw_mirror_root(&data)).unwrap() <= cap);
}

/// GH #542: a refusal says how much the capture needed so far. A later run
/// can then tell that it would be refused again without reading the source.
#[test]
fn gh542_refusal_bound_predicts_the_next_refusal_and_never_exceeds_the_need() {
    let temp = tempfile::tempdir().unwrap();
    let (data, source) = (temp.path().join("data"), temp.path().join("rollout.jsonl"));
    fs::write(&source, transcript(1, 1024 * 1024)).unwrap();
    let root = raw_mirror_root(&data);
    let mut bounds = Vec::new();
    let admitted = (1..500)
        .map(|blocks| blocks * 4096)
        .find(|&cap| {
            let error = match capture(input(&data, &source), 1, CHUNK, policy(cap)) {
                Ok(_) => return true,
                Err(error) => error,
            };
            let paused = *error.downcast_ref::<RawMirrorCapturePaused>().unwrap();
            assert!(paused.needed_bytes >= paused.requested_bytes);
            let before = measured_usage(&root).unwrap();
            let again = refused_again(&data, policy(cap), paused.needed_bytes, 77)
                .unwrap()
                .expect("nothing changed since the refusal");
            assert_eq!(again.source_bytes, 77);
            assert_eq!(again.max_bytes, cap);
            assert_eq!(measured_usage(&root).unwrap(), before);
            assert_staging_empty(&data);
            bounds.push(paused.needed_bytes);
            false
        })
        .expect("the transcript fits below the last cap");
    assert!(bounds.is_sorted(), "{bounds:?}");
    let (first, last) = (bounds[0], bounds[bounds.len() - 1]);
    assert!(
        first < last,
        "a capture that got further reports more: {bounds:?}"
    );
    assert!(
        last <= admitted,
        "{last} exceeds the {admitted} that sufficed"
    );
    assert!(
        refused_again(&data, policy(u64::MAX), last, 77)
            .unwrap()
            .is_none(),
        "room for the bound means that the source is tried again"
    );
    assert!(
        refused_again(&temp.path().join("absent"), policy(0), last, 77)
            .unwrap()
            .is_none(),
        "no mirror, no refusal"
    );
}

/// A session written anew on every save is charged for the chunks a capture
/// adds, not for its size. A capture that does not fit stages nothing and
/// leaves the earlier ones as they were.
#[test]
fn the_budget_charges_a_rewritten_session_for_its_new_chunks() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let source = temp.path().join("session.json");
    let root = raw_mirror_root(&data);
    // About 3.5 MB of distinct lines; the header changes length on every save.
    let saved = |save: usize| {
        let mut text = format!(
            "{{\"lastUsedAt\":{save},\"tokens\":{},\"messages\":[\n",
            10_usize.pow(save as u32)
        );
        for id in 0..40_000 + 2 * save {
            let digest = blake3::hash(&id.to_le_bytes()).to_hex();
            text.push_str(&format!("{{\"id\":{id},\"text\":\"{digest}\"}},\n"));
        }
        text.push_str("{}]}");
        text.into_bytes()
    };
    let first_content = saved(0);
    fs::write(&source, &first_content).unwrap();
    let first = capture_rewritten(input(&data, &source), policy(1 << 30)).unwrap();
    assert_eq!(first.storage_kind, "content_chunks_v1");
    let used = measured_usage(&root).unwrap();
    // Another whole copy would not fit in the room the next capture gets.
    let room = 1024 * 1024;
    assert!(used > room, "{used}");

    let second_content = saved(1);
    fs::write(&source, &second_content).unwrap();
    let second = capture_rewritten(input(&data, &source), policy(used + room))
        .expect("the changed chunks fit");
    assert!(!second.already_present);
    let full = measured_usage(&root).unwrap();
    assert!(full - used < room, "{} bytes added", full - used);

    fs::write(&source, saved(2)).unwrap();
    let error = capture_rewritten(input(&data, &source), policy(full + 4096)).unwrap_err();
    assert!(
        error.downcast_ref::<RawMirrorCapturePaused>().is_some(),
        "{error:#}"
    );
    assert_staging_empty(&data);
    assert_eq!(measured_usage(&root).unwrap(), full);
    assert_eq!(contents(&data, &first), first_content);
    assert_eq!(contents(&data, &second), second_content);
}
