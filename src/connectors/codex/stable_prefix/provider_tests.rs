use super::*;
use serde_json::json;

#[test]
fn receipt_provider_binding_preserves_legacy_codex_and_refuses_cross_parser_markers() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("rollout-shared-name.jsonl");
    fs::write(&path, b"{\"record\":true}\n")?;
    let mut receipts = Vec::new();
    for provider in StablePrefixProvider::ALL {
        let snapshot = StablePrefixSnapshot::capture_for(provider, &path, 1024, None, None)?
            .context("complete record")?;
        let receipt = snapshot.receipt_for(None, None)?;
        let encoded = serde_json::to_value(&receipt)?;
        match provider {
            StablePrefixProvider::Codex => {
                assert!(!encoded.as_object().unwrap().contains_key("provider"))
            }
            _ => assert_eq!(encoded["provider"], provider.slug()),
        }
        let observation = json!({provider.observation_key(): encoded.clone()});
        assert_eq!(observation_receipt(&observation)?, Some(receipt.clone()));
        assert_eq!(
            metadata_receipt(&json!({"cass": {provider.metadata_key(): encoded}}))?,
            Some(receipt.clone())
        );
        let other = match provider {
            StablePrefixProvider::Codex => StablePrefixProvider::ClaudeCode,
            _ => StablePrefixProvider::Codex,
        };
        assert!(
            set_previous_prefix_receipt_for(other, &path, Some(&observation.to_string())).is_err()
        );
        assert!(take_previous_prefix_receipt_for(other, &path)?.is_none());
        let _delivery = PrefixDeliveryGuard::enter(receipt.clone());
        assert!(guarded_prefix_delivery_for(provider, &path));
        assert!(!guarded_prefix_delivery_for(other, &path));
        receipts.push(receipt);
    }
    assert!(observation_receipt(&json!({"codex_prefix":receipts[1]})).is_err());
    assert!(observation_receipt(&json!({"claude_prefix":receipts[0]})).is_err());
    assert!(
        observation_receipt(&json!({"codex_prefix":receipts[0],"claude_prefix":receipts[1]}))
            .is_err()
    );
    assert!(metadata_receipt(&json!({"cass":{"codex_stable_prefix":receipts[1]}})).is_err());
    assert!(
        metadata_receipt(
            &json!({"cass":{"codex_stable_prefix":receipts[0],"claude_stable_prefix":receipts[1]}})
        )
        .is_err()
    );
    let mut unknown = serde_json::to_value(&receipts[1])?;
    unknown["provider"] = json!("other_jsonl");
    assert!(observation_receipt(&json!({"claude_prefix":unknown})).is_err());
    assert!(metadata_receipt(&json!({"cass":"corrupt"})).is_err());
    assert!(observation_receipt(&json!({"claude_prefix":null})).is_err());
    Ok(())
}

#[test]
fn rebinding_a_parsed_copy_changes_only_the_named_source() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let copy = directory.path().join("rollout-copy.jsonl");
    let original = directory.path().join("removed/rollout-original.jsonl");
    fs::write(&copy, b"{\"record\":true}\n")?;
    for provider in StablePrefixProvider::ALL {
        let snapshot = StablePrefixSnapshot::capture_for(provider, &copy, 1024, None, None)?
            .context("complete record")?;
        let mut expected = snapshot.receipt_for(None, None)?;
        let parsed = json!({"cass": {provider.metadata_key(): serde_json::to_value(&expected)?}});

        let mut metadata = parsed.clone();
        rebind_metadata_source(&mut metadata, &copy, &original)?;
        expected.source_path = original.clone();
        assert_eq!(metadata_receipt(&metadata)?, Some(expected));

        // Evidence about another file must not be renamed.
        let mut foreign = parsed.clone();
        assert!(rebind_metadata_source(&mut foreign, &original, &copy).is_err());
        assert_eq!(foreign, parsed);
    }
    let mut without_evidence = json!({"cass": {"origin": {"kind": "local"}}});
    let before = without_evidence.clone();
    rebind_metadata_source(&mut without_evidence, &copy, &original)?;
    assert_eq!(without_evidence, before);
    Ok(())
}

