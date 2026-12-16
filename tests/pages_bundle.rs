//! Integration tests for the bundle builder.

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use coding_agent_search::pages::bundle::{BundleBuilder, BundleConfig, IntegrityManifest};
    use coding_agent_search::pages::encrypt::EncryptionEngine;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tempfile::TempDir;

    /// Create a test encrypted archive in the given directory
    fn setup_encrypted_archive(dir: &Path) -> Result<()> {
        // Create a test file to encrypt
        let test_file = dir.join("test_input.db");
        fs::write(&test_file, b"test database content for bundle testing")?;

        // Encrypt it
        let mut engine = EncryptionEngine::default();
        engine.add_password_slot("test-password")?;
        let dir_buf = dir.to_path_buf();
        engine.encrypt_file(&test_file, &dir_buf, |_, _| {})?;

        // Clean up the source file
        fs::remove_file(&test_file)?;

        Ok(())
    }

    fn run_node_module_assertions(script: &str) -> Result<()> {
        // `--experimental-detect-module` loads the ES-module assets as modules
        // on Node 20.10+ and is a no-op where detection is the default
        // (22.7+). Node 24 removed `--experimental-default-type`.
        let output = Command::new("node")
            .args([
                "--experimental-detect-module",
                "--input-type=module",
                "--eval",
                script,
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()?;

        assert!(
            output.status.success(),
            "node module assertions failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        Ok(())
    }

    /// Node suites that execute the shipped Pages modules: real SQLite/FTS5
    /// through `node:sqlite`, and vm-module harnesses for the search, viewer,
    /// crypto-worker and service-worker controllers. No cargo target ran them,
    /// and four of their tests drifted red unnoticed (0dpz2).
    fn pages_node_suites() -> Result<Vec<String>> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut suites = Vec::new();
        for (dir, prefix) in [
            ("tests/pages", ""),
            ("tests", "pages"),
            ("tests/js", "pages"),
        ] {
            for entry in fs::read_dir(root.join(dir))? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if name.starts_with(prefix) && name.ends_with(".mjs") {
                    suites.push(format!("{dir}/{name}"));
                }
            }
        }
        suites.sort();
        Ok(suites)
    }

    #[test]
    fn pages_node_behavior_suites_pass() -> Result<()> {
        let suites = pages_node_suites()?;
        assert!(
            suites.len() >= 16,
            "expected the Pages node suites, found {suites:?}"
        );
        // Node 22.13+ (node:sqlite without a flag).
        let output = Command::new("node")
            .args(["--experimental-vm-modules", "--test", "--test-reporter=tap"])
            .args(&suites)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let count = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(key)?.trim().parse::<u64>().ok())
        };
        assert!(
            output.status.success()
                && count("# fail ") == Some(0)
                && count("# pass ").is_some_and(|passed| passed > 0),
            "Pages node suites failed ({})\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    const EXPECTED_PAGE_ASSETS: &[&str] = &[
        "index.html",
        "styles.css",
        "auth.js",
        "password-strength.js",
        "viewer.js",
        "router.js",
        "share.js",
        "stats.js",
        "storage.js",
        "search.js",
        "conversation.js",
        "database.js",
        "session.js",
        "sw.js",
        "sw-register.js",
        "crypto_worker.js",
        "virtual-list.js",
        "coi-detector.js",
        "attachments.js",
        "settings.js",
    ];

    const EXPECTED_VENDOR_ASSETS: &[&str] = &[
        "vendor/sqlite3.mjs",
        "vendor/sqlite3.wasm",
        "vendor/sqlite3-opfs-async-proxy.js",
        "vendor/argon2.js",
        "vendor/argon2-wasm.js",
        "vendor/argon2.wasm",
        "vendor/fflate.js",
        "vendor/html5-qrcode.min.js",
        "vendor/manifest.json",
        "vendor/LICENSE-sqlite-wasm.txt",
        "vendor/LICENSE-argon2-browser.txt",
        "vendor/LICENSE-fflate.txt",
        "vendor/LICENSE-html5-qrcode.txt",
    ];

    #[test]
    fn test_bundle_creates_directory_structure() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new()
            .title("Test Archive")
            .description("A test archive");

        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Verify directory structure
        assert!(result.site_dir.exists(), "site/ directory should exist");
        assert!(
            result.private_dir.exists(),
            "private/ directory should exist"
        );
        assert!(
            result.site_dir.join("payload").exists(),
            "site/payload/ should exist"
        );

        Ok(())
    }

    #[test]
    fn test_bundle_copies_all_assets() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Verify required files exist
        let site_dir = &result.site_dir;

        for expected_asset in EXPECTED_PAGE_ASSETS {
            assert!(
                site_dir.join(*expected_asset).exists(),
                "{expected_asset} should exist"
            );
        }
        for expected_asset in EXPECTED_VENDOR_ASSETS {
            assert!(
                site_dir.join(*expected_asset).is_file(),
                "{expected_asset} should be bundled as a regular file"
            );
        }

        // Browser update detection compares worker script bytes.
        let worker = fs::read_to_string(site_dir.join("sw.js"))?;
        assert!(!worker.contains("__CASS_BUNDLE_CACHE_GENERATION__"));

        // Static files
        assert!(
            site_dir.join("robots.txt").exists(),
            "robots.txt should exist"
        );
        assert!(
            site_dir.join(".nojekyll").exists(),
            ".nojekyll should exist"
        );
        assert!(
            site_dir.join("README.md").exists(),
            "README.md should exist"
        );

        // Config files
        assert!(
            site_dir.join("config.json").exists(),
            "config.json should exist"
        );
        assert!(
            site_dir.join("site.json").exists(),
            "site.json should exist"
        );
        assert!(
            site_dir.join("integrity.json").exists(),
            "integrity.json should exist"
        );

        Ok(())
    }

    #[test]
    fn test_bundle_copies_payload_chunks() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Verify payload chunks were copied
        assert!(result.chunk_count > 0, "Should have at least one chunk");

        let payload_dir = result.site_dir.join("payload");
        let chunk_count = fs::read_dir(&payload_dir)?
            .filter(|e| {
                e.as_ref()
                    .map(|e| {
                        e.path()
                            .extension()
                            .map(|ext| ext == "bin")
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
            .count();

        assert_eq!(chunk_count, result.chunk_count, "Chunk count should match");

        Ok(())
    }

    #[test]
    fn test_bundle_does_not_publish_unlisted_stale_payload_bins() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let payload_dir = encrypted_dir.join("payload");
        fs::write(
            payload_dir.join("chunk-99999.bin"),
            b"stale encrypted chunk",
        )?;
        fs::write(payload_dir.join("secret.bin"), b"unlisted payload file")?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        assert!(!result.site_dir.join("payload/chunk-99999.bin").exists());
        assert!(!result.site_dir.join("payload/secret.bin").exists());

        let integrity_content = fs::read_to_string(result.site_dir.join("integrity.json"))?;
        let manifest: IntegrityManifest = serde_json::from_str(&integrity_content)?;
        assert!(!manifest.files.contains_key("payload/chunk-99999.bin"));
        assert!(!manifest.files.contains_key("payload/secret.bin"));

        Ok(())
    }

    #[test]
    fn test_bundle_generates_integrity_manifest() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Load and verify integrity manifest
        let integrity_path = result.site_dir.join("integrity.json");
        let integrity_content = fs::read_to_string(&integrity_path)?;
        let manifest: IntegrityManifest = serde_json::from_str(&integrity_content)?;

        assert_eq!(manifest.version, 1);
        // BundleBuilder embeds every first-party page asset from
        // src/pages/bundle.rs::PAGES_ASSETS plus whatever payload chunks the
        // encrypted archive produced. Missing an imported module produces a
        // deployable bundle whose viewer fails only at browser runtime, so the
        // test names the complete asset set instead of checking a loose count.
        let minimum_runtime_assets = EXPECTED_PAGE_ASSETS.len() + EXPECTED_VENDOR_ASSETS.len();
        assert!(
            manifest.files.len() >= minimum_runtime_assets,
            "integrity manifest must list at least the {minimum_runtime_assets} embedded \
             first-party and vendor runtime assets plus payload chunks; got {} entries: {:?}",
            manifest.files.len(),
            manifest.files.keys().collect::<Vec<_>>()
        );
        for expected_asset in EXPECTED_PAGE_ASSETS {
            assert!(
                manifest.files.contains_key(*expected_asset),
                "integrity manifest must list the expected static asset `{}`; \
                 got keys: {:?}",
                expected_asset,
                manifest.files.keys().collect::<Vec<_>>()
            );
        }
        for expected_asset in EXPECTED_VENDOR_ASSETS {
            assert!(
                manifest.files.contains_key(*expected_asset),
                "integrity manifest must list pinned vendor asset `{expected_asset}`"
            );
        }

        // Verify integrity.json is not in the manifest (chicken/egg)
        assert!(!manifest.files.contains_key("integrity.json"));

        // Verify each listed file exists and has correct size
        for (rel_path, entry) in &manifest.files {
            let file_path = result.site_dir.join(rel_path);
            assert!(file_path.exists(), "File {} should exist", rel_path);

            let metadata = fs::metadata(&file_path)?;
            assert_eq!(metadata.len(), entry.size, "Size mismatch for {}", rel_path);

            // Verify hash is valid hex SHA256 (64 chars)
            assert_eq!(
                entry.sha256.len(),
                64,
                "Hash should be 64 hex chars for {}",
                rel_path
            );
        }

        Ok(())
    }

    #[test]
    fn test_bundle_generates_fingerprint() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Fingerprint should be 16 hex characters
        assert_eq!(
            result.fingerprint.len(),
            16,
            "Fingerprint should be 16 chars"
        );
        assert!(
            result.fingerprint.chars().all(|c| c.is_ascii_hexdigit()),
            "Fingerprint should be hex"
        );

        Ok(())
    }

    #[test]
    fn test_bundle_writes_private_artifacts() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let config = BundleConfig {
            title: "Test Archive".to_string(),
            description: "Test description".to_string(),
            hide_metadata: false,
            recovery_secret: Some(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]),
            generate_qr: false,
            generated_docs: Vec::new(),
            analytics_status: None,
        };

        let builder = BundleBuilder::with_config(config);
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Verify private artifacts
        assert!(
            result
                .private_dir
                .join("integrity-fingerprint.txt")
                .exists()
        );
        assert!(result.private_dir.join("recovery-secret.txt").exists());
        assert!(result.private_dir.join("master-key.json").exists());

        // Verify recovery secret content
        let recovery_content = fs::read_to_string(result.private_dir.join("recovery-secret.txt"))?;
        assert!(recovery_content.contains("Recovery Secret"));
        assert!(recovery_content.contains("NEVER share"));

        Ok(())
    }

    #[test]
    fn test_bundle_site_has_no_secrets() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let config = BundleConfig {
            title: "Test Archive".to_string(),
            description: "Test description".to_string(),
            hide_metadata: false,
            recovery_secret: Some(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            generate_qr: false,
            generated_docs: Vec::new(),
            analytics_status: Some(serde_json::json!({
                "coverage": { "api_token_coverage_status": "no-data" },
                "recommended_action": "rebuild_track_b"
            })),
        };

        let builder = BundleBuilder::with_config(config);
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        // Verify site/ has no private files
        assert!(!result.site_dir.join("recovery-secret.txt").exists());
        assert!(!result.site_dir.join("qr-code.png").exists());
        assert!(!result.site_dir.join("qr-code.svg").exists());
        assert!(!result.site_dir.join("integrity-fingerprint.txt").exists());
        assert!(!result.site_dir.join("master-key.json").exists());
        assert!(!result.site_dir.join("analytics_status.json").exists());
        let analytics_status =
            fs::read_to_string(result.private_dir.join("analytics_status.json"))?;
        assert!(analytics_status.contains("rebuild_track_b"));

        // Verify config.json doesn't contain DEK or secrets
        let _config_content = fs::read_to_string(result.site_dir.join("config.json"))?;
        // DEK would be unwrapped, so it shouldn't be plain in config
        // But wrapped DEK is expected (that's the design - LUKS-style key slots)

        Ok(())
    }

    #[test]
    fn test_bundle_robots_txt_content() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        let robots_content = fs::read_to_string(result.site_dir.join("robots.txt"))?;
        assert!(robots_content.contains("User-agent: *"));
        assert!(robots_content.contains("Disallow: /"));

        Ok(())
    }

    #[test]
    fn test_bundle_site_metadata() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let builder = BundleBuilder::new()
            .title("My Custom Archive")
            .description("Custom description here");

        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {})?;

        let site_json_content = fs::read_to_string(result.site_dir.join("site.json"))?;
        let site_json: serde_json::Value = serde_json::from_str(&site_json_content)?;

        assert_eq!(site_json["title"], "My Custom Archive");
        assert_eq!(site_json["description"], "Custom description here");
        assert_eq!(site_json["generator"], "cass");

        Ok(())
    }

    #[test]
    fn test_bundle_fails_without_config() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        // Don't create config.json or payload/

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {});

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("config.json"),
            "Error should mention missing config.json"
        );

        Ok(())
    }

    #[test]
    fn test_bundle_fails_without_payload() -> Result<()> {
        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;

        // Create config.json but no payload/
        let test_config = serde_json::json!({
            "version": 2,
            "export_id": "test",
            "base_nonce": "test",
            "compression": "deflate",
            "kdf_defaults": {},
            "payload": {"files": []},
            "key_slots": []
        });
        fs::write(
            encrypted_dir.join("config.json"),
            serde_json::to_string(&test_config)?,
        )?;

        let builder = BundleBuilder::new();
        let result = builder.build(&encrypted_dir, &bundle_dir, |_, _| {});

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("payload"),
            "Error should mention missing payload/"
        );

        Ok(())
    }

    #[test]
    fn test_bundle_progress_callback() -> Result<()> {
        use std::sync::{Arc, Mutex};

        let temp = TempDir::new()?;
        let encrypted_dir = temp.path().join("encrypted");
        let bundle_dir = temp.path().join("bundle");

        fs::create_dir_all(&encrypted_dir)?;
        setup_encrypted_archive(&encrypted_dir)?;

        let phases: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let phases_clone = phases.clone();

        let builder = BundleBuilder::new();
        builder.build(&encrypted_dir, &bundle_dir, move |phase, _msg| {
            phases_clone.lock().unwrap().push(phase.to_string());
        })?;

        let captured = phases.lock().unwrap();
        assert!(captured.contains(&"setup".to_string()));
        assert!(captured.contains(&"assets".to_string()));
        assert!(captured.contains(&"payload".to_string()));
        assert!(captured.contains(&"config".to_string()));
        assert!(captured.contains(&"integrity".to_string()));
        assert!(captured.contains(&"private".to_string()));
        assert!(captured.contains(&"complete".to_string()));

        Ok(())
    }

    #[test]
    fn test_pages_share_and_router_reject_malformed_routes() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { Router } from './src/pages_assets/router.js';
                import { parseShareLink } from './src/pages_assets/share.js';

                const router = new Router({ autoInit: false });
                const invalidPaths = [
                    '/c',
                    '/c/12/extra',
                    '/c/12/m',
                    '/c/12/m/34/extra',
                    '/search/extra',
                    '/settings/extra',
                    '/stats/extra',
                ];

                for (const path of invalidPaths) {
                    const route = router._matchRoute(path);
                    if (route.view !== 'not-found') {
                        throw new Error(`expected not-found for ${path}, got ${JSON.stringify(route)}`);
                    }
                }

                const invalidLinks = [
                    'https://example.com/#/c/12/extra',
                    'https://example.com/#/c/12/m/34/extra',
                    'https://example.com/#/search/extra',
                    'https://example.com/#/settings/extra',
                    'https://example.com/#/stats/extra',
                ];

                for (const link of invalidLinks) {
                    const parsed = parseShareLink(link);
                    if (parsed !== null) {
                        throw new Error(`expected null for ${link}, got ${JSON.stringify(parsed)}`);
                    }
                }

                const validLink = parseShareLink('https://example.com/#/c/12/m/34?agent=claude');
                if (!validLink || validLink.params.conversationId !== 12 || validLink.params.messageId !== 34 || validLink.query.agent !== 'claude') {
                    throw new Error(`unexpected valid link parse result: ${JSON.stringify(validLink)}`);
                }
            "#,
        )
    }

    #[test]
    fn test_stats_role_bar_markup_uses_slugged_class() {
        let stats_js = include_str!("../src/pages_assets/stats.js");
        assert!(
            !stats_js.contains("role-${role.toLowerCase()}"),
            "stats role bar markup should not use the unsanitized role class"
        );
        assert!(
            stats_js.contains("role-${toCssSlug(role)}"),
            "stats role bar markup should use the slugged role class"
        );
    }

    #[test]
    fn test_stats_markup_stays_csp_safe_without_inline_styles() {
        let stats_js = include_str!("../src/pages_assets/stats.js");
        assert!(
            !stats_js.contains("style=\"font-size:")
                && !stats_js.contains("style=\"width: ${percent}%"),
            "stats markup should not emit inline style attributes under the strict pages CSP"
        );
        assert!(
            stats_js.contains("data-term-size=\"${size.toFixed(3)}\"")
                && stats_js.contains("data-term-opacity=\"${opacity.toFixed(3)}\"")
                && stats_js.contains("data-role-width=\"${percent}\""),
            "stats markup should carry dynamic style values through data attributes instead"
        );
        assert!(
            stats_js.contains("applyDynamicStatsStyles();")
                && stats_js.contains("term.style.fontSize =")
                && stats_js.contains("roleBar.style.width ="),
            "stats renderer should apply dynamic sizing after insertion instead of through inline markup"
        );
    }

    #[test]
    fn test_viewer_lock_paths_reset_hash_to_home() {
        let viewer_js = include_str!("../src/pages_assets/viewer.js");
        assert!(
            viewer_js.contains("function syncLockedViewerState()"),
            "viewer lock handling should centralize state/hash reset"
        );
        assert!(
            viewer_js.contains("window.history?.replaceState"),
            "viewer lock handling should update the hash without triggering a fresh route load"
        );
        assert_eq!(
            viewer_js.matches("syncLockedViewerState();").count(),
            2,
            "both viewer lock paths should reset state and hash together"
        );
        assert_eq!(
            viewer_js.matches("cleanup();").count(),
            2,
            "both viewer lock paths should tear down the live viewer to avoid stale route handling while locked"
        );
    }

    #[test]
    fn test_conversation_fallback_sanitizer_blocks_unsafe_link_schemes() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { sanitizeDestinationUrl } from './src/pages_assets/conversation.js';

                const blocked = [
                    'javascript:alert(1)',
                    ' JaVaScRiPt:alert(1)',
                    'java\tscript:alert(1)',
                    '\u0000data:image/svg+xml,<svg/onload=1>',
                    'vbscript:msgbox(1)',
                ];

                for (const url of blocked) {
                    if (sanitizeDestinationUrl(url) !== '#') {
                        throw new Error(`expected ${JSON.stringify(url)} to be blocked`);
                    }
                }

                const allowed = [
                    'https://example.com/path?q=1',
                    '/local/path',
                    './relative/path',
                    '#message-12',
                    'mailto:test@example.com',
                ];

                for (const url of allowed) {
                    if (sanitizeDestinationUrl(url) !== url.trim()) {
                        throw new Error(`expected ${JSON.stringify(url)} to remain allowed`);
                    }
                }
            "#,
        )?;

        let conversation_js = include_str!("../src/pages_assets/conversation.js");
        assert!(
            conversation_js
                .contains("el.setAttribute(\"href\", sanitizeDestinationUrl(attr.value));"),
            "fallback HTML sanitizer should sanitize href attributes, not just markdown link generation"
        );

        Ok(())
    }

    #[test]
    fn test_search_result_card_ids_are_unique_per_hit() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { buildResultCardId } from './src/pages_assets/search.js';

                const sameConversationDifferentMessages = [
                    buildResultCardId({ conversation_id: 12, message_id: 34 }, 0),
                    buildResultCardId({ conversation_id: 12, message_id: 35 }, 1),
                ];

                if (sameConversationDifferentMessages[0] === sameConversationDifferentMessages[1]) {
                    throw new Error(`expected unique ids for different message hits, got ${JSON.stringify(sameConversationDifferentMessages)}`);
                }

                const conversationOnly = [
                    buildResultCardId({ conversation_id: 99, message_id: null }, 0),
                    buildResultCardId({ conversation_id: 99, message_id: null }, 1),
                ];

                if (conversationOnly[0] === conversationOnly[1]) {
                    throw new Error(`expected unique ids for repeated conversation-only hits, got ${JSON.stringify(conversationOnly)}`);
                }
            "#,
        )?;

        let search_js = include_str!("../src/pages_assets/search.js");
        assert!(
            search_js.contains("article.id = buildResultCardId(result, index);"),
            "virtual result rendering should use the unique result id helper"
        );
        assert!(
            search_js.contains("id=\"${buildResultCardId(result, index)}\""),
            "direct result rendering should use the unique result id helper"
        );

        Ok(())
    }

    #[test]
    fn test_search_paths_round_trip_symbolic_time_filters() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { buildSearchPath, parseSearchParams } from './src/pages_assets/router.js';

                const path = buildSearchPath('auth bug', {
                    agent: 'claude',
                    timePreset: 'week',
                    since: 1,
                    until: 2,
                });
                const url = new URL(`https://example.com#${path}`);
                const params = new URLSearchParams(url.hash.split('?')[1] || '');

                if (params.get('q') !== 'auth bug') {
                    throw new Error(`expected q to round-trip, got ${params.get('q')}`);
                }
                if (params.get('agent') !== 'claude') {
                    throw new Error(`expected agent to round-trip, got ${params.get('agent')}`);
                }
                if (params.get('time') !== 'week') {
                    throw new Error(`expected symbolic time filter in URL, got ${params.toString()}`);
                }
                if (params.has('since') || params.has('until')) {
                    throw new Error(`did not expect explicit timestamps when timePreset is present, got ${params.toString()}`);
                }

                const parsed = parseSearchParams({
                    query: {
                        q: 'auth bug',
                        agent: 'claude',
                        time: 'week',
                    },
                });

                if (parsed.query !== 'auth bug' || parsed.agent !== 'claude' || parsed.timePreset !== 'week') {
                    throw new Error(`expected parseSearchParams to restore symbolic filters, got ${JSON.stringify(parsed)}`);
                }
                if (parsed.since !== null || parsed.until !== null) {
                    throw new Error(`did not expect parseSearchParams to synthesize timestamps, got ${JSON.stringify(parsed)}`);
                }
            "#,
        )?;

        Ok(())
    }

    #[test]
    fn test_search_paths_preserve_explicit_zero_timestamp_filters() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { buildSearchPath } from './src/pages_assets/router.js';

                const path = buildSearchPath('', {
                    since: 0,
                    until: 123456789,
                });
                const url = new URL(`https://example.com#${path}`);
                const params = new URLSearchParams(url.hash.split('?')[1] || '');

                if (params.get('since') !== '0') {
                    throw new Error(`expected since=0 to survive route building, got ${params.toString()}`);
                }
                if (params.get('until') !== '123456789') {
                    throw new Error(`expected until to survive route building, got ${params.toString()}`);
                }
            "#,
        )?;

        Ok(())
    }

    #[test]
    fn test_route_query_split_preserves_question_marks_inside_values() -> Result<()> {
        run_node_module_assertions(
            r#"
                import { Router } from './src/pages_assets/router.js';
                import { parseShareLink } from './src/pages_assets/share.js';

                const router = new Router({ autoInit: false });
                const parsedRoute = router._parseHash('/search?q=why?now&agent=codex');
                if (parsedRoute.query.q !== 'why?now' || parsedRoute.query.agent !== 'codex') {
                    throw new Error(`router truncated query values containing question marks: ${JSON.stringify(parsedRoute)}`);
                }

                const parsedLink = parseShareLink('https://example.com/#/search?q=why?now&agent=codex');
                if (!parsedLink || parsedLink.query.q !== 'why?now' || parsedLink.query.agent !== 'codex') {
                    throw new Error(`share parser truncated query values containing question marks: ${JSON.stringify(parsedLink)}`);
                }
            "#,
        )
    }

    #[test]
    fn test_archive_search_timestamp_filters_reject_fractional_values() {
        let database_js = include_str!("../src/pages_assets/database.js");
        let search_js = include_str!("../src/pages_assets/search.js");

        assert!(
            search_js.contains(
                "const { since, until } = normalizeSearchTimeRange(routeSearch.since, routeSearch.until);"
            ) && !search_js.contains("Math.trunc("),
            "routed timestamp filters should use the shared database normalizer, which rejects malformed fractional values instead of truncating them"
        );
        assert!(
            database_js.contains("!Number.isSafeInteger(numeric)")
                && !database_js.contains("Math.trunc(numeric)"),
            "SQL timestamp filter normalization should reject fractional values before binding"
        );
    }

    #[test]
    fn test_archive_search_time_filters_are_applied_before_pagination() {
        let database_js = include_str!("../src/pages_assets/database.js");
        let search_js = include_str!("../src/pages_assets/search.js");

        assert!(
            database_js.contains("searchMode = \"auto\",\n    since = null,\n    until = null"),
            "searchConversations should accept time filters at the database boundary"
        );
        // Search and browsing share one scope builder (agent, workspace, time).
        assert!(
            database_js.contains("clauses.push(\"c.started_at >= ?\");")
                && database_js.contains("clauses.push(\"c.started_at <= ?\");")
                && database_js.contains(
                    "const scope = conversationScope({ agent, workspace, since, until });"
                ),
            "FTS search should add time predicates to SQL instead of filtering after LIMIT/OFFSET"
        );

        let scope_predicates = database_js
            .find("sql += scope.sql;")
            .expect("expected scoped search predicates");
        let result_ordering = database_js
            .find("ORDER BY score")
            .expect("expected FTS score ordering");
        assert!(
            scope_predicates < result_ordering,
            "time predicates must be added before ORDER BY/LIMIT so pagination cannot hide valid matches"
        );

        assert!(
            search_js.contains("since: currentFilters.since,")
                && search_js.contains("until: currentFilters.until,"),
            "search UI should pass active route/control time filters into searchConversations"
        );
        assert!(
            !search_js.contains("Apply time filter post-query"),
            "search UI should not reintroduce post-query time filtering after pagination"
        );
    }

    #[test]
    fn test_archive_recent_filters_combine_agent_and_time_before_limit() {
        let database_js = include_str!("../src/pages_assets/database.js");
        let search_js = include_str!("../src/pages_assets/search.js");

        assert!(
            database_js.contains(
                "export function getConversationsByAgent(agent, limit = 50, since = null, until = null, offset = 0)"
            ),
            "agent-filtered recent queries should accept optional time bounds"
        );
        assert!(
            database_js.contains("sql += \" AND started_at >= ?\";")
                && database_js.contains("sql += \" AND started_at <= ?\";"),
            "agent-filtered recent queries should apply time bounds in SQL before LIMIT"
        );
        // Recent browsing now goes through getConversations' shared scope.
        assert!(
            database_js.contains("if (bounds.since !== null) {")
                && database_js.contains("if (bounds.until !== null) {"),
            "recent search should treat an explicit since=0 route filter as present"
        );
        assert!(
            search_js.contains(
                "agent: currentFilters.agent,\n    workspace: currentFilters.workspace,\n    since: currentFilters.since,\n    until: currentFilters.until,"
            ) && search_js.contains("const results = getConversations(options);")
                && database_js.contains(
                    "FROM conversations c WHERE 1 = 1${scope.sql}\n     ORDER BY c.started_at DESC, c.id DESC LIMIT ? OFFSET ?"
                ),
            "recent search should pass time bounds when an agent filter is also active"
        );
    }

    #[test]
    fn test_auth_password_unlock_preserves_exact_input() {
        let auth_js = include_str!("../src/pages_assets/auth.js");
        assert!(
            auth_js.contains("const password = elements.passwordInput.value;"),
            "browser unlock must pass the exact password string to Argon2id"
        );
        assert!(
            auth_js.contains("if (password.length === 0)"),
            "empty-password validation should not trim away intentional leading/trailing spaces"
        );
        assert!(
            !auth_js.contains("const password = elements.passwordInput.value.trim();"),
            "trimming the browser password makes archives with leading/trailing-space passwords impossible to unlock"
        );
    }

    #[test]
    fn test_search_cleanup_paths_reset_virtual_results_presentation() {
        let search_js = include_str!("../src/pages_assets/search.js");
        assert!(
            search_js.contains("function destroyVirtualResultsView() {")
                && search_js.contains("destroyVirtualList();")
                && search_js.contains("resetResultsListLayout();"),
            "search should centralize virtual-results teardown so error/reset paths do not leave stale virtual list state behind"
        );
        assert!(
            search_js.contains("destroyVirtualResultsView();\n    showNoResults();")
                && search_js.contains("destroyVirtualResultsView();\n  hideNoResults();")
                && search_js.contains("destroyVirtualResultsView();\n  hideLoading();"),
            "search no-results, error, and clear/reset paths should all tear down virtual-results presentation"
        );
    }

    #[test]
    fn test_search_routes_keep_mode_and_rejected_custom_range() -> Result<()> {
        // The viewer's actual result/back/refresh lifecycle runs in
        // pages_conversation_find_ui.mjs via pages_node_behavior_suites_pass.
        // A source-substring check previously required the broken back handler.
        run_node_module_assertions(
            r#"
                import assert from 'node:assert/strict';
                import { Router, buildSearchPath, parseSearchParams } from './src/pages_assets/router.js';
                const router = new Router({ autoInit: false });
                const path = buildSearchPath('run', {
                    agent: 'codex', workspace: '/project/one?x=1&y=2',
                    searchMode: 'code', since: 0, until: 4000, timePreset: 'custom',
                });
                assert.deepEqual(parseSearchParams(router._parseHash(path)), {
                    query: 'run', searchMode: 'code', agent: 'codex',
                    workspace: '/project/one?x=1&y=2', timePreset: null,
                    since: '0', until: '4000',
                });
                const invalid = buildSearchPath('run', { timePreset: 'custom', searchMode: 'wrong' });
                const parsed = parseSearchParams(router._parseHash(invalid));
                assert.equal(parsed.timePreset, 'custom');
                assert.equal(parsed.searchMode, 'wrong');
            "#,
        )?;
        Ok(())
    }

    #[test]
    fn test_restored_session_reinstalls_cleanup_handlers() -> Result<()> {
        run_node_module_assertions(
            r#"
                class EventTargetMock {
                    constructor() {
                        this.listeners = new Map();
                        this.hidden = false;
                        this.location = { href: 'https://example.com/archive/index.html#/' };
                    }

                    addEventListener(type, handler) {
                        const handlers = this.listeners.get(type) || new Set();
                        handlers.add(handler);
                        this.listeners.set(type, handlers);
                    }

                    removeEventListener(type, handler) {
                        const handlers = this.listeners.get(type);
                        if (!handlers) {
                            return;
                        }
                        handlers.delete(handler);
                        if (handlers.size === 0) {
                            this.listeners.delete(type);
                        }
                    }

                    listenerCount(type) {
                        return this.listeners.get(type)?.size || 0;
                    }

                    resetListeners() {
                        this.listeners.clear();
                    }
                }

                class StorageMock {
                    constructor() {
                        this.data = new Map();
                    }

                    getItem(key) {
                        return this.data.has(key) ? this.data.get(key) : null;
                    }

                    setItem(key, value) {
                        this.data.set(key, String(value));
                    }

                    removeItem(key) {
                        this.data.delete(key);
                    }

                    clear() {
                        this.data.clear();
                    }
                }

                const originalWindow = globalThis.window;
                const originalDocument = globalThis.document;
                const originalLocalStorage = globalThis.localStorage;
                const originalSessionStorage = globalThis.sessionStorage;
                const originalBtoa = globalThis.btoa;
                const originalAtob = globalThis.atob;

                globalThis.window = new EventTargetMock();
                globalThis.document = new EventTargetMock();
                globalThis.localStorage = new StorageMock();
                globalThis.sessionStorage = new StorageMock();
                globalThis.btoa = (value) => Buffer.from(value, 'binary').toString('base64');
                globalThis.atob = (value) => Buffer.from(value, 'base64').toString('binary');

                try {
                    const { SessionManager, SESSION_CONFIG } = await import('./src/pages_assets/session.js');

                    const seedManager = new SessionManager({
                        storage: SESSION_CONFIG.STORAGE_SESSION,
                        duration: 60_000,
                    });
                    const expectedDek = Uint8Array.from(
                        { length: 32 },
                        (_, index) => index + 1
                    );
                    await seedManager.startSession(new Uint8Array(expectedDek), true);

                    const persistedEntries = new Map(globalThis.sessionStorage.data);
                    seedManager.endSession();

                    globalThis.sessionStorage.data = new Map(persistedEntries);
                    globalThis.document.resetListeners();
                    globalThis.window.resetListeners();

                    const restoredManager = new SessionManager({
                        storage: SESSION_CONFIG.STORAGE_SESSION,
                        duration: 60_000,
                    });

                    const restoredDek = await restoredManager.restoreSession();
                    if (
                        !(restoredDek instanceof Uint8Array)
                        || restoredDek.length !== expectedDek.length
                        || restoredDek.some((byte, index) => byte !== expectedDek[index])
                    ) {
                        throw new Error('expected restoreSession to return the persisted DEK');
                    }

                    if (globalThis.document.listenerCount('visibilitychange') !== 1) {
                        throw new Error(`expected one visibilitychange handler after restore, got ${globalThis.document.listenerCount('visibilitychange')}`);
                    }

                    if (globalThis.window.listenerCount('beforeunload') !== 1) {
                        throw new Error(`expected one beforeunload handler after restore, got ${globalThis.window.listenerCount('beforeunload')}`);
                    }

                    restoredManager.endSession();
                } finally {
                    globalThis.window = originalWindow;
                    globalThis.document = originalDocument;
                    globalThis.localStorage = originalLocalStorage;
                    globalThis.sessionStorage = originalSessionStorage;
                    globalThis.btoa = originalBtoa;
                    globalThis.atob = originalAtob;
                }
            "#,
        )
    }

    #[test]
    fn test_storage_clear_all_removes_session_manager_key_family() -> Result<()> {
        run_node_module_assertions(
            r#"
                class StorageMock {
                    constructor() {
                        this.data = new Map();
                    }

                    get length() {
                        return this.data.size;
                    }

                    key(index) {
                        return Array.from(this.data.keys())[index] ?? null;
                    }

                    getItem(key) {
                        return this.data.has(key) ? this.data.get(key) : null;
                    }

                    setItem(key, value) {
                        this.data.set(key, String(value));
                    }

                    removeItem(key) {
                        this.data.delete(key);
                    }
                }

                const originalWindow = globalThis.window;
                const originalLocalStorage = globalThis.localStorage;
                const originalSessionStorage = globalThis.sessionStorage;
                const originalNavigatorDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'navigator');

                globalThis.window = { location: { href: 'https://example.com/archive/index.html#/' } };
                globalThis.localStorage = new StorageMock();
                globalThis.sessionStorage = new StorageMock();
                Object.defineProperty(globalThis, 'navigator', {
                    value: { storage: {} },
                    configurable: true,
                    writable: true,
                });

                try {
                    const { clearAllStorage, getArchiveScopeId } = await import('./src/pages_assets/storage.js');
                    const scopeId = getArchiveScopeId();
                    const otherScopeId = scopeId === 'deadbeef' ? 'feedface' : 'deadbeef';

                    const currentKeys = [
                        `cass_session_dek_${scopeId}`,
                        `cass_session_expiry_${scopeId}`,
                        `cass_unlocked_${scopeId}`,
                        `cass_session_${scopeId}`,
                        `cass_expiry_${scopeId}`,
                        `cass_storage_pref_${scopeId}`,
                        'cass_session_dek',
                        'cass_session_expiry',
                        'cass_unlocked',
                        'cass_session',
                        'cass_expiry',
                        'cass_storage_pref',
                    ];
                    const otherKeys = [
                        `cass_session_dek_${otherScopeId}`,
                        `cass_session_expiry_${otherScopeId}`,
                        `cass_unlocked_${otherScopeId}`,
                        `cass_session_${otherScopeId}`,
                        `cass_expiry_${otherScopeId}`,
                        `cass_storage_pref_${otherScopeId}`,
                    ];

                    for (const storage of [globalThis.localStorage, globalThis.sessionStorage]) {
                        for (const key of currentKeys) {
                            storage.setItem(key, 'current');
                        }
                        for (const key of otherKeys) {
                            storage.setItem(key, 'other');
                        }
                    }

                    await clearAllStorage();

                    for (const storageName of ['localStorage', 'sessionStorage']) {
                        const storage = globalThis[storageName];
                        for (const key of currentKeys) {
                            if (storage.getItem(key) !== null) {
                                throw new Error(`${storageName} retained current archive session key ${key}`);
                            }
                        }
                        for (const key of otherKeys) {
                            if (storage.getItem(key) !== 'other') {
                                throw new Error(`${storageName} should preserve other archive session key ${key} during archive-scoped clear`);
                            }
                        }
                    }

                    await clearAllStorage({ allArchives: true });

                    for (const storageName of ['localStorage', 'sessionStorage']) {
                        const storage = globalThis[storageName];
                        for (const key of otherKeys) {
                            if (storage.getItem(key) !== null) {
                                throw new Error(`${storageName} retained all-archive session key ${key}`);
                            }
                        }
                    }
                } finally {
                    globalThis.window = originalWindow;
                    globalThis.localStorage = originalLocalStorage;
                    globalThis.sessionStorage = originalSessionStorage;
                    if (originalNavigatorDescriptor) {
                        Object.defineProperty(globalThis, 'navigator', originalNavigatorDescriptor);
                    } else {
                        delete globalThis.navigator;
                    }
                }
            "#,
        )
    }

    #[test]
    fn test_storage_format_bytes_handles_large_and_invalid_values() -> Result<()> {
        run_node_module_assertions(
            r#"
                globalThis.window = { location: { href: 'https://example.com/archive/index.html#/' } };
                Object.defineProperty(globalThis, 'navigator', {
                    value: { storage: {} },
                    configurable: true,
                    writable: true,
                });

                const { formatBytes } = await import('./src/pages_assets/storage.js');
                const cases = [
                    [0, '0 B'],
                    [-1, '0 B'],
                    [Number.NaN, '0 B'],
                    [512, '512 B'],
                    [1024, '1.0 KB'],
                    [1024 ** 3, '1.0 GB'],
                    [1024 ** 4, '1.0 TB'],
                    [1024 ** 5, '1.0 PB'],
                    [1024 ** 6, '1024.0 PB'],
                ];

                for (const [input, expected] of cases) {
                    const actual = formatBytes(input);
                    if (actual !== expected) {
                        throw new Error(`formatBytes(${String(input)}) = ${actual}, expected ${expected}`);
                    }
                    if (actual.includes('undefined') || actual.includes('NaN')) {
                        throw new Error(`formatBytes(${String(input)}) leaked invalid display text: ${actual}`);
                    }
                }
            "#,
        )
    }

    #[test]
    fn test_variable_virtual_list_coalesces_scroll_frames() -> Result<()> {
        run_node_module_assertions(
            r#"
                class FixtureElement {
                    constructor() {
                        this.style = {};
                        this.dataset = {};
                        this.children = [];
                        this.listeners = new Map();
                        this.clientHeight = 400;
                        this.scrollTop = 0;
                        this.innerHTML = '';
                        this.isConnected = true;
                        this.className = '';
                        this.offsetHeight = 80;
                    }

                    appendChild(child) {
                        this.children.push(child);
                        child.isConnected = true;
                        return child;
                    }

                    remove() {
                        this.isConnected = false;
                    }

                    addEventListener(type, handler) {
                        this.listeners.set(type, handler);
                    }

                    removeEventListener(type, handler) {
                        if (this.listeners.get(type) === handler) {
                            this.listeners.delete(type);
                        }
                    }
                }

                const originalDocument = globalThis.document;
                const originalResizeObserver = globalThis.ResizeObserver;
                const originalRequestAnimationFrame = globalThis.requestAnimationFrame;
                const originalCancelAnimationFrame = globalThis.cancelAnimationFrame;

                const queuedFrames = [];
                globalThis.document = {
                    createElement() {
                        return new FixtureElement();
                    },
                };
                globalThis.ResizeObserver = class {
                    constructor(callback) {
                        this.callback = callback;
                    }
                    observe() {}
                    disconnect() {}
                };
                globalThis.requestAnimationFrame = (callback) => {
                    queuedFrames.push(callback);
                    return queuedFrames.length;
                };
                globalThis.cancelAnimationFrame = () => {};

                try {
                    const { VariableHeightVirtualList } = await import('./src/pages_assets/virtual-list.js');

                    const container = new FixtureElement();
                    const list = new VariableHeightVirtualList({
                        container,
                        totalCount: 100,
                        estimatedItemHeight: 60,
                        renderItem: () => new FixtureElement(),
                    });

                    queuedFrames.length = 0;
                    const scrollHandler = container.listeners.get('scroll');
                    if (typeof scrollHandler !== 'function') {
                        throw new Error('expected virtual list to register a scroll handler');
                    }

                    scrollHandler();
                    scrollHandler();
                    scrollHandler();

                    if (queuedFrames.length !== 1) {
                        throw new Error(`expected one queued animation frame for repeated scroll events, got ${queuedFrames.length}`);
                    }

                    queuedFrames.shift()();
                    scrollHandler();

                    if (queuedFrames.length !== 1) {
                        throw new Error(`expected scroll coalescing state to reset after a frame drains, got ${queuedFrames.length}`);
                    }

                    list.destroy();
                } finally {
                    globalThis.document = originalDocument;
                    globalThis.ResizeObserver = originalResizeObserver;
                    globalThis.requestAnimationFrame = originalRequestAnimationFrame;
                    globalThis.cancelAnimationFrame = originalCancelAnimationFrame;
                }
            "#,
        )
    }

    #[test]
    fn test_virtual_list_scroll_to_index_renders_target_range_immediately() -> Result<()> {
        run_node_module_assertions(
            r#"
                class FixtureElement {
                    constructor() {
                        this.style = {};
                        this.dataset = {};
                        this.children = [];
                        this.listeners = new Map();
                        this.clientHeight = 160;
                        this.scrollTop = 0;
                        this.innerHTML = '';
                        this.isConnected = true;
                        this.className = '';
                        this.focused = false;
                    }

                    appendChild(child) {
                        this.children.push(child);
                        child.parentElement = this;
                        child.isConnected = true;
                        return child;
                    }

                    remove() {
                        this.isConnected = false;
                        if (this.parentElement) {
                            this.parentElement.children = this.parentElement.children.filter((child) => child !== this);
                        }
                    }

                    addEventListener(type, handler) {
                        this.listeners.set(type, handler);
                    }

                    removeEventListener(type, handler) {
                        if (this.listeners.get(type) === handler) {
                            this.listeners.delete(type);
                        }
                    }
                }

                const originalDocument = globalThis.document;
                const originalResizeObserver = globalThis.ResizeObserver;
                const originalRequestAnimationFrame = globalThis.requestAnimationFrame;

                globalThis.document = {
                    createElement() {
                        return new FixtureElement();
                    },
                };
                globalThis.ResizeObserver = class {
                    constructor(callback) {
                        this.callback = callback;
                    }
                    observe() {}
                    disconnect() {}
                };
                globalThis.requestAnimationFrame = (callback) => {
                    callback();
                    return 1;
                };

                try {
                    const { VirtualList } = await import('./src/pages_assets/virtual-list.js');

                    const container = new FixtureElement();
                    const list = new VirtualList({
                        container,
                        itemHeight: 40,
                        totalCount: 100,
                        renderItem: (index) => {
                            const element = new FixtureElement();
                            element.dataset.resultIndex = String(index);
                            return element;
                        },
                        overscan: 1,
                    });

                    if (!list.items.has(0)) {
                        throw new Error('expected initial render to include the first item');
                    }
                    if (list.items.has(50)) {
                        throw new Error('did not expect target item to be rendered before programmatic scroll');
                    }

                    list.scrollToIndex(50, 'center');

                    if (!list.items.has(50)) {
                        throw new Error('expected scrollToIndex to render the target item immediately');
                    }

                    list.destroy();
                } finally {
                    globalThis.document = originalDocument;
                    globalThis.ResizeObserver = originalResizeObserver;
                    globalThis.requestAnimationFrame = originalRequestAnimationFrame;
                }
            "#,
        )
    }

    #[test]
    fn test_auth_qr_scanner_cancel_invalidates_pending_start_and_clears_dom() {
        let auth_js = include_str!("../src/pages_assets/auth.js");
        assert!(
            auth_js.contains("let activeQrScannerSession = 0;"),
            "auth QR flow should track scanner sessions so cancel/lock can invalidate in-flight starts"
        );
        assert!(
            auth_js.contains("let qrLibraryLoadPromise = null;"),
            "auth QR flow should share one library load promise instead of injecting duplicate scripts"
        );
        assert!(
            auth_js.contains("const sessionToken = beginQrScannerSession();"),
            "auth QR open flow should snapshot the current scanner session before async work"
        );
        assert!(
            auth_js
                .contains("if (qrScanner && !elements.qrScanner?.classList.contains(\"hidden\"))"),
            "auth QR open flow should refuse to spawn a second scanner while one is already active"
        );
        assert!(
            auth_js.contains("!isCurrentQrScannerSession(sessionToken)")
                && auth_js.contains("elements.qrScanner?.classList.contains(\"hidden\")"),
            "auth QR open flow should abort stale scanner starts after cancel or lock"
        );
        assert!(
            auth_js.contains("await scanner.clear();"),
            "auth QR teardown should clear the library-owned DOM after stopping the camera"
        );
        assert!(
            auth_js.contains("elements.qrReader?.replaceChildren();"),
            "auth QR teardown should clear any stale scanner markup from the reader container"
        );
    }

    #[test]
    fn test_auth_live_session_expiry_is_enforced_without_extending_on_mode_change() {
        let auth_js = include_str!("../src/pages_assets/auth.js");
        assert!(
            auth_js.contains("let activeSessionExpiryTs = 0;")
                && auth_js.contains("let activeSessionExpiryTimerId = null;")
                && auth_js.contains(
                    "document.addEventListener(\"visibilitychange\", handleSessionVisibilityChange);"
                ),
            "auth should track active session expiry in memory and recheck it when the page becomes visible again"
        );
        assert!(
            auth_js.contains("persistSession(window.cassSession.dek, activeSessionExpiryTs);")
                && auth_js.contains(
                    "function persistSession(dekBase64, expiryTs = activeSessionExpiryTs) {"
                ),
            "changing storage backends during an unlocked session should preserve the existing expiry instead of silently extending it"
        );
        assert!(
            auth_js.contains("scheduleActiveSessionExpiry(expiry);")
                && auth_js.contains("await lockArchive({")
                && auth_js.contains("action: \"expired\",")
                && auth_js.contains(
                    "errorMessage: \"Your session expired. Please unlock the archive again.\","
                )
                && auth_js.contains("showError(errorMessage);"),
            "auth should actively enforce live session expiry instead of only checking expiry on page reload"
        );
        assert!(
            auth_js.matches("clearActiveSessionExpiry();").count() >= 4,
            "auth lock and failure paths should clear the in-memory expiry timer so stale expirations cannot fire later"
        );
    }

    #[test]
    fn test_conversation_load_has_error_boundary_for_render_failures() {
        let conversation_js = include_str!("../src/pages_assets/conversation.js");
        assert!(
            conversation_js
                .contains("console.error(`[Conversation] Failed to load conversation ${conversationId}:`, error);"),
            "conversation load failures should be logged with conversation context"
        );
        assert!(
            conversation_js.contains("showError(\"Failed to load conversation\");"),
            "conversation load failures should render a user-visible error panel instead of becoming unhandled promise rejections"
        );
        assert!(
            conversation_js.contains("teardownDocumentListeners();")
                && conversation_js.contains("destroyVirtualList();"),
            "conversation load failures should tear down stale listeners and virtual-list state before showing the error panel"
        );
    }

    #[test]
    fn test_settings_async_handlers_await_rerender() {
        let settings_js = include_str!("../src/pages_assets/settings.js");
        assert!(
            settings_js.contains("export async function initSettings(container, options = {})"),
            "settings initialization should be async so the initial render can be awaited"
        );
        assert!(
            settings_js.contains("async function rerenderSettingsUI(reason) {")
                && settings_js.contains(
                    "console.error(`[Settings] Failed to rerender settings after ${reason}:`, err);"
                ),
            "settings should have a shared safe rerender helper for rollback paths"
        );
        assert!(
            settings_js.contains("await render();"),
            "settings initialization and async handlers should await the async render path"
        );
        assert!(
            settings_js.contains("showNotification(`Storage mode changed to ${newMode}`, \"success\");\n    await render();"),
            "storage mode changes should await the async settings rerender so rerender failures stay inside the handler error path"
        );
        assert!(
            settings_js.contains(
                "showNotification(\"Current storage cleared\", \"success\");\n    await render();"
            ),
            "clear-current-storage should await the async settings rerender"
        );
        assert!(
            settings_js.contains(
                "showNotification(\"OPFS data cleared\", \"success\");\n    await render();"
            ),
            "legacy OPFS cleanup should await the async settings rerender"
        );
        assert!(
            settings_js
                .contains("The active decrypted database is kept in memory only and is never")
                && settings_js.contains("Legacy decrypted database files were detected in OPFS.")
                && !settings_js.contains("opfs-toggle")
                && !settings_js.contains("handleOPFSToggle")
                && settings_js.contains("await rerenderSettingsUI(\"storage mode cancellation\");")
                && settings_js
                    .contains("await rerenderSettingsUI(\"storage mode change failure\");"),
            "settings must describe OPFS as legacy plaintext residue, not expose it as an active cache mode"
        );

        let storage_js = include_str!("../src/pages_assets/storage.js");
        assert!(
            storage_js.contains("const LEGACY_OPFS_MODE = \"opfs\";")
                && storage_js.contains("clearLegacyOpfsPreferences();")
                && !storage_js.contains("StorageMode.OPFS")
                && !storage_js.contains("case StorageMode.OPFS"),
            "storage should retain cleanup for legacy OPFS preferences without treating OPFS as an active backend"
        );

        let viewer_js = include_str!("../src/pages_assets/viewer.js");
        assert!(
            viewer_js.contains("await initSettings(elements.settingsView, {"),
            "viewer settings bootstrap should await async settings initialization"
        );
        assert!(
            viewer_js.contains("await renderSettings();"),
            "viewer settings rendering should await async settings rerenders"
        );
    }

    #[test]
    fn test_index_bootstrap_respects_csp_without_inline_module_script() {
        let index_html = include_str!("../src/pages_assets/index.html");
        assert!(
            index_html.contains("script-src 'self' 'wasm-unsafe-eval';"),
            "pages bundle should keep the strict CSP script policy"
        );
        assert!(
            index_html.contains("id=\"auth-screen\" class=\"auth-container\""),
            "auth screen should stay visible in static markup so a failed auth.js startup does not leave the page blank"
        );
        assert!(
            !index_html.contains("<script type=\"module\">"),
            "pages bundle should not ship inline module scripts that its own CSP blocks"
        );

        let auth_js = include_str!("../src/pages_assets/auth.js");
        assert!(
            auth_js.contains(
                "import {\n  COI_STATE,\n  getCOIState,\n  initCOIDetection,\n  onServiceWorkerActivated,\n} from \"./coi-detector.js\";"
            ),
            "COI bootstrap should now live in auth.js"
        );
        assert!(
            auth_js.contains("registerServiceWorker().catch((error) => {")
                && auth_js.contains("initCOIDetection({")
                && auth_js.contains("onServiceWorkerActivated(async () => {")
                && auth_js.contains("authScreen?.classList.add(\"hidden\");"),
            "auth.js should own service-worker registration, initial auth hiding, COI initialization, and activation rechecks"
        );
        assert!(
            auth_js.contains("const appScreen = document.getElementById(\"app-screen\");")
                && auth_js
                    .contains("if (appScreen && !appScreen.classList.contains(\"hidden\")) {")
                && auth_js.contains("const revealAuthScreenIfLocked = () => {")
                && auth_js.contains("revealAuthScreenIfLocked();"),
            "COI bootstrap should only re-show the auth screen while the app is still locked, including late failure paths"
        );
        assert!(
            auth_js.contains("})\n    .catch((error) => {")
                && auth_js.contains("console.error(\"[App] COI initialization failed:\", error);")
                && auth_js.contains("revealAuthScreenIfLocked();"),
            "COI bootstrap failures should fall back to revealing the auth screen instead of leaving the page blank"
        );
    }

    #[test]
    fn test_service_worker_activation_callbacks_handle_async_rejections() {
        let coi_detector_js = include_str!("../src/pages_assets/coi-detector.js");
        assert!(
            coi_detector_js.contains("Promise.resolve(registeredCallback()).catch((error) => {")
                && coi_detector_js
                    .contains("console.error(\"[COI] Activation callback failed:\", error);"),
            "service worker activation fanout should catch rejected async callbacks instead of leaking unhandled promise rejections"
        );
        assert!(
            coi_detector_js
                .contains("const ARCHIVE_SCOPE_URL = new URL(\"./\", import.meta.url).href;")
                && coi_detector_js
                    .contains("const registrations = await navigator.serviceWorker.getRegistrations();")
                && coi_detector_js.contains(
                    "registrations.find((registration) => registration.scope === expectedScope)"
                )
                && coi_detector_js.contains(
                    "Boolean(registration?.active || registration?.installing || registration?.waiting)"
                )
                && coi_detector_js.contains("registration?.active?.state === \"activated\"")
                && coi_detector_js.contains("waitForExactServiceWorkerActivation(maxWaitMs)")
                && coi_detector_js.contains("candidateWorker?.state === \"redundant\"")
                && coi_detector_js.contains("Math.min(100, remainingMs)")
                && coi_detector_js.contains(
                    "console.warn(\"[COI] Archive service worker is not active - degrading\");"
                )
                && !coi_detector_js.contains("navigator.serviceWorker.getRegistration()")
                && !coi_detector_js.contains("navigator.serviceWorker.ready"),
            "COI detection must not mistake a broader or workerless registration for this archive's active installation"
        );

        let installing_fallback = coi_detector_js
            .split_once("case COI_STATE.SW_INSTALLING:")
            .expect("SW_INSTALLING fallback")
            .1
            .split_once("return COI_STATE.DEGRADED;")
            .expect("bounded SW_INSTALLING fallback")
            .0;
        assert!(
            installing_fallback.contains("showDegradedModeWarning();")
                && !installing_fallback.contains("showReloadRequiredUI("),
            "an exact worker that remains inactive after the bounded wait must degrade instead of entering an ineffective auto-reload loop"
        );
    }

    #[test]
    fn test_service_worker_message_handler_ignores_malformed_payloads() {
        let sw_js = include_str!("../src/pages_assets/sw.js");
        assert!(
            sw_js.contains(
                "const payload = event.data && typeof event.data === \"object\" ? event.data : null;"
            ) && sw_js.contains("if (!payload) {")
                && sw_js.contains("Ignoring malformed message payload")
                && sw_js.contains("rejectRequest(\"Malformed message payload\");"),
            "service worker message handling should guard against null or non-object payloads before destructuring and fail fast to the caller"
        );
        assert!(
            sw_js.contains("if (typeof type !== \"string\" || type.length === 0) {")
                && sw_js.contains("Ignoring message without a valid type")
                && sw_js.contains("rejectRequest(\"Message type must be a non-empty string\");")
                && sw_js.contains("type: \"REQUEST_INVALID\",")
                && sw_js.contains("rejectRequest(`Unknown message type: ${type}`);"),
            "service worker message handling should reject invalid or unknown message types without forcing controller RPC callers to time out"
        );
    }

    #[test]
    fn test_service_worker_fetch_keeps_network_success_when_cache_write_fails() {
        let sw_js = include_str!("../src/pages_assets/sw.js");
        assert!(
            sw_js.contains("const task = trackResourceMutation(resource, () => completion);")
                && sw_js.contains("response: response.clone()")
                && sw_js.contains("await cache.put(job.request, job.response);")
                && sw_js.contains("log(LOG.WARN, \"Cache put error:\", error);")
                && sw_js.contains("job.finish();")
                && sw_js.contains("trackBackgroundTask(cacheNetworkResponse(")
                && sw_js.contains(
                    "event.waitUntil(responsePromise.then(() => Promise.all(backgroundTasks))"
                )
                && sw_js.contains("return addSecurityHeaders(response);"),
            "service worker cache writes must stay best-effort for the response while remaining bound to the FetchEvent lifetime"
        );
        assert!(
            sw_js.contains("if (canUseCache() && request.mode === \"navigate\") {")
                && sw_js
                    .contains("const cachedIndex = await caches.match(indexUrl, { cacheName });")
                && sw_js
                    .contains("log(LOG.WARN, \"Navigation cache fallback error:\", cacheError);"),
            "navigation fallback should not crash if the Cache API itself fails during offline fallback"
        );
        assert!(
            sw_js.contains("const cacheEligible = isCacheEligibleRequest(request, url);")
                && sw_js.contains("url.search === \"\"")
                && sw_js.contains("!request.headers.has(\"authorization\")")
                && sw_js.contains("!request.headers.has(\"range\")")
                && sw_js.contains("request.cache !== \"no-store\"")
                && sw_js.contains("responseAllowsCaching(response)")
                && sw_js.contains("response.status === 200")
                && sw_js.contains("directiveName === \"no-store\"")
                && sw_js.contains("directiveName === \"no-cache\"")
                && sw_js.contains("directiveName === \"private\"")
                // CacheStorage.match without a cacheName searches every cache
                // of the origin. Each read names this generation's cache.
                && sw_js.contains("const cacheName = getCacheName();")
                && sw_js.match_indices("caches.match(").all(|(at, _)| {
                    sw_js[at..]
                        .split_once(')')
                        .is_some_and(|(call, _)| call.ends_with(", { cacheName }"))
                }),
            "runtime caching must stay inside the archive scope and must not fall through to stale or unrelated origin caches"
        );

        let install_body = sw_js
            .split_once("self.addEventListener(\"install\"")
            .expect("install handler")
            .1
            .split_once("self.addEventListener(\"activate\"")
            .expect("bounded install handler")
            .0;
        assert!(
            !install_body.contains("self.skipWaiting()")
                && sw_js.contains("event.waitUntil(skipWaitingTask);")
                && sw_js.contains("event.waitUntil(clearCacheTask);")
                && sw_js.contains("const CACHE_VERSION = \"v16\";"),
            "updates must wait for explicit user activation and every async message operation must extend its event lifetime"
        );
        assert!(
            sw_js.contains("await Promise.allSettled(targets.map((key) => caches.delete(key)));")
                && sw_js.contains("const remaining = (await caches.keys())")
                && sw_js.contains("if (remaining.length > 0) {")
                && sw_js.contains("!Number.isInteger(data.level)")
                && sw_js.contains("!Object.values(LOG).includes(data.level)")
                && sw_js.contains("rejectRequest(\"Invalid log level\");"),
            "cache cleanup must verify its postcondition and message-controlled log levels must be validated"
        );
    }

    #[test]
    fn test_sw_register_handles_unsupported_or_missing_registrations_safely() {
        let sw_register_js = include_str!("../src/pages_assets/sw-register.js");
        assert!(
            sw_register_js.contains("void applyUpdate().catch((error) => {")
                && sw_register_js
                    .contains("console.error(\"[SW] Failed to apply update:\", error);"),
            "service worker update UI should catch async applyUpdate failures instead of leaking unhandled rejections"
        );
        assert!(
            sw_register_js.contains("if (!(\"serviceWorker\" in navigator)) {")
                && sw_register_js.contains("if (!currentRegistration) {")
                && sw_register_js.contains("return true;"),
            "service worker unregister should treat unsupported or already-unregistered states as successful no-ops"
        );
        assert!(
            sw_register_js
                .contains("const ARCHIVE_SCOPE_URL = new URL(\"./\", import.meta.url).href;")
                && sw_register_js
                    .contains("const SERVICE_WORKER_URL = new URL(\"./sw.js\", import.meta.url).href;")
                && sw_register_js.contains(
                    "navigator.serviceWorker.register(SERVICE_WORKER_URL, {\n      scope: ARCHIVE_SCOPE_URL,"
                )
                && sw_register_js.contains("await waitForExactRegistrationActivation(registration);")
                && sw_register_js.contains("DEFAULT_SW_ACTIVATION_TIMEOUT_MS = 30_000")
                && sw_register_js.contains("Timed out waiting for archive service worker activation")
                && sw_register_js.contains("candidateWorker.state === \"activated\"")
                && sw_register_js.contains("candidateWorker.state === \"redundant\"")
                && !sw_register_js.contains("navigator.serviceWorker.ready")
                && sw_register_js
                    .contains("const registrations = await navigator.serviceWorker.getRegistrations();")
                && sw_register_js.contains("registrations.find(hasExactScope) || null")
                && sw_register_js.contains(
                    "const activeWorker =\n    currentRegistration?.active?.state === \"activated\""
                )
                && sw_register_js.contains("activeWorker.postMessage(message, [channel.port2]);")
                && sw_register_js.contains("channel.port1.close();")
                && sw_register_js.contains("channel.port2.close();")
                && sw_register_js.contains(
                    "throw new Error(\"Failed to enumerate service worker registrations\", { cause: error });"
                )
                && !sw_register_js.contains("getRegistration(getCurrentScopeUrl())"),
            "registration RPC and unregister must resolve the exact archive scope instead of a broader longest-prefix registration"
        );
        assert!(
            sw_register_js.contains("noticeWaitingUpdate(registration);")
                && sw_register_js.contains("if (!reg?.waiting || !reg.active)")
                && sw_register_js.contains("watchInstallingWorker(reg, reg.installing);")
                && sw_register_js.contains("const watchedInstallingWorkers = new WeakSet();")
                && sw_register_js.contains("newWorker.state === \"installed\"")
                && sw_register_js.contains(
                    "return \"serviceWorker\" in navigator && hasExactScope(registration);"
                )
                && sw_register_js.contains(
                    "hasExactScope(registration) &&\n      registration.active?.state === \"activated\"\n    );"
                ),
            "pre-existing waiting updates and status getters should be scoped to the exact archive registration"
        );
        assert!(
            sw_register_js.contains("if (!currentRegistration?.waiting) {")
                && sw_register_js.contains("const controllerChanged = await waitForActivation;")
                && sw_register_js.contains("waitingWorker.state !== \"activated\"")
                && sw_register_js.contains("currentRegistration.active !== waitingWorker")
                && sw_register_js.contains(
                    "throw new Error(\n      \"Archive update did not become the active controller; the page was not reloaded\",\n    );"
                )
                && sw_register_js.find("waitingWorker.state !== \"activated\"")
                    < sw_register_js.find("window.location.reload();"),
            "update application must not reload the old worker after an activation timeout"
        );
    }

    #[test]
    fn test_stats_timeline_tabs_only_expose_available_data_views() {
        let stats_js = include_str!("../src/pages_assets/stats.js");
        assert!(
            stats_js
                .contains("const availableTimelineViews = getAvailableTimelineViews(timeline);")
                && stats_js
                    .contains("const selectedTimelineView = getSelectedTimelineView(timeline);")
                && stats_js.contains("availableTimelineViews.length > 1")
                && stats_js
                    .contains("const data = getTimelineEntries(timeline, view).map((entry) => ({")
                && stats_js.contains("messages: toNonNegativeNumber(entry?.messages),")
                && stats_js.contains(
                    "const availableViews = new Set(getAvailableTimelineViews(timeline));"
                ),
            "stats timeline rendering should derive the selected view from the views that actually have data instead of assuming daily and weekly are always available"
        );
        assert!(
            !stats_js.contains("timeline[currentTimelineView] || timeline.monthly || []"),
            "stats timeline rendering should not silently fall back to monthly data after the user selects an empty daily or weekly view"
        );
    }

    #[test]
    fn test_stats_fallback_top_terms_tie_breaks_deterministically() {
        let stats_js = include_str!("../src/pages_assets/stats.js");
        assert!(
            stats_js.contains(
                ".sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0))"
            ),
            "database fallback top-term ranking should use alphabetical tie-breaking so equal-frequency terms do not depend on object insertion order"
        );
    }

    #[test]
    fn test_stats_precomputed_fetches_are_bounded() {
        let stats_js = include_str!("../src/pages_assets/stats.js");
        assert!(
            stats_js.contains("const ANALYTICS_FETCH_TIMEOUT_MS = 10000;")
                && stats_js.contains("async function fetchWithTimeout(url)")
                && stats_js.contains("AbortSignal.timeout(timeoutMs)")
                && stats_js
                    .contains("const timeoutId = setTimeout(() => controller.abort(), timeoutMs);")
                && stats_js.contains("clearTimeout(timeoutId);")
                && stats_js.contains("await fetchWithTimeout(`./data/${file}`)")
                && stats_js.contains("await fetchWithTimeout(`./${file}`)"),
            "precomputed analytics fetches should use an AbortSignal timeout so a stalled asset request cannot hang stats rendering indefinitely"
        );
    }

    #[test]
    fn test_stats_dashboard_escapes_malformed_precomputed_json_values() -> Result<()> {
        run_node_module_assertions(
            r#"
                function escapeHtml(value) {
                    return String(value)
                        .replace(/&/g, '&amp;')
                        .replace(/</g, '&lt;')
                        .replace(/>/g, '&gt;');
                }

                class FixtureElement {
                    constructor() {
                        this._innerHTML = '';
                    }

                    set innerHTML(value) {
                        this._innerHTML = String(value);
                    }

                    get innerHTML() {
                        return this._innerHTML;
                    }

                    querySelectorAll() {
                        return [];
                    }

                    querySelector() {
                        return null;
                    }
                }

                const originalDocument = globalThis.document;
                const originalFetch = globalThis.fetch;
                const container = new FixtureElement();

                globalThis.document = {
                    createElement() {
                        const element = { _text: '' };
                        Object.defineProperty(element, 'textContent', {
                            set(value) {
                                element._text = value === undefined || value === null ? '' : String(value);
                            },
                            get() {
                                return element._text;
                            },
                        });
                        Object.defineProperty(element, 'innerHTML', {
                            get() {
                                return escapeHtml(element._text);
                            },
                        });
                        return element;
                    },
                    getElementById() {
                        return null;
                    },
                };

                const fixtures = new Map([
                    ['statistics.json', {
                        total_conversations: '<img src=x>',
                        total_messages: '7<script>alert(2)</script>',
                        total_characters: 'not-a-number',
                        agents: { 'codex"><img src=x>': {} },
                        roles: { 'user"><img src=x>': '4"><script>alert(4)</script>' },
                        time_range: { earliest: 'invalid"><img src=x>', latest: 'also-invalid' },
                        computed_at: 'invalid"><script>alert(6)</script>',
                    }],
                    ['timeline.json', {
                        daily: [{
                            date: '2026-01-01"><img src=x>',
                            messages: 5,
                            conversations: 2,
                        }],
                    }],
                    ['agent_summary.json', {
                        agents: [{
                            name: 'codex"><img src=x>',
                            conversations: '1<img src=x>',
                            messages: '2<script>alert(11)</script>',
                            avg_messages_per_conversation: 'not-a-number',
                        }],
                    }],
                    ['workspace_summary.json', {
                        workspaces: [{
                            path: '/tmp/work"><img src=x>',
                            display_name: 'work<script>alert(13)</script>',
                            conversations: '3<img src=x>',
                            messages: '4<script>alert(14)</script>',
                        }],
                    }],
                    ['top_terms.json', {
                        terms: [['term"><img src=x>', '6"><script>alert(16)</script>']],
                    }],
                ]);

                globalThis.fetch = async (url) => {
                    const key = String(url).split('/').pop();
                    if (!fixtures.has(key)) {
                        throw new Error(`unexpected fetch: ${url}`);
                    }
                    return {
                        ok: true,
                        status: 200,
                        json: async () => fixtures.get(key),
                    };
                };

                try {
                    const { initStats, renderStatsDashboard, clearStatsCache } = await import('./src/pages_assets/stats.js');

                    clearStatsCache();
                    initStats(container);
                    await renderStatsDashboard();

                    const html = container.innerHTML;
                    for (const needle of ['<img', '<script', 'NaN']) {
                        if (html.includes(needle)) {
                            throw new Error(`stats dashboard leaked unsafe token ${needle}: ${html}`);
                        }
                    }
                    for (const needle of ['&lt;img', '&lt;script', '&quot;', '<svg']) {
                        if (!html.includes(needle)) {
                            throw new Error(`expected sanitized dashboard token ${needle}, got: ${html}`);
                        }
                    }
                    if (!html.includes('<td class="numeric">-</td>')) {
                        throw new Error(`expected malformed average to render as fallback, got: ${html}`);
                    }

                    clearStatsCache();
                } finally {
                    globalThis.document = originalDocument;
                    globalThis.fetch = originalFetch;
                }
            "#,
        )
    }

    #[test]
    fn test_stats_dashboard_skips_non_array_collection_shapes() -> Result<()> {
        run_node_module_assertions(
            r#"
                class FixtureElement {
                    constructor() {
                        this._innerHTML = '';
                    }

                    set innerHTML(value) {
                        this._innerHTML = String(value);
                    }

                    get innerHTML() {
                        return this._innerHTML;
                    }

                    querySelectorAll() {
                        return [];
                    }

                    querySelector() {
                        return null;
                    }
                }

                const originalDocument = globalThis.document;
                const originalFetch = globalThis.fetch;
                const container = new FixtureElement();

                globalThis.document = {
                    createElement() {
                        const element = { _text: '' };
                        Object.defineProperty(element, 'textContent', {
                            set(value) {
                                element._text = value === undefined || value === null ? '' : String(value);
                            },
                            get() {
                                return element._text;
                            },
                        });
                        Object.defineProperty(element, 'innerHTML', {
                            get() {
                                return String(element._text)
                                    .replace(/&/g, '&amp;')
                                    .replace(/</g, '&lt;')
                                    .replace(/>/g, '&gt;');
                            },
                        });
                        return element;
                    },
                    getElementById() {
                        return null;
                    },
                };

                const fixtures = new Map([
                    ['statistics.json', {
                        total_conversations: 1,
                        total_messages: 2,
                        total_characters: 3,
                        agents: ['not-an-agent-map'],
                        roles: ['not-a-role-map'],
                    }],
                    ['timeline.json', { daily: [{ date: '2026-01-01', messages: 1, conversations: 1 }] }],
                    ['agent_summary.json', { agents: { length: 1, 0: { name: 'codex' } } }],
                    ['workspace_summary.json', { workspaces: { length: 1, 0: { path: '/tmp/work' } } }],
                    ['top_terms.json', { terms: { length: 1, 0: ['term', 1] } }],
                ]);

                globalThis.fetch = async (url) => {
                    const key = String(url).split('/').pop();
                    if (!fixtures.has(key)) {
                        throw new Error(`unexpected fetch: ${url}`);
                    }
                    return {
                        ok: true,
                        status: 200,
                        json: async () => fixtures.get(key),
                    };
                };

                try {
                    const { initStats, renderStatsDashboard, clearStatsCache } = await import('./src/pages_assets/stats.js');

                    clearStatsCache();
                    initStats(container);
                    await renderStatsDashboard();

                    const html = container.innerHTML;
                    for (const needle of ['agent-badge', 'workspace-name', 'term-tag', 'role-bar-item']) {
                        if (html.includes(needle)) {
                            throw new Error(`expected non-array/non-object analytics collection to be skipped (${needle}), got: ${html}`);
                        }
                    }
                    if (!html.includes('conversation-count')) {
                        throw new Error(`expected dashboard overview to render despite malformed collection shapes, got: ${html}`);
                    }

                    clearStatsCache();
                } finally {
                    globalThis.document = originalDocument;
                    globalThis.fetch = originalFetch;
                }
            "#,
        )
    }

    #[test]
    fn test_attachment_manifest_failures_only_cache_true_absence() {
        let attachments_js = include_str!("../src/pages_assets/attachments.js");
        assert!(
            attachments_js.contains("function shouldCacheManifestAbsence(error) {")
                && attachments_js
                    .contains("return error?.code === \"ATTACHMENT_MANIFEST_ABSENT\";")
                && attachments_js.contains("isManifestLoaded = shouldCacheManifestAbsence(error);"),
            "attachment init should only memoize true manifest absence instead of treating every manifest failure as a permanent no-attachments state"
        );
        assert!(
            attachments_js.contains("if (response.status === 404) {")
                && attachments_js.contains(
                    "throw createAttachmentError(\"Manifest not found\", \"ATTACHMENT_MANIFEST_ABSENT\");"
                )
                && attachments_js.contains("\"ATTACHMENT_MANIFEST_FETCH_FAILED\"")
                && attachments_js.contains("\"ATTACHMENT_MANIFEST_INVALID\""),
            "attachment manifest loading should distinguish missing manifests from retryable fetch or parse failures"
        );
        assert!(
            attachments_js.contains("if (shouldCacheManifestAbsence(error)) {")
                && attachments_js.contains("throw error;")
                && attachments_js.contains(
                    "createAttachmentError(\"Attachment request invalidated\", \"ATTACHMENT_REQUEST_INVALIDATED\")"
                )
                && attachments_js
                    .matches("error?.code === \"ATTACHMENT_REQUEST_INVALIDATED\"")
                    .count()
                    >= 2
                && !attachments_js.contains("message.includes("),
            "attachment invalidation handling should use stable error codes instead of brittle string matching"
        );
    }

    #[test]
    fn test_conversation_attachment_state_keeps_transient_manifest_failures_retryable() {
        let conversation_js = include_str!("../src/pages_assets/conversation.js");
        assert!(
            conversation_js.contains("state.ready = true;")
                && conversation_js.contains("return state.available;")
                && conversation_js
                    .contains("if (error?.code === \"ATTACHMENT_REQUEST_INVALIDATED\") {")
                && conversation_js.contains("state.ready = false;")
                && conversation_js.contains("state.available = false;"),
            "conversation attachment readiness should only become terminal after a successful or absent manifest load, not after a transient manifest failure"
        );
    }

    #[test]
    fn test_search_keyboard_navigation_tracks_logical_result_indices() {
        let search_js = include_str!("../src/pages_assets/search.js");
        assert!(
            search_js.contains("function focusResultCardAtIndex(index, align = \"start\") {")
                && search_js.contains("virtualList.scrollToIndex(index, align);")
                && search_js.contains("return elements.resultsList.querySelector(`.result-card[data-result-index=\"${index}\"]`);"),
            "search keyboard navigation should resolve result focus by logical index so virtualized results beyond the current DOM window stay reachable"
        );
        assert!(
            search_js.contains("data-result-index=\"${index}\"")
                && search_js.contains("article.dataset.resultIndex = String(index);"),
            "both direct and virtual result cards should expose a stable logical index for keyboard navigation"
        );
        assert!(
            search_js.contains("focusResultCardAtIndex(currentIndex + 1, \"end\");")
                && search_js.contains("focusResultCardAtIndex(currentIndex - 1, \"start\");")
                && search_js
                    .contains("focusResultCardAtIndex(currentResults.length - 1, \"end\");"),
            "Arrow/Home/End navigation should move by logical result index instead of only among currently rendered siblings"
        );
    }

    #[test]
    fn test_attachment_blob_loading_deduplicates_concurrent_requests() -> Result<()> {
        run_node_module_assertions(
            r#"
                import {
                    loadBlob,
                    loadBlobAsUrl,
                    reset,
                    getCacheStats,
                } from './src/pages_assets/attachments.js';

                const hash = 'a'.repeat(64);
                const dek = new Uint8Array([1, 2, 3, 4]);
                const exportId = new Uint8Array([5, 6, 7, 8]);

                let fetchCalls = 0;
                let decryptCalls = 0;
                let urlCalls = 0;

                const originalFetch = globalThis.fetch;
                const originalImportKey = globalThis.crypto.subtle.importKey;
                const originalDeriveBits = globalThis.crypto.subtle.deriveBits;
                const originalDecrypt = globalThis.crypto.subtle.decrypt;
                const originalCreateObjectURL = URL.createObjectURL;
                const originalRevokeObjectURL = URL.revokeObjectURL;

                globalThis.fetch = async (url) => {
                    fetchCalls += 1;
                    if (!String(url).endsWith(`/${hash}.bin`)) {
                        throw new Error(`unexpected fetch url: ${url}`);
                    }
                    return {
                        ok: true,
                        status: 200,
                        arrayBuffer: async () => new Uint8Array([9, 8, 7, 6]).buffer,
                    };
                };

                globalThis.crypto.subtle.importKey = async () => ({});
                globalThis.crypto.subtle.deriveBits = async () => new Uint8Array(12).buffer;
                globalThis.crypto.subtle.decrypt = async () => {
                    decryptCalls += 1;
                    await Promise.resolve();
                    return new Uint8Array([1, 2, 3]).buffer;
                };

                URL.createObjectURL = () => {
                    urlCalls += 1;
                    return `blob:test-${urlCalls}`;
                };
                URL.revokeObjectURL = () => {};

                try {
                    reset();

                    const [blobA, blobB] = await Promise.all([
                        loadBlob(hash, dek, exportId),
                        loadBlob(hash, dek, exportId),
                    ]);

                    if (fetchCalls !== 1 || decryptCalls !== 1) {
                        throw new Error(`expected one fetch and one decrypt for concurrent blob loads, got fetch=${fetchCalls} decrypt=${decryptCalls}`);
                    }
                    if (blobA !== blobB) {
                        throw new Error('expected concurrent blob loads to share the same cached Uint8Array instance');
                    }

                    const [urlA, urlB] = await Promise.all([
                        loadBlobAsUrl(hash, 'image/png', dek, exportId),
                        loadBlobAsUrl(hash, 'image/png', dek, exportId),
                    ]);

                    if (urlCalls !== 1) {
                        throw new Error(`expected one object URL for concurrent URL loads, got ${urlCalls}`);
                    }
                    if (urlA !== urlB) {
                        throw new Error(`expected concurrent URL loads to share one object URL, got ${urlA} vs ${urlB}`);
                    }

                    const stats = getCacheStats();
                    if (stats.entries !== 1) {
                        throw new Error(`expected one cache entry after deduped blob loads, got ${JSON.stringify(stats)}`);
                    }
                } finally {
                    reset();
                    globalThis.fetch = originalFetch;
                    globalThis.crypto.subtle.importKey = originalImportKey;
                    globalThis.crypto.subtle.deriveBits = originalDeriveBits;
                    globalThis.crypto.subtle.decrypt = originalDecrypt;
                    URL.createObjectURL = originalCreateObjectURL;
                    URL.revokeObjectURL = originalRevokeObjectURL;
                }
            "#,
        )
    }

    #[test]
    fn test_attachment_image_loading_handles_immediately_complete_images() -> Result<()> {
        run_node_module_assertions(
            r#"
                function makeClassList(owner) {
                    return {
                        add(...names) {
                            const set = new Set(owner.className.split(/\s+/).filter(Boolean));
                            names.forEach((name) => set.add(name));
                            owner.className = [...set].join(' ');
                        },
                        remove(...names) {
                            const set = new Set(owner.className.split(/\s+/).filter(Boolean));
                            names.forEach((name) => set.delete(name));
                            owner.className = [...set].join(' ');
                        },
                        contains(name) {
                            return owner.className.split(/\s+/).filter(Boolean).includes(name);
                        },
                    };
                }

                class FixtureElement {
                    constructor(tagName = 'div') {
                        this.tagName = tagName.toUpperCase();
                        this.children = [];
                        this.dataset = {};
                        this.listeners = new Map();
                        this.className = '';
                        this.classList = makeClassList(this);
                        this.innerHTML = '';
                        this.textContent = '';
                        this.parentElement = null;
                        this.complete = false;
                        this.naturalWidth = 1;
                        this._src = '';
                        this.onload = null;
                        this.onerror = null;
                    }

                    appendChild(child) {
                        child.parentElement = this;
                        this.children.push(child);
                        return child;
                    }

                    addEventListener(type, handler) {
                        this.listeners.set(type, handler);
                    }

                    removeEventListener(type, handler) {
                        if (this.listeners.get(type) === handler) {
                            this.listeners.delete(type);
                        }
                    }

                    set src(value) {
                        this._src = value;
                        this.complete = true;
                        if (typeof this.onload === 'function') {
                            this.onload();
                        }
                    }

                    get src() {
                        return this._src;
                    }
                }

                const originalDocument = globalThis.document;
                const originalIntersectionObserver = globalThis.IntersectionObserver;
                const originalFetch = globalThis.fetch;
                const originalImportKey = globalThis.crypto.subtle.importKey;
                const originalDeriveBits = globalThis.crypto.subtle.deriveBits;
                const originalDecrypt = globalThis.crypto.subtle.decrypt;
                const originalCreateObjectURL = URL.createObjectURL;
                const originalRevokeObjectURL = URL.revokeObjectURL;

                globalThis.document = {
                    createElement(tagName) {
                        return new FixtureElement(tagName);
                    },
                };
                globalThis.IntersectionObserver = class {
                    observe() {}
                    disconnect() {}
                };

                globalThis.fetch = async () => ({
                    ok: true,
                    status: 200,
                    arrayBuffer: async () => new Uint8Array([1, 2, 3, 4]).buffer,
                });
                globalThis.crypto.subtle.importKey = async () => ({});
                globalThis.crypto.subtle.deriveBits = async () => new Uint8Array(12).buffer;
                globalThis.crypto.subtle.decrypt = async () => new Uint8Array([9, 8, 7]).buffer;
                URL.createObjectURL = () => 'blob:immediate-image';
                URL.revokeObjectURL = () => {};

                try {
                    const { createAttachmentElement, reset } = await import('./src/pages_assets/attachments.js');

                    reset();

                    const element = createAttachmentElement(
                        {
                            hash: 'a'.repeat(64),
                            mime_type: 'image/png',
                            filename: 'fast.png',
                            size_bytes: 3,
                            message_id: 1,
                        },
                        new Uint8Array([1, 2, 3, 4]),
                        new Uint8Array([5, 6, 7, 8]),
                    );

                    const placeholder = element.children[0];
                    const clickHandler = placeholder.listeners.get('click');
                    if (typeof clickHandler !== 'function') {
                        throw new Error('expected image attachment placeholder click handler');
                    }

                    const outcome = await Promise.race([
                        clickHandler().then(() => 'resolved'),
                        new Promise((resolve) => setTimeout(() => resolve('timeout'), 0)),
                    ]);

                    if (outcome !== 'resolved') {
                        throw new Error('expected immediate-complete image load to resolve without hanging');
                    }

                    const img = element.children[2];
                    if (img.src !== 'blob:immediate-image' || img.classList.contains('hidden')) {
                        throw new Error('expected immediate-complete image to become visible after load');
                    }
                } finally {
                    globalThis.document = originalDocument;
                    globalThis.IntersectionObserver = originalIntersectionObserver;
                    globalThis.fetch = originalFetch;
                    globalThis.crypto.subtle.importKey = originalImportKey;
                    globalThis.crypto.subtle.deriveBits = originalDeriveBits;
                    globalThis.crypto.subtle.decrypt = originalDecrypt;
                    URL.createObjectURL = originalCreateObjectURL;
                    URL.revokeObjectURL = originalRevokeObjectURL;
                }
            "#,
        )
    }

    #[test]
    fn test_worker_message_paths_guard_malformed_payloads_and_report_generic_failures() {
        let auth_js = include_str!("../src/pages_assets/auth.js");
        assert!(
            auth_js.contains(
                "const payload = event?.data && typeof event.data === \"object\" ? event.data : null;"
            ) && auth_js.contains("Ignoring malformed worker message payload")
                && auth_js
                    .contains("void handleWorkerError(new Error(\"Malformed worker response\"));")
                && auth_js.contains("case \"WORKER_ERROR\":")
                && auth_js.contains(
                    "void handleWorkerError(new Error(`Unknown worker message type: ${type}`));"
                ),
            "auth-side worker message handling should fail closed on malformed or unknown payloads and surface generic worker failures"
        );

        let crypto_worker_js = include_str!("../src/pages_assets/crypto_worker.js");
        assert!(
            crypto_worker_js.contains("Ignoring malformed worker request payload")
                && crypto_worker_js.contains("type: \"WORKER_ERROR\",")
                && crypto_worker_js.contains("error: \"Malformed worker request payload\",")
                && crypto_worker_js
                    .contains("throw new Error(`Unknown worker message type: ${type}`);")
                && crypto_worker_js.contains("type: getWorkerFailureMessageType(type),")
                && crypto_worker_js.contains("return \"WORKER_ERROR\";"),
            "crypto worker should report malformed or unknown payloads and fall back to a generic worker failure type"
        );
    }

    #[test]
    fn test_crypto_worker_rejects_unsupported_archive_compression() {
        let crypto_worker_js = include_str!("../src/pages_assets/crypto_worker.js");
        assert!(
            crypto_worker_js.contains("cfg.compression !== \"deflate\"")
                && crypto_worker_js.contains("Unsupported archive compression")
                && !crypto_worker_js.contains("// No compression"),
            "crypto worker should fail closed when encrypted config.json declares unsupported compression"
        );
    }

    #[test]
    fn test_crypto_worker_inflates_each_encrypted_payload_chunk_independently() {
        let crypto_worker_js = include_str!("../src/pages_assets/crypto_worker.js");
        assert!(
            crypto_worker_js.contains("dbBytes = new Uint8Array(payload.total_plaintext_size);")
                && crypto_worker_js
                    .contains("await inflateInto(compressedChunk, destination, controller.signal)")
                && crypto_worker_js.contains("payload.chunk_size")
                && crypto_worker_js.contains(
                    "dbBytes.subarray(totalDecrypted, totalDecrypted + payload.chunk_size)"
                )
                && crypto_worker_js.contains("destination.set(block, written);")
                && crypto_worker_js.contains("block.fill(0);")
                && !crypto_worker_js.contains("const plaintextChunks = [];")
                && !crypto_worker_js
                    .contains("const compressed = concatenateChunks(decryptedChunks);"),
            "crypto worker must inflate each independent chunk directly into one bounded database buffer"
        );
    }

    #[test]
    fn test_crypto_worker_allows_zero_chunk_archives_like_rust_validator() {
        let crypto_worker_js = include_str!("../src/pages_assets/crypto_worker.js");
        assert!(
            crypto_worker_js.contains("payload.chunk_count < 0")
                && !crypto_worker_js.contains("payload.chunk_count <= 0"),
            "crypto worker payload metadata validation should match Rust and allow zero chunks with an empty file list"
        );
    }

    #[test]
    fn test_crypto_worker_rejects_oversized_chunk_size_like_rust_validator() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const code = fs.readFileSync('./src/pages_assets/crypto_worker.js', 'utf8');
                const context = {
                    console,
                    atob: globalThis.atob,
                    btoa: globalThis.btoa,
                    self: {
                        location: { href: 'https://example.test/archive/' },
                        postMessage() {},
                    },
                };
                vm.createContext(context);
                vm.runInContext(code, context);

                const config = {
                    version: 2,
                    compression: 'deflate',
                    payload: {
                        chunk_size: 32 * 1024 * 1024,
                        chunk_count: 0,
                        total_compressed_size: 0,
                        total_plaintext_size: 0,
                        files: [],
                    },
                    export_id: Buffer.alloc(16).toString('base64'),
                    base_nonce: Buffer.alloc(12).toString('base64'),
                    kdf_defaults: {
                        memory_kb: 65536,
                        iterations: 3,
                        parallelism: 4,
                    },
                    key_slots: [{
                        id: 0,
                        slot_type: 'password',
                        kdf: 'argon2id',
                        salt: Buffer.alloc(16).toString('base64'),
                        wrapped_dek: Buffer.alloc(48).toString('base64'),
                        nonce: Buffer.alloc(12).toString('base64'),
                        argon2_params: {
                            memory_kb: 65536,
                            iterations: 3,
                            parallelism: 4,
                        },
                    }],
                };

                context.validateSupportedPayloadFormat(config);

                config.payload.chunk_size += 1;
                let rejected = false;
                try {
                    context.validateSupportedPayloadFormat(config);
                } catch (error) {
                    if (!String(error.message).includes('exceeds maximum')) {
                        throw new Error(`unexpected oversized chunk_size error: ${error.message}`);
                    }
                    rejected = true;
                }

                if (!rejected) {
                    throw new Error('oversized encrypted archive chunk_size should be rejected');
                }
            "#,
        )
    }

    #[test]
    fn crypto_worker_rejects_dangerous_archive_metadata_before_crypto() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const code = fs.readFileSync('./src/pages_assets/crypto_worker.js', 'utf8');
                const context = {
                    console,
                    atob: globalThis.atob,
                    btoa: globalThis.btoa,
                    self: {
                        location: { href: 'https://example.test/archive/' },
                        postMessage() {},
                    },
                };
                vm.createContext(context);
                vm.runInContext(code, context);

                const baseConfig = () => ({
                    version: 2,
                    compression: 'deflate',
                    export_id: Buffer.alloc(16).toString('base64'),
                    base_nonce: Buffer.alloc(12).toString('base64'),
                    kdf_defaults: {
                        memory_kb: 65536,
                        iterations: 3,
                        parallelism: 4,
                    },
                    payload: {
                        chunk_size: 1024,
                        chunk_count: 0,
                        total_compressed_size: 0,
                        total_plaintext_size: 0,
                        files: [],
                    },
                    key_slots: [{
                        id: 0,
                        slot_type: 'password',
                        kdf: 'argon2id',
                        salt: Buffer.alloc(16).toString('base64'),
                        wrapped_dek: Buffer.alloc(48).toString('base64'),
                        nonce: Buffer.alloc(12).toString('base64'),
                        argon2_params: {
                            memory_kb: 65536,
                            iterations: 3,
                            parallelism: 4,
                        },
                    }],
                });

                const expectRejected = (mutate, expectedMessage) => {
                    const config = baseConfig();
                    mutate(config);
                    try {
                        context.validateSupportedPayloadFormat(config);
                    } catch (error) {
                        if (!String(error.message).includes(expectedMessage)) {
                            throw new Error(`expected ${expectedMessage}, got: ${error.message}`);
                        }
                        return;
                    }
                    throw new Error(`dangerous metadata was accepted: ${expectedMessage}`);
                };

                context.validateSupportedPayloadFormat(baseConfig());
                expectRejected(config => { config.key_slots = []; }, 'at least one key slot');
                expectRejected(config => {
                    config.key_slots[0].argon2_params.memory_kb = 0x7fffffff;
                }, 'Unsupported archive key_slots.argon2_params.memory_kb');
                expectRejected(config => {
                    config.key_slots.push({ ...config.key_slots[0] });
                }, 'Duplicate archive key slot id');
                expectRejected(config => {
                    config.payload.total_plaintext_size = 1;
                }, 'expected 1 chunks');
                expectRejected(config => {
                    config.payload.chunk_count = 4097;
                }, 'browser limit is 4096');
                expectRejected(config => {
                    config.payload.total_plaintext_size = 512 * 1024 * 1024 + 1;
                }, 'Archive plaintext exceeds');
                expectRejected(config => {
                    config.payload.total_compressed_size = 640 * 1024 * 1024 + 1;
                }, 'Archive ciphertext exceeds');
                expectRejected(config => {
                    config.payload.files = ['payload/../secret.bin'];
                    config.payload.chunk_count = 1;
                    config.payload.total_plaintext_size = 1;
                    config.payload.total_compressed_size = 17;
                }, 'Invalid payload file entry 0');
            "#,
        )
    }

    #[test]
    fn crypto_worker_fflate_fallback_is_input_sliced_and_output_bounded() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const code = fs.readFileSync('./src/pages_assets/crypto_worker.js', 'utf8');
                const pushes = [];
                const context = {
                    console,
                    atob: globalThis.atob,
                    btoa: globalThis.btoa,
                    Uint8Array,
                    self: {
                        location: { href: 'https://example.test/archive/' },
                        postMessage() {},
                        DecompressionStream: class {
                            constructor() { throw new Error('deflate-raw unsupported'); }
                        },
                        fflate: {
                            Inflate: class {
                                constructor(ondata) { this.ondata = ondata; }
                                push(chunk, final) {
                                    pushes.push({ length: chunk.byteLength, final });
                                    this.ondata(new Uint8Array(1), final);
                                }
                            },
                        },
                    },
                };
                vm.createContext(context);
                vm.runInContext(code, context);

                const inflated = await context.inflateInto(
                    new Uint8Array(40_000),
                    new Uint8Array(100_000)
                );
                if (inflated !== 3) {
                    throw new Error(`expected one output byte per input slice, got ${inflated}`);
                }
                const expectedLengths = [16_384, 16_384, 7_232];
                if (JSON.stringify(pushes.map(push => push.length)) !== JSON.stringify(expectedLengths)) {
                    throw new Error(`expected bounded 16 KiB input slices, got ${JSON.stringify(pushes)}`);
                }
                if (pushes.slice(0, -1).some(push => push.final) || !pushes.at(-1).final) {
                    throw new Error(`only the final fflate input slice may be final: ${JSON.stringify(pushes)}`);
                }

                let cumulativePushes = 0;
                context.self.fflate.Inflate = class {
                    constructor(ondata) { this.ondata = ondata; }
                    push(_chunk, final) {
                        cumulativePushes += 1;
                        this.ondata(new Uint8Array(3), final);
                    }
                };
                let rejected = false;
                try {
                    await context.inflateInto(new Uint8Array(40), new Uint8Array(5));
                } catch (error) {
                    if (!String(error.message).includes('5-byte archive limit')) {
                        throw new Error(`unexpected decompression-bound error: ${error.message}`);
                    }
                    rejected = true;
                }
                if (!rejected) {
                    throw new Error('streaming inflater accepted expansion past declared chunk_size');
                }
                if (cumulativePushes !== 2) {
                    throw new Error(`expected cumulative bound to stop after two pushes, got ${cumulativePushes}`);
                }
            "#,
        )
    }

    #[test]
    fn unencrypted_database_stream_enforces_exact_bound_and_zeroizes_chunks() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const source = fs.readFileSync('./src/pages_assets/auth.js', 'utf8');
                const start = source.indexOf('async function readResponseBytesExact(');
                const end = source.indexOf('\nfunction getUnencryptedPayloadPath()', start);
                if (start < 0 || end < 0) {
                    throw new Error('could not isolate unencrypted response reader');
                }
                const code = `
                    const MAX_BROWSER_DATABASE_SIZE = 512 * 1024 * 1024;
                    ${source.slice(start, end)}
                `;
                const context = { Uint8Array };
                vm.createContext(context);
                vm.runInContext(code, context);

                function responseFrom(chunks, headers = {}) {
                    let offset = 0;
                    let cancellations = 0;
                    return {
                        response: {
                            headers: {
                                get(name) { return headers[name.toLowerCase()] ?? null; },
                            },
                            body: {
                                getReader() {
                                    return {
                                        async read() {
                                            if (offset >= chunks.length) return { done: true };
                                            return { done: false, value: chunks[offset++] };
                                        },
                                        async cancel() { cancellations += 1; },
                                    };
                                },
                            },
                        },
                        cancellationCount() { return cancellations; },
                    };
                }

                const first = new Uint8Array([1, 2]);
                const second = new Uint8Array([3, 4]);
                const exact = responseFrom([first, second], { 'content-length': '4' });
                const bytes = await context.readResponseBytesExact(
                    exact.response,
                    4,
                    'fixture database'
                );
                if (Buffer.from(bytes).toString('hex') !== '01020304') {
                    throw new Error(`exact stream was reconstructed incorrectly: ${bytes}`);
                }
                if (first.some(Boolean) || second.some(Boolean)) {
                    throw new Error('source response chunks were not zeroized after copying');
                }

                const oversizedChunk = new Uint8Array([9, 8, 7]);
                const oversized = responseFrom([oversizedChunk]);
                let oversizedRejected = false;
                try {
                    await context.readResponseBytesExact(
                        oversized.response,
                        2,
                        'fixture database'
                    );
                } catch (error) {
                    oversizedRejected = String(error.message).includes('declared 2-byte size');
                }
                if (!oversizedRejected || oversized.cancellationCount() !== 1) {
                    throw new Error('oversized response did not reject and cancel its stream');
                }
                if (oversizedChunk.some(Boolean)) {
                    throw new Error('rejected oversized response chunk was not zeroized');
                }

                const truncated = responseFrom([new Uint8Array([1, 2])]);
                let truncatedRejected = false;
                try {
                    await context.readResponseBytesExact(
                        truncated.response,
                        3,
                        'fixture database'
                    );
                } catch (error) {
                    truncatedRejected = String(error.message).includes('received 2, expected 3');
                }
                if (!truncatedRejected) {
                    throw new Error('truncated response did not fail its exact-size check');
                }
            "#,
        )
    }

    #[test]
    fn unencrypted_database_rejects_partial_http_responses() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const source = fs.readFileSync('./src/pages_assets/auth.js', 'utf8');
                const start = source.indexOf('async function loadUnencryptedDatabase(');
                const end = source.indexOf('\nfunction getUnencryptedPayloadSize()', start);
                if (start < 0 || end < 0) {
                    throw new Error('could not isolate unencrypted database loader');
                }
                const code = `
                    const activeAppInitToken = 1;
                    const ARCHIVE_SCOPE_URL = new URL('https://example.test/archive/');
                    let plaintextTransfer = null;
                    function cancelPlaintextTransfer() { plaintextTransfer?.abort(); }
                    function isCurrentAppInitToken(token) { return token === activeAppInitToken; }
                    function getUnencryptedPayloadPath() { return './payload/data.db'; }
                    function getUnencryptedPayloadSize() { return 4; }
                    ${source.slice(start, end)}
                `;
                const context = {
                    URL, AbortController,
                    fetch: async () => ({ ok: true, status: 206 }),
                };
                vm.createContext(context);
                vm.runInContext(code, context);

                let rejected = false;
                try {
                    await context.loadUnencryptedDatabase(1);
                } catch (error) {
                    rejected = String(error.message).includes('206');
                }
                if (!rejected) {
                    throw new Error('partial 206 database response was accepted as a complete archive');
                }
            "#,
        )
    }

    #[test]
    fn unencrypted_payload_path_rejects_url_decoding_aliases() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const source = fs.readFileSync('./src/pages_assets/auth.js', 'utf8');
                const start = source.indexOf('function normalizeUnencryptedPayloadPath(');
                const end = source.indexOf('\n/**\n * Handle lock button click', start);
                if (start < 0 || end < 0) {
                    throw new Error('could not isolate unencrypted payload path normalizer');
                }
                const context = {};
                vm.createContext(context);
                vm.runInContext(source.slice(start, end), context);

                if (context.normalizeUnencryptedPayloadPath('payload/data.db') !== './payload/data.db') {
                    throw new Error('ordinary generated payload path was rejected');
                }
                for (const encodedPath of [
                    'payload/data%20copy.db',
                    'payload/%64ata.db',
                    'payload/%2e%2e/secret.db',
                    'payload/data.db%3fignored',
                ]) {
                    let rejected = false;
                    try {
                        context.normalizeUnencryptedPayloadPath(encodedPath);
                    } catch (error) {
                        rejected = String(error.message).includes('invalid characters');
                    }
                    if (!rejected) {
                        throw new Error(`URL-decoding alias was accepted: ${encodedPath}`);
                    }
                }
            "#,
        )
    }

    #[test]
    fn crypto_worker_zeroizes_replaced_and_superseded_keys() -> Result<()> {
        run_node_module_assertions(
            r#"
                import fs from 'node:fs';
                import vm from 'node:vm';

                const code = fs.readFileSync('./src/pages_assets/crypto_worker.js', 'utf8');
                const context = {
                    console,
                    atob: globalThis.atob,
                    btoa: globalThis.btoa,
                    self: {
                        location: { href: 'https://example.test/archive/' },
                        postMessage() {},
                    },
                };
                vm.createContext(context);
                vm.runInContext(code, context);
                vm.runInContext(`
                    const first = new Uint8Array(32).fill(0x11);
                    const firstGeneration = beginUnlockAttempt();
                    commitUnlockResult(firstGeneration, first, 1);
                    beginUnlockAttempt();
                    if (first.some(byte => byte !== 0)) {
                        throw new Error('beginning a subsequent unlock did not zero the prior DEK');
                    }

                    const stale = new Uint8Array(32).fill(0x22);
                    const staleGeneration = activeUnlockGeneration;
                    beginUnlockAttempt();
                    let staleRejected = false;
                    try {
                        commitUnlockResult(staleGeneration, stale, 2);
                    } catch (error) {
                        staleRejected = String(error.message).includes('superseded');
                    }
                    if (!staleRejected || stale.some(byte => byte !== 0)) {
                        throw new Error('superseded unlock result was retained or not zeroized');
                    }

                    const latest = new Uint8Array(32).fill(0x33);
                    commitUnlockResult(activeUnlockGeneration, latest, 3);
                    clearKeys();
                    if (latest.some(byte => byte !== 0)) {
                        throw new Error('CLEAR_KEYS did not zero the current DEK');
                    }
                    const decryptGeneration = beginDecryptAttempt();
                    clearKeys();
                    let decryptSuperseded = false;
                    try {
                        ensureCurrentDecryptAttempt(decryptGeneration);
                    } catch (error) {
                        decryptSuperseded = String(error.message).includes('superseded');
                    }
                    if (!decryptSuperseded) {
                        throw new Error('CLEAR_KEYS did not invalidate an in-flight database decrypt');
                    }
                `, context);
            "#,
        )
    }

    #[test]
    fn pages_runtime_uses_pinned_official_vendor_apis() -> Result<()> {
        let database_js = include_str!("../src/pages_assets/database.js");
        let deserialize_call = database_js
            .find("sqliteApi.capi.sqlite3_deserialize(")
            .expect("official sqlite3_deserialize call");
        let ownership_transfer = database_js
            .find("sqliteOwnsBytes = true;")
            .expect("deserialize ownership transfer");
        let result_check = database_js
            .find("candidateDb.checkRc(resultCode);")
            .expect("SQLite result check");
        assert!(deserialize_call < ownership_transfer && ownership_transfer < result_check);
        assert!(
            database_js.contains("SQLITE_DESERIALIZE_FREEONCLOSE")
                && database_js.contains("SQLITE_DESERIALIZE_READONLY")
                && database_js.contains("const SQLITE_DESERIALIZE_PADDING = 20;")
                && database_js.contains("const MAX_BROWSER_DATABASE_SIZE = 512 * 1024 * 1024;")
                && database_js.contains("const MAX_WASM32_ALLOCATION_SIZE = 0xffffffff;")
                && database_js.contains("checkedDatabaseAllocationSize(dbBytes.byteLength)")
                && database_js
                    .contains("Ownership of a valid Uint8Array transfers to this function")
                && database_js.contains("dbBytes.fill(0);")
                && !database_js.contains("new Uint8Array(dbBytes)")
                && database_js.contains("wasmHeap.fill(")
                && database_js.contains("wasmOffset + allocationSize")
                && database_js.contains("if (wasmPtr && !sqliteOwnsBytes)")
                && database_js.contains("./vendor/sqlite3.mjs")
                && database_js.contains("stmt.finalize();")
                && database_js.contains("stmt.get({})")
                && database_js.contains("stmt.get(0)")
                && database_js.contains("sqlite3.wasm.heap8u()")
                && !database_js.contains("new sqlite3.oo1.OpfsDb")
                && !database_js.contains("writeBytesToOPFS")
                && database_js.contains("decrypted database bytes remain memory-only")
                && !database_js.contains("stmt.free()")
                && !database_js.contains("getAsObject()")
        );

        let worker_js = include_str!("../src/pages_assets/crypto_worker.js");
        assert!(
            worker_js.contains("self.loadArgon2WasmBinary = async () =>")
                && worker_js.contains("./vendor/argon2.wasm")
                && worker_js.contains("./vendor/argon2-wasm.js")
                && worker_js.contains("./vendor/argon2.js")
                && worker_js.contains("./vendor/fflate.js")
                && !worker_js.contains("./vendor/fflate.min.js")
                && !worker_js.contains("./vendor/sqlite3.js")
                && !worker_js.contains("async function initDatabase(")
                && !worker_js.contains("let config = null;")
                && worker_js.contains("Recovery secret must contain at least 24 bytes")
                && worker_js.contains("MAX_BROWSER_ARCHIVE_CHUNKS = 4096")
                && worker_js.contains("cannot be read safely without streaming response support")
                && worker_js.contains("return concatenateAndZeroChunks(chunks);")
                && worker_js.contains("const generation = beginDecryptAttempt();")
                && worker_js.contains("ensureCurrentDecryptAttempt(job.generation);")
                && worker_js.contains("invalidateDecryptAttempts();")
                // Each prefetched ciphertext chunk is scrubbed once consumed.
                && worker_js.contains(
                    "yield { index, bytes: slot.bytes };\n      } finally {\n        slot.bytes?.fill(0);"
                )
                && worker_js.contains("passwordBytes.fill(0);")
                && worker_js.contains("result.hash.fill(0);")
                && !worker_js.contains("await response.arrayBuffer()")
                && worker_js.matches("writer.abort(error)").count() == 1
                && worker_js.contains(
                    "await Promise.allSettled([reader.cancel(error), writer.abort(error), writePromise]);"
                )
        );

        // The message handlers queue one unlock job at a time (edf9c7af);
        // these job runners derive the KEK and unwrap the DEK.
        assert!(
            worker_js.contains("return enqueueUnlock(\"password\", password, cfg, requestId);")
                && worker_js.contains(
                    "return enqueueUnlock(\"recovery\", recoverySecret, cfg, requestId);"
                )
                && worker_js.contains("await runPasswordUnlock(job);")
                && worker_js.contains("await runRecoveryUnlock(job);")
        );
        for unlock_function in ["runPasswordUnlock", "runRecoveryUnlock"] {
            let signature = format!("async function {unlock_function}");
            let function_body = worker_js
                .split_once(signature.as_str())
                .unwrap_or_else(|| panic!("missing {unlock_function}"))
                .1
                .split_once("\n}\n")
                .unwrap_or_else(|| panic!("unbounded {unlock_function}"))
                .0;
            let derive_offset = function_body
                .find("const kek = await deriveKekFrom")
                .unwrap_or_else(|| panic!("missing KEK derivation in {unlock_function}"));
            let unwrap_try_offset = function_body
                .find("let unwrappedDek = null;\n      try {")
                .unwrap_or_else(|| panic!("missing unwrap-only catch in {unlock_function}"));
            assert!(
                derive_offset < unwrap_try_offset
                    && function_body.contains("if (error?.name !== \"OperationError\")"),
                "{unlock_function} must not relabel KDF/runtime failures as bad credentials"
            );
        }

        let auth_js = include_str!("../src/pages_assets/auth.js");
        let auth_function = |declaration: &str| {
            auth_js
                .split_once(declaration)
                .and_then(|(_, tail)| tail.split_once("\n}\n"))
                .map(|(body, _)| body)
                .ok_or_else(|| anyhow::anyhow!("missing or unbounded {declaration}"))
        };
        let loader = auth_function("async function loadUnencryptedDatabase(")?;
        let stream = auth_function("async function readResponseBytesExact(")?;
        assert!(
            loader.contains("const expectedSize = getUnencryptedPayloadSize();")
                && loader.contains("if (response.status !== 200) throw new Error(")
                && loader.contains(
                    "dbBytes = await readResponseBytesExact(response, expectedSize, \"Unencrypted database\", signal);"
                )
                && loader.contains("const wipe = () => dbBytes?.fill(0);")
                && loader.contains("signal.addEventListener(\"abort\", wipe, { once: true });")
                && loader.contains(
                    "finally {\n    signal.removeEventListener(\"abort\", wipe);\n    wipe();"
                )
                && stream.contains("response.body.getReader()")
                && stream.contains("bytes = new Uint8Array(expectedSize);")
                && stream.contains("nextLength > expectedSize")
                && stream.contains("if (totalLength !== expectedSize)")
                && stream.contains("finally {\n        value.fill(0);")
                && stream.contains("catch (error) {\n    bytes?.fill(0);")
                && !auth_js.contains("isOpfsEnabled")
                && !auth_js.contains("opfsEnabled")
                && !auth_js.contains("new Uint8Array(await response.arrayBuffer())"),
            "unencrypted database loading must stream within its declared size and zero temporary plaintext bytes"
        );

        let attrs = include_str!("../.gitattributes");
        assert!(attrs.contains("src/pages_assets/vendor/sqlite3.mjs whitespace=-trailing-space"));
        assert!(attrs.contains(
            "src/pages_assets/vendor/sqlite3-opfs-async-proxy.js whitespace=-trailing-space"
        ));

        let sw_js = include_str!("../src/pages_assets/sw.js");
        for vendor_asset in EXPECTED_VENDOR_ASSETS {
            assert!(
                sw_js.contains(&format!("\"./{vendor_asset}\"")),
                "service worker must cache {vendor_asset}"
            );
        }
        // Every static asset is stored under the runtime caching policy, and
        // one failed asset fails installation after its siblings settle.
        assert!(
            sw_js.contains("await Promise.allSettled(STATIC_ASSETS.map(async (asset) => {")
                && sw_js.contains("await cache.put(url, response);")
                && sw_js.contains("if (failed) throw failed.reason;")
        );
        Ok(())
    }
}
