use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture(bytes: &[u8]) -> Result<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("rollout-prefix.jsonl");
    fs::write(&path, bytes)?;
    Ok((directory, path))
}

fn snapshot(path: &Path) -> Result<StablePrefixSnapshot> {
    StablePrefixSnapshot::capture(path, 1024 * 1024, None, None)?
        .context("fixture must have a complete prefix")
}

fn conversation(path: &Path, contents: &[&str]) -> NormalizedConversation {
    NormalizedConversation {
        agent_slug: "codex".into(),
        external_id: Some("original-session".into()),
        title: None,
        workspace: None,
        source_path: path.to_path_buf(),
        started_at: None,
        ended_at: None,
        metadata: serde_json::json!({}),
        messages: contents
            .iter()
            .enumerate()
            .map(|(index, text)| NormalizedMessage {
                idx: index as i64,
                role: "assistant".into(),
                author: None,
                created_at: Some(index as i64),
                content: (*text).into(),
                extra: serde_json::json!({}),
                snippets: Vec::new(),
                invocations: Vec::new(),
            })
            .collect(),
    }
}

#[test]
fn exact_boundary_and_digest_cover_only_newline_terminated_records() -> Result<()> {
    for tail in [
        b"{\"cut\":".as_slice(),
        b"{\"valid\":true}".as_slice(),
        b"\xf0\x9f".as_slice(),
    ] {
        let prefix = b"{\"first\":true}\r\n{\"second\":true}\n";
        let bytes = [prefix.as_slice(), tail].concat();
        let (_directory, path) = fixture(&bytes)?;
        let captured = snapshot(&path)?;
        assert_eq!(fs::read(captured.path())?, prefix);
        assert_eq!(captured.receipt.admitted_bytes, bytes.len() as u64);
        assert_eq!(captured.receipt.committed_bytes, prefix.len() as u64);
        assert_eq!(
            captured.receipt.blake3,
            blake3::hash(prefix).to_hex().to_string()
        );
        assert!(captured.receipt_for(None, None)?.partial);
        assert_eq!(fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn boundary_hash_survives_buffer_edges_and_a_large_unfinished_tail() -> Result<()> {
    for boundary in [
        COPY_BUFFER_BYTES - 1,
        COPY_BUFFER_BYTES,
        COPY_BUFFER_BYTES + 1,
    ] {
        let mut bytes = vec![b'a'; boundary - 1];
        bytes.push(b'\n');
        let prefix = bytes.clone();
        bytes.extend(vec![b'z'; COPY_BUFFER_BYTES * 2 + 7]);
        let (_directory, path) = fixture(&bytes)?;
        let captured = snapshot(&path)?;
        assert_eq!(captured.receipt.committed_bytes, boundary as u64);
        assert_eq!(fs::read(captured.path())?, prefix);
        assert_eq!(
            captured.receipt.blake3,
            blake3::hash(&prefix).to_hex().to_string()
        );
    }
    Ok(())
}

#[test]
fn continuous_appends_cannot_extend_the_admitted_read() -> Result<()> {
    let bytes = b"{\"original\":true}\n".repeat(12_000);
    let (_directory, path) = fixture(&bytes)?;
    let appended = AtomicUsize::new(0);
    let tick = || {
        let sequence = appended.fetch_add(1, Ordering::Relaxed);
        writeln!(
            OpenOptions::new().append(true).open(&path).unwrap(),
            "{{\"later\":{sequence}}}"
        )
        .unwrap();
    };
    let captured =
        StablePrefixSnapshot::capture(&path, 1024 * 1024, None, Some(&tick))?.context("prefix")?;
    assert!(appended.load(Ordering::Relaxed) > 1);
    assert!(fs::metadata(&path)?.len() > bytes.len() as u64);
    assert_eq!(captured.receipt.admitted_bytes, bytes.len() as u64);
    assert_eq!(fs::read(captured.path())?, bytes);
    captured.validate(Some(&tick))?;
    assert!(captured.receipt_for(None, None)?.partial);
    Ok(())
}

#[test]
fn edits_replacement_and_truncation_never_pass_as_appends() -> Result<()> {
    for mutation in [
        "same-size",
        "append-and-rewrite",
        "truncate",
        "regrow",
        "replace",
        "symlink",
    ] {
        let original = b"{\"original\":true}\n";
        let (_directory, path) = fixture(original)?;
        let captured = snapshot(&path)?;
        let mtime = fs::metadata(&path)?.modified()?;
        match mutation {
            "same-size" | "append-and-rewrite" | "regrow" => {
                if mutation == "regrow" {
                    OpenOptions::new().write(true).open(&path)?.set_len(0)?;
                }
                fs::write(&path, b"{\"modified\":true}\n")?;
                if mutation == "append-and-rewrite" {
                    OpenOptions::new()
                        .append(true)
                        .open(&path)?
                        .write_all(b"{\"later\":true}\n")?;
                }
            }
            "truncate" => OpenOptions::new().write(true).open(&path)?.set_len(1)?,
            "replace" | "symlink" => {
                let retained = path.with_extension("retained");
                fs::rename(&path, &retained)?;
                if mutation == "replace" {
                    fs::write(&path, original)?;
                } else {
                    std::os::unix::fs::symlink(retained, &path)?;
                }
            }
            _ => unreachable!(),
        }
        File::open(&path)?.set_modified(mtime)?;
        assert!(captured.validate(None).is_err(), "{mutation}");
        assert!(captured.receipt.validate_source().is_err(), "{mutation}");
    }
    Ok(())
}

#[test]
fn gh597_persisted_device_change_rebinds_only_after_verifying_the_retained_prefix() -> Result<()> {
    for provider in StablePrefixProvider::ALL {
        let bytes = b"{\"original\":true}\n";
        let (_directory, path) = fixture(bytes)?;
        let captured = StablePrefixSnapshot::capture_for(provider, &path, 1024, None, None)?
            .context("complete prefix")?;
        let mut parsed = conversation(&path, &["original"]);
        parsed.agent_slug = provider.slug().to_owned();
        let current = captured.receipt_for(Some(&parsed), None)?;
        let mut saved = current.clone();
        saved.device ^= 1;
        assert!(saved.validate_source().is_err());
        let observation = serde_json::json!({provider.observation_key(): saved});
        set_previous_prefix_receipt_for(provider, &path, Some(&observation.to_string()))?;
        let rebound = take_previous_prefix_receipt_for(provider, &path)?
            .context("persisted receipt was admitted")?;
        assert_eq!(rebound, current, "only the remounted device may change");
        assert_eq!(fs::read(&path)?, bytes);

        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"{\"appended\":true}\n")?;
        let next = StablePrefixSnapshot::capture_for(provider, &path, 1024, Some(&rebound), None)?
            .context("appended source")?;
        let mut appended = conversation(&path, &["original", "appended"]);
        appended.agent_slug = provider.slug().to_owned();
        let receipt = next.receipt_for(Some(&appended), Some(&rebound))?;
        assert_eq!(receipt.device, current.device);
        assert_eq!(receipt.inode, current.inode);
        assert_eq!(receipt.message_count, 2);
        assert!(receipt.committed_bytes > current.committed_bytes);
        receipt.validate_source()?;
        let observation = serde_json::json!({provider.observation_key(): receipt});
        set_previous_prefix_receipt_for(provider, &path, Some(&observation.to_string()))?;
        assert_eq!(
            take_previous_prefix_receipt_for(provider, &path)?,
            Some(receipt)
        );
    }
    Ok(())
}

#[test]
fn gh597_device_change_cannot_rebind_a_rewritten_truncated_or_replaced_source() -> Result<()> {
    for provider in StablePrefixProvider::ALL {
        for mutation in [
            "rewrite",
            "truncate",
            "replace-modified",
            "replace-truncated",
            "symlink",
            "lock",
        ] {
            let bytes = b"{\"original\":true}\n";
            let (_directory, path) = fixture(bytes)?;
            let captured = StablePrefixSnapshot::capture_for(provider, &path, 1024, None, None)?
                .context("complete prefix")?;
            let mut saved = captured.receipt_for(None, None)?;
            saved.device ^= 1;
            let mut held_lock = None;
            match mutation {
                "rewrite" => fs::write(&path, b"{\"modified\":true}\n")?,
                "truncate" => OpenOptions::new().write(true).open(&path)?.set_len(1)?,
                "replace-modified" | "replace-truncated" | "symlink" => {
                    let retained = path.with_extension("retained");
                    fs::rename(&path, &retained)?;
                    if mutation == "replace-modified" {
                        fs::write(&path, b"{\"modified\":true}\n{\"appended\":true}\n")?;
                    } else if mutation == "replace-truncated" {
                        fs::write(&path, b"{\"orig")?;
                    } else {
                        std::os::unix::fs::symlink(retained, &path)?;
                    }
                }
                "lock" => {
                    let file = File::open(&path)?;
                    file.try_lock()?;
                    held_lock = Some(file);
                }
                _ => unreachable!(),
            }
            let observation = serde_json::json!({provider.observation_key(): saved});
            assert!(
                set_previous_prefix_receipt_for(provider, &path, Some(&observation.to_string()))
                    .is_err(),
                "{provider:?}: {mutation}"
            );
            assert!(take_previous_prefix_receipt_for(provider, &path)?.is_none());
            if let Some(file) = held_lock {
                file.unlock()?;
            }
        }
    }
    Ok(())
}

#[test]
fn gh614_persisted_inode_replacement_rebinds_only_with_matching_prefix_and_monotonic_length()
-> Result<()> {
    for provider in StablePrefixProvider::ALL {
        for append_more in [false, true] {
            let original = b"{\"original\":true}\n";
            let (_directory, path) = fixture(original)?;
            let original_mtime = fs::metadata(&path)?.modified()?;
            let captured = StablePrefixSnapshot::capture_for(provider, &path, 1024, None, None)?
                .context("complete prefix")?;
            let mut parsed = conversation(&path, &["original"]);
            parsed.agent_slug = provider.slug().to_owned();
            let prior = captured.receipt_for(Some(&parsed), None)?;

            // Replace the file via rename + fresh write (new inode), optionally
            // growing it and preserving the original mtime as in a batch copy.
            let retained = path.with_extension("retained");
            fs::rename(&path, &retained)?;
            let mut replacement = original.to_vec();
            if append_more {
                replacement.extend_from_slice(b"{\"appended\":true}\n");
            }
            fs::write(&path, &replacement)?;
            File::open(&path)?.set_modified(original_mtime)?;
            let (new_device, new_inode) = identity(&fs::metadata(&path)?)?;
            assert_ne!(
                new_inode, prior.inode,
                "replacement must occupy a new inode"
            );

            // Strict validation of the stale receipt must still reject the new inode.
            assert!(prior.validate_source().is_err());

            // Persisted receipt revalidation verifies the full committed prefix
            // and rebinds to the replacement's (device, inode).
            let observation = serde_json::json!({provider.observation_key(): prior});
            set_previous_prefix_receipt_for(provider, &path, Some(&observation.to_string()))?;
            let rebound = take_previous_prefix_receipt_for(provider, &path)?
                .context("persisted receipt was admitted after prefix-verified replacement")?;
            assert_eq!(rebound.device, new_device);
            assert_eq!(rebound.inode, new_inode);
            assert_eq!(rebound.committed_bytes, prior.committed_bytes);
            assert_eq!(rebound.admitted_bytes, prior.admitted_bytes);
            assert_eq!(rebound.blake3, prior.blake3);

            // Subsequent capture + receipt uses the rebound identity and indexes
            // any appended tail cleanly.
            let next =
                StablePrefixSnapshot::capture_for(provider, &path, 1024, Some(&rebound), None)?
                    .context("rebound replacement snapshot")?;
            let mut updated = if append_more {
                conversation(&path, &["original", "appended"])
            } else {
                conversation(&path, &["original"])
            };
            updated.agent_slug = provider.slug().to_owned();
            let receipt = next.receipt_for(Some(&updated), Some(&rebound))?;
            assert_eq!(receipt.device, new_device);
            assert_eq!(receipt.inode, new_inode);
            assert_eq!(receipt.committed_bytes, replacement.len() as u64);
            assert_eq!(receipt.message_count, if append_more { 2 } else { 1 });
            receipt.validate_source()?;
        }
    }
    Ok(())
}

#[test]
fn gh597_rebinding_does_not_relax_live_snapshot_or_delivery_identity() -> Result<()> {
    let bytes = b"{\"original\":true}\n";
    let (_directory, path) = fixture(bytes)?;
    let mut captured = snapshot(&path)?;
    let current = captured.receipt.clone();
    captured.receipt.device ^= 1;
    assert!(captured.validate(None).is_err());
    {
        let _delivery = PrefixDeliveryGuard::enter(captured.receipt.clone());
        assert!(!guarded_prefix_delivery(&path));
        assert!(
            captured
                .receipt
                .validate_opened_source(&captured.file)
                .is_err()
        );
    }
    let observation = serde_json::json!({"codex_prefix": captured.receipt});
    set_previous_prefix_receipt(&path, Some(&observation.to_string()))?;
    let rebound = take_previous_prefix_receipt(&path)?.context("rebound receipt")?;
    assert_eq!(rebound, current);

    let admitted = StablePrefixSnapshot::capture(&path, 1024, Some(&rebound), None)?
        .context("rebound snapshot")?;
    fs::rename(&path, path.with_extension("retained"))?;
    fs::write(&path, bytes)?;
    assert!(admitted.validate(None).is_err());
    assert!(StablePrefixSnapshot::capture(&path, 1024, Some(&rebound), None).is_err());
    let _delivery = PrefixDeliveryGuard::enter(rebound);
    assert!(!guarded_prefix_delivery(&path));
    Ok(())
}

#[test]
fn advisory_lock_revokes_prefix_admission_and_delivery() -> Result<()> {
    let (_directory, path) = fixture(b"{\"original\":true}\n")?;
    let captured = snapshot(&path)?;
    let _delivery = PrefixDeliveryGuard::enter(captured.receipt.clone());
    assert!(guarded_prefix_delivery(&path));
    let lock = File::open(&path)?;
    lock.try_lock()?;
    assert!(!can_attempt(&path, 1024));
    assert!(!guarded_prefix_delivery(&path));
    assert!(captured.validate(None).is_err());
    lock.unlock()?;
    assert!(guarded_prefix_delivery(&path));
    // A second reader asking at the same moment is not a writer.
    lock.try_lock_shared()?;
    assert!(can_attempt(&path, 1024));
    assert!(guarded_prefix_delivery(&path));
    captured.validate(None)?;
    Ok(())
}

#[test]
fn capture_is_private_and_reconstruction_keeps_the_original_boundary() -> Result<()> {
    let bytes = b"{\"first\":true}\n{\"tail\":";
    let (_directory, path) = fixture(bytes)?;
    let captured = snapshot(&path)?;
    assert_eq!(
        fs::metadata(captured.path())?.permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(
        fs::metadata(captured.path().parent().unwrap())?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"true}\n")?;
    let reconstructed = captured.receipt.capture_view()?;
    assert_eq!(fs::read(reconstructed.path())?, b"{\"first\":true}\n");
    assert_eq!(fs::read(captured.path())?, fs::read(reconstructed.path())?);
    Ok(())
}

#[test]
fn cross_scan_overlap_and_message_projection_must_both_extend() -> Result<()> {
    let (_directory, path) = fixture(b"{\"first\":true}\n")?;
    let first = snapshot(&path)?;
    let prior = first.receipt_for(Some(&conversation(&path, &["first"])), None)?;
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"{\"second\":true}\n")?;
    let second = StablePrefixSnapshot::capture(&path, 1024, Some(&prior), None)?.unwrap();
    let next = second.receipt_for(
        Some(&conversation(&path, &["first", "second"])),
        Some(&prior),
    )?;
    assert!(next.committed_bytes > prior.committed_bytes);
    assert_eq!(next.message_count, 2);
    for contents in [&["second", "first"][..], &["revised"][..], &[][..]] {
        assert!(
            second
                .receipt_for(Some(&conversation(&path, contents)), Some(&prior))
                .is_err()
        );
    }
    fs::write(&path, b"{\"other\":true}\n{\"second\":true}\n")?;
    assert!(StablePrefixSnapshot::capture(&path, 1024, Some(&prior), None).is_err());
    Ok(())
}

#[test]
fn append_verifies_overlap_at_and_across_copy_buffer_edges() -> Result<()> {
    for boundary in [
        COPY_BUFFER_BYTES - 1,
        COPY_BUFFER_BYTES,
        COPY_BUFFER_BYTES + 1,
    ] {
        let mut bytes = vec![b' '; boundary - 3];
        bytes.extend_from_slice(b"{}\n");
        // The receipt covers only the complete record. The following byte
        // is part of the old admission, but may become a complete new record.
        bytes.push(b'{');
        let (_directory, path) = fixture(&bytes)?;
        let prior = snapshot(&path)?.receipt;
        assert_eq!(prior.committed_bytes, boundary as u64);
        let suffix = b"}\n{}\n";
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(suffix)?;
        bytes.extend_from_slice(suffix);
        let next = StablePrefixSnapshot::capture(&path, 1024 * 1024, Some(&prior), None)?
            .context("completed append")?;
        assert_eq!(fs::read(next.path())?, bytes);
        assert_eq!(next.receipt.blake3, blake3::hash(&bytes).to_hex().as_str());
    }
    Ok(())
}

#[test]
fn append_cannot_certify_a_rewrite_between_overlap_check_and_copy() -> Result<()> {
    // Mutate non-message metadata of the already published record. Checking
    // only the parsed message projection cannot catch this rewrite.
    let original = b"{\"metadata\":\"a\"}\n";
    let (_directory, path) = fixture(original)?;
    let prior = snapshot(&path)?.receipt;
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"{\"more\":true}\n")?;

    let ticks = AtomicUsize::new(0);
    let edit = || {
        if ticks.fetch_add(1, Ordering::Relaxed) == 0 {
            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all(b"{\"metadata\":\"b\"}\n").unwrap();
        }
    };
    let error = match StablePrefixSnapshot::capture(&path, 1024, Some(&prior), Some(&edit)) {
        Err(error) => error,
        Ok(_) => anyhow::bail!("new receipt accepted bytes that diverge from the durable prefix"),
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::Interrupted)
    );
    Ok(())
}