#[test]
fn claude_admission_does_not_expand_codex_or_sidecar_eligibility() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("session.jsonl");
    fs::write(&path, b"{\"type\":\"user\"}\n")?;
    assert!(can_attempt_for(
        StablePrefixProvider::ClaudeCode,
        &path,
        1024
    ));
    assert!(!can_attempt(&path, 1024));
    let sidecar = directory
        .path()
        .join("claude-code-sessions")
        .join("session.jsonl");
    fs::create_dir_all(sidecar.parent().unwrap())?;
    fs::write(&sidecar, b"{\"type\":\"user\"}\n")?;
    assert!(!can_attempt_for(
        StablePrefixProvider::ClaudeCode,
        &sidecar,
        1024
    ));
    let rewritten = directory.path().join("session.json");
    fs::write(&rewritten, b"{\"messages\":[]}\n")?;
    assert!(!can_attempt_for(
        StablePrefixProvider::ClaudeCode,
        &rewritten,
        1024
    ));
    assert_eq!(
        StablePrefixProvider::from_slug("claude_code"),
        Some(StablePrefixProvider::ClaudeCode)
    );
    for provider in ["claude", "opencode", "unknown"] {
        assert!(StablePrefixProvider::from_slug(provider).is_none());
    }
    for provider in [StablePrefixProvider::PiAgent, StablePrefixProvider::Omp] {
        assert_eq!(
            StablePrefixProvider::from_slug(provider.slug()),
            Some(provider)
        );
        assert!(can_attempt_for(provider, &path, 1024));
        assert!(!can_attempt_for(provider, &rewritten, 1024));
        let database = directory.path().join("session.sqlite");
        fs::write(&database, b"SQLite format 3\0")?;
        assert!(!can_attempt_for(provider, &database, 1024));
    }
    Ok(())
}

#[test]
fn pi_family_source_budget_configuration_rejects_unbounded_or_malformed_values() {
    for (value, expected) in [
        ("1", 1),
        (" 512 ", 512),
        ("1073741824", PI_FAMILY_MAX_CONFIGURED_SOURCE_BYTES),
    ] {
        assert_eq!(parse_pi_family_source_read_budget(value).unwrap(), expected);
    }
    for value in [
        "",
        " ",
        "0",
        "-1",
        "+1",
        "1.5",
        "100MiB",
        "1073741825",
        "18446744073709551616",
    ] {
        let error = parse_pi_family_source_read_budget(value)
            .unwrap_err()
            .to_string();
        assert!(error.contains(PI_FAMILY_SOURCE_LIMIT_ENV));
        assert!(error.contains("1 through 1073741824"));
    }
}

/// A refused Claude Code, Pi or Oh My Pi transcript used to be reported as a
/// Codex source. Each refusal names its own tool and keeps its error kind,
/// which callers read to tell a retryable change from a budget refusal.
#[test]
fn refusals_name_the_tool_whose_source_was_refused_and_keep_their_kind() -> Result<()> {
    let tools = [
        (StablePrefixProvider::Codex, "Codex"),
        (StablePrefixProvider::ClaudeCode, "Claude Code"),
        (StablePrefixProvider::PiAgent, "Pi Agent"),
        (StablePrefixProvider::Omp, "Oh My Pi"),
    ];
    for (provider, name) in tools {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rollout-refused.jsonl");
        fs::write(&path, b"{\"record\":true}\n")?;

        let oversized = match StablePrefixSnapshot::capture_for(provider, &path, 4, None, None) {
            Ok(_) => anyhow::bail!("{name}: a source over its byte budget was admitted"),
            Err(error) => error,
        };
        assert_eq!(
            oversized.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::FileTooLarge),
            "{oversized:#}"
        );
        assert_eq!(
            oversized.to_string(),
            format!("{name} prefix source exceeds its admitted byte budget")
        );

        let receipt = StablePrefixSnapshot::capture_for(provider, &path, 1024, None, None)?
            .context("complete record")?
            .receipt_for(None, None)?;
        fs::write(&path, b"")?;
        let shrunk =
            match StablePrefixSnapshot::capture_for(provider, &path, 1024, Some(&receipt), None) {
                Ok(_) => anyhow::bail!("{name}: a source behind its receipt was admitted"),
                Err(error) => error,
            };
        assert_eq!(
            shrunk.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::Interrupted),
            "{shrunk:#}"
        );
        assert_eq!(
            shrunk.to_string(),
            format!("{name} admission length moved behind its previous receipt")
        );
    }
    Ok(())
}