#[test]
fn publication_invalidation_retains_overlap_without_delivery_authority() -> Result<()> {
    let (_directory, path) = fixture(b"{\"first\":true}\n")?;
    let captured = snapshot(&path)?;
    let receipt = captured.receipt_for(Some(&conversation(&path, &["first"])), None)?;
    let saved = serde_json::json!({
        "publication_invalidated": true, "watch_published": false,
        "codex_prefix": receipt, "producer_contract": "fixture",
    })
    .to_string();
    set_previous_prefix_receipt(&path, Some(&saved))?;
    assert!(current_prefix_receipt(&path).is_none());
    assert!(!guarded_prefix_delivery(&path));
    assert_eq!(take_previous_prefix_receipt(&path)?, Some(receipt));
    assert!(take_previous_prefix_receipt(&path)?.is_none());
    fs::write(&path, b"{\"other\":true}\n")?;
    assert!(set_previous_prefix_receipt(&path, Some(&saved)).is_err());
    Ok(())
}

#[test]
fn receipt_scope_is_thread_bound_and_completion_does_not_admit_active_delivery() -> Result<()> {
    let (_directory, path) = fixture(b"{\"first\":true}\n")?;
    let captured = snapshot(&path)?;
    {
        let _guard = PrefixDeliveryGuard::enter(captured.receipt.clone());
        assert!(guarded_prefix_delivery(&path));
        let foreign_thread = path.clone();
        assert!(
            !std::thread::spawn(move || guarded_prefix_delivery(&foreign_thread))
                .join()
                .unwrap()
        );
        {
            let _complete = PrefixDeliveryGuard::enter_completion(captured.receipt.clone());
            assert!(current_prefix_receipt(&path).is_some());
            assert!(!guarded_prefix_delivery(&path));
        }
        assert!(guarded_prefix_delivery(&path));
    }
    assert!(current_prefix_receipt(&path).is_none());
    Ok(())
}

#[test]
fn unsupported_formats_empty_input_and_budget_edges_keep_strict_semantics() -> Result<()> {
    let (directory, path) = fixture(b"{\"first\":true}\n")?;
    let bytes = fs::read(&path)?;
    assert!(can_attempt(&path, bytes.len() as u64));
    assert!(!can_attempt(&path, bytes.len() as u64 - 1));
    assert!(StablePrefixSnapshot::capture(&path, bytes.len() as u64 - 1, None, None).is_err());
    for name in ["session.jsonl", "rollout-old.json", "rollout-old.jsonl.zst"] {
        let other = directory.path().join(name);
        fs::write(&other, &bytes)?;
        assert!(!eligible(&other));
        assert!(!can_attempt(&other, 1024));
    }
    fs::write(&path, b"")?;
    assert!(StablePrefixSnapshot::capture(&path, 1024, None, None)?.is_none());
    fs::write(&path, b"{\"valid\":true}")?;
    assert!(!can_attempt(&path, 1024));
    let error = match StablePrefixSnapshot::capture(&path, 1024, None, None) {
        Err(error) => error,
        Ok(_) => anyhow::bail!("an active first record without LF must retain retry debt"),
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::UnexpectedEof),
    );
    Ok(())
}

#[test]
fn previously_live_abandoned_tail_returns_to_existing_inactive_eof_policy() -> Result<()> {
    let bytes = b"{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"first\"}}\n{\"cut\":";
    let (directory, path) = fixture(bytes)?;
    let first = snapshot(&path)?;
    let mut parsed = conversation(&path, &["first"]);
    parsed.messages[0].role = "user".into();
    parsed.messages[0].created_at = None;
    let prior = first.receipt_for(Some(&parsed), None)?;
    assert!(prior.partial);
    File::open(&path)?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))?;
    let recovered = StablePrefixSnapshot::capture(&path, 1024, Some(&prior), None)?.unwrap();
    assert_eq!(fs::read(recovered.path())?, bytes);
    let receipt = recovered.receipt_for(Some(&parsed), Some(&prior))?;
    assert!(receipt.inactive_eof);
    assert!(!receipt.partial);
    assert_eq!(receipt.committed_bytes, bytes.len() as u64);

    // Exercise the real pinned parser and CASS enrichment on that private EOF
    // view; both receive the original inactivity decision via preserved mtime.
    let ctx = super::super::ScanContext::with_roots(
        directory.path().join("data"),
        vec![super::super::ScanRoot::local(path.clone())],
        None,
    );
    let saved = serde_json::json!({"codex_prefix": prior}).to_string();
    let mut before = |source: &super::super::DiscoveredSourceFile| {
        set_previous_prefix_receipt(&source.source_path, Some(&saved)).unwrap();
        true
    };
    let mut conversations = Vec::new();
    let mut completed = 0;
    let mut complete = |done: &franken_agent_detection::SourceCompletion| {
        let receipt = current_prefix_receipt(&done.source.source_path).unwrap();
        assert!(!receipt.partial);
        assert!(receipt.inactive_eof);
        completed += 1;
        Ok(())
    };
    super::super::Connector::scan_with_source_boundaries(
        &super::super::CodexConnector::new(),
        &ctx,
        &mut franken_agent_detection::SourceScanHooks {
            should_scan_source: Some(&mut before),
            on_source_complete: Some(&mut complete),
        },
        &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        },
    )?;
    assert_eq!(completed, 1);
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "first");
    assert_eq!(fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn header_only_and_blank_prefixes_do_not_fabricate_completions() -> Result<()> {
    for bytes in [
        b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"header-only\"}}\n".as_slice(),
        b"\n\n".as_slice(),
    ] {
        let (directory, path) = fixture(bytes)?;
        let ctx = super::super::ScanContext::with_roots(
            directory.path().join("data"),
            vec![super::super::ScanRoot::local(path)],
            None,
        );
        let mut complete = |_: &franken_agent_detection::SourceCompletion| {
            panic!("zero-output source must not invent completion authority");
        };
        super::super::Connector::scan_with_source_boundaries(
            &super::super::CodexConnector::new(),
            &ctx,
            &mut franken_agent_detection::SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |_| panic!("zero-output source must not invent a conversation"),
        )?;
    }
    Ok(())
}

#[test]
fn a_content_check_stands_only_after_the_settling_margin() {
    let changed = (1_700_000_000, 999_999_999);
    let at = 1_700_000_000 * 1_000_000_000 + 999_999_999;
    for (checked, settled) in [
        (i128::MIN, false),
        (at - SETTLED_SOURCE_NS, false),
        (at, false),
        (at + SETTLED_SOURCE_NS - 1, false),
        (at + SETTLED_SOURCE_NS, true),
        (at + 100 * SETTLED_SOURCE_NS, true),
    ] {
        assert_eq!(settled_before(checked, changed), settled, "{checked}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gh557_a_settled_prefix_is_read_once_until_the_file_changes() -> Result<()> {
    fn read_chars() -> Result<u64> {
        // This thread only, so parallel tests do not count.
        fs::read_to_string("/proc/thread-self/io")?
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .context("per-thread read accounting lacks rchar")?
            .trim()
            .parse()
            .context("invalid per-thread read count")
    }
    fn check(receipt: &StablePrefixReceipt) -> Result<(bool, u64)> {
        let before = read_chars()?;
        let valid = receipt.validate_source().is_ok();
        Ok((valid, read_chars()?.saturating_sub(before)))
    }
    let first = format!("{{\"text\":\"{}\"}}\n", "x".repeat(512 * 1024));
    let (_directory, path) = fixture(first.as_bytes())?;
    let receipt = snapshot(&path)?.receipt_for(None, None)?;
    let whole = receipt.committed_bytes;
    let settle = || std::thread::sleep(std::time::Duration::from_millis(2_100));

    settle();
    forget_checked_prefix(&path)?;
    let (valid, reads) = check(&receipt)?;
    assert!(valid && reads >= whole, "the first check read {reads}");
    let (valid, reads) = check(&receipt)?;
    assert!(valid && reads < 4096, "a settled recheck read {reads}");

    // An append leaves the prefix valid, but only its content can show that.
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"{\"later\":true}\n")?;
    let (valid, reads) = check(&receipt)?;
    assert!(valid && reads >= whole, "after an append it read {reads}");
    settle();
    assert!(check(&receipt)?.0);
    assert!(check(&receipt)?.1 < 4096);

    // The same size and mtime do not hide a rewrite, now or once settled.
    let modified = fs::metadata(&path)?.modified()?;
    let mut writer = OpenOptions::new().write(true).open(&path)?;
    writer.seek(SeekFrom::Start(20))?;
    writer.write_all(b"y")?;
    writer.set_modified(modified)?;
    assert!(!check(&receipt)?.0);
    settle();
    assert!(!check(&receipt)?.0);
    assert!(!check(&receipt)?.0, "a failed check must not be remembered");

    // Another prefix of the same file is its own check.
    writer.seek(SeekFrom::Start(20))?;
    writer.write_all(b"x")?;
    settle();
    assert!(check(&receipt)?.0);
    let mut wrong = receipt.clone();
    wrong.blake3 = blake3::hash(b"other").to_hex().to_string();
    assert!(!check(&wrong)?.0);
    let longer = snapshot(&path)?.receipt_for(None, None)?;
    assert!(longer.committed_bytes > whole);
    assert!(check(&longer)?.0);
    Ok(())
}

#[test]
fn retained_descriptor_receipt_allows_appends_and_rejects_object_substitution() -> Result<()> {
    let original = b"{\"original\":true}\n";
    let (directory, path) = fixture(original)?;
    let captured = snapshot(&path)?;
    let receipt = captured.receipt_for(None, None)?;
    let mut opened = File::open(&path)?;
    receipt.validate_opened_source(&opened)?;
    assert_eq!(opened.stream_position()?, receipt.committed_bytes);

    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"{\"later\":true}\n")?;
    receipt.validate_opened_source(&opened)?;
    opened.rewind()?;
    let mut admitted = Vec::new();
    (&mut opened)
        .take(receipt.committed_bytes)
        .read_to_end(&mut admitted)?;
    assert_eq!(admitted, original);

    let foreign = directory.path().join("rollout-foreign.jsonl");
    fs::write(&foreign, fs::read(&path)?)?;
    assert!(
        receipt
            .validate_opened_source(&File::open(&foreign)?)
            .is_err(),
        "identical bytes in another opened object are not the admitted descriptor"
    );
    let retained = path.with_extension("retained");
    fs::rename(&path, &retained)?;
    fs::rename(&foreign, &path)?;
    assert!(
        receipt.validate_opened_source(&opened).is_err(),
        "the retained object cannot certify a replacement at its original name"
    );

    fs::rename(&path, directory.path().join("replacement-retained"))?;
    fs::rename(&retained, &path)?;
    receipt.validate_opened_source(&opened)?;
    let modified = fs::metadata(&path)?.modified()?;
    let mut writer = OpenOptions::new().write(true).open(&path)?;
    writer.write_all(b"{\"modified\":true}\n")?;
    writer.set_modified(modified)?;
    assert!(
        receipt.validate_opened_source(&opened).is_err(),
        "restoring mtime cannot hide a rewrite of the admitted bytes"
    );
    Ok(())
}
