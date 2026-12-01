//! Verify command for CI pipelines.
//!
//! Provides `cass pages --verify <PATH>` to validate an existing export bundle for CI/CD.
//! The verifier confirms correct structure, config schema, payload integrity, and
//! the absence of secrets in site/.

use anyhow::{Context, Result, bail};
use base64::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;

use super::archive_config::{ArchiveConfig, UnencryptedConfig};
use super::bundle::{IntegrityManifest, validate_pinned_vendor_assets};
use super::encrypt::{
    EncryptionConfig, KdfAlgorithm, SCHEMA_VERSION, SlotType, validate_supported_payload_format,
};
#[cfg(test)]
use super::errors::DecryptError;
use super::profiles::ShareProfile;
use super::redact::RedactionEngine;
use crate::franken_sync::compat::RowExt;
use std::fmt;

/// Maximum chunk file size (GitHub Pages hard limit)
const MAX_CHUNK_SIZE: u64 = 100 * 1024 * 1024; // 100 MB

/// Maximum chunk_size config value (32 MiB)
const MAX_CONFIG_CHUNK_SIZE: usize = 32 * 1024 * 1024;

/// Browser runtime ceilings: the viewer holds plaintext plus a WASM copy and
/// must not accept an archive that implies unbounded fetch/decompression work.
const MAX_BROWSER_ARCHIVE_CHUNKS: usize = 4_096;
const MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE: u64 = 512 * 1024 * 1024;
const MAX_BROWSER_ARCHIVE_CIPHERTEXT_SIZE: u64 = 640 * 1024 * 1024;

/// Integrity manifest schema understood by this verifier.
const INTEGRITY_MANIFEST_VERSION: u8 = 1;

/// Required files that must exist in site/
const REQUIRED_FILES: &[&str] = &[
    "index.html",
    "config.json",
    "sw.js",
    "viewer.js",
    "auth.js",
    "styles.css",
    "robots.txt",
    ".nojekyll",
];

/// Files that indicate secret leakage
const SECRET_FILES: &[&str] = &[
    // Pre-fix bundles placed source-wide analytics outside the encrypted payload.
    "analytics_status.json",
    "recovery-secret.txt",
    "qr-code.png",
    "qr-code.svg",
    "master-key.json",
];

/// Directories that should not exist in site/
const SECRET_DIRS: &[&str] = &["private"];

/// JSON keys in config.json that indicate plaintext secret leakage.
const FORBIDDEN_CONFIG_KEYS: &[(&str, &str)] = &[
    ("password", "password field"),
    ("secret", "secret field"),
    ("private_key", "private_key field"),
    ("master_key", "master_key field"),
    ("recovery_secret", "recovery_secret"),
];

const ENCRYPTED_CONFIG_KEYS: &[&str] = &[
    "version",
    "export_id",
    "base_nonce",
    "compression",
    "kdf_defaults",
    "payload",
    "key_slots",
    // Slot-id high-water mark written by key add/revoke (2l1b0.61).
    "next_slot_id",
];
const UNENCRYPTED_CONFIG_KEYS: &[&str] = &["encrypted", "version", "payload", "warning"];
const ENCRYPTED_PAYLOAD_KEYS: &[&str] = &[
    "chunk_size",
    "chunk_count",
    "total_compressed_size",
    "total_plaintext_size",
    "files",
];
const UNENCRYPTED_PAYLOAD_KEYS: &[&str] = &["path", "format", "size_bytes"];
const ARGON2_PARAM_KEYS: &[&str] = &["memory_kb", "iterations", "parallelism"];
const KEY_SLOT_KEYS: &[&str] = &[
    "id",
    "slot_type",
    "kdf",
    "salt",
    "wrapped_dek",
    "nonce",
    "argon2_params",
];

/// Verification result for a single check
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    /// Whether the check passed
    pub passed: bool,
    /// Details about the check (empty if passed, error message if failed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl CheckResult {
    fn pass() -> Self {
        Self {
            passed: true,
            details: None,
        }
    }

    fn fail(details: impl Into<String>) -> Self {
        Self {
            passed: false,
            details: Some(details.into()),
        }
    }
}

/// Summary of all verification checks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyChecks {
    pub required_files: CheckResult,
    pub config_schema: CheckResult,
    pub payload_manifest: CheckResult,
    pub size_limits: CheckResult,
    pub integrity: CheckResult,
    pub no_secrets_in_site: CheckResult,
    /// A plaintext archive holds no value its declared share profile removes.
    pub share_profile: CheckResult,
}

impl VerifyChecks {
    /// Returns true if all checks passed
    pub fn all_passed(&self) -> bool {
        self.required_files.passed
            && self.config_schema.passed
            && self.payload_manifest.passed
            && self.size_limits.passed
            && self.integrity.passed
            && self.no_secrets_in_site.passed
            && self.share_profile.passed
    }
}

/// What verification established about a bundle's share profile (2l1b0.60).
///
/// An encrypted bundle records its profile inside the payload, which
/// verification cannot open, so only plaintext archives are rescanned.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareProfileEvidence {
    /// Profile recorded in the plaintext archive's `export_meta`.
    pub declared: Option<String>,
    /// Whether every exported text surface was rescanned with that profile's rules.
    pub rescanned: bool,
    /// Values those rules would still rewrite, counted per surface; never the values.
    pub residual: BTreeMap<String, u64>,
}

/// Complete verification result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    /// Overall status: "valid" or "invalid"
    pub status: String,
    /// Individual check results
    pub checks: VerifyChecks,
    /// Share profile declared by, and rescanned in, a plaintext archive
    pub share_profile: ShareProfileEvidence,
    /// Warning messages (non-fatal issues)
    pub warnings: Vec<String>,
    /// Total site size in bytes
    pub site_size_bytes: u64,
}

/// Verify a bundle export
///
/// # Arguments
/// * `path` - Path to the export root (containing site/) or site/ directory itself
/// * `verbose` - Whether to print detailed progress
///
/// # Returns
/// `VerifyResult` with all check outcomes
pub fn verify_bundle(path: &Path, verbose: bool) -> Result<VerifyResult> {
    // Resolve to site/ directory
    let site_dir = super::resolve_site_dir(path)?;

    if verbose {
        println!("Verifying bundle at: {}", site_dir.display());
    }

    let mut warnings = Vec::new();

    // Check 1: Required files
    if verbose {
        println!("  Checking required files...");
    }
    let required_files = check_required_files(&site_dir);

    // Check 2: Config schema (only if config.json exists)
    if verbose {
        println!("  Checking config.json schema...");
    }
    let config_schema = if site_dir.join("config.json").exists() {
        check_config_schema(&site_dir)
    } else {
        CheckResult::fail("config.json not found")
    };

    // Check 3: Payload manifest
    if verbose {
        println!("  Checking payload manifest...");
    }
    let payload_manifest = check_payload_manifest(&site_dir);

    // Check 4: Size limits
    if verbose {
        println!("  Checking size limits...");
    }
    let size_limits = check_size_limits(&site_dir);

    // Check 5: Integrity (if integrity.json exists)
    if verbose {
        println!("  Checking integrity...");
    }
    let integrity = if site_dir.join("integrity.json").exists() {
        check_integrity(&site_dir, verbose)
    } else {
        CheckResult::fail("integrity.json missing — bundle integrity cannot be verified")
    };

    // Check 6: No secrets in site/
    if verbose {
        println!("  Checking for secret leakage...");
    }
    let no_secrets_in_site = check_no_secrets(&site_dir);

    // Check 7: Share profile (plaintext archives only)
    if verbose {
        println!("  Checking share-profile redaction...");
    }
    let (share_profile_check, share_profile) = check_share_profile(&site_dir, &mut warnings);

    // Calculate total site size
    let site_size_bytes = calculate_dir_size(&site_dir)?;

    let checks = VerifyChecks {
        required_files,
        config_schema,
        payload_manifest,
        size_limits,
        integrity,
        no_secrets_in_site,
        share_profile: share_profile_check,
    };

    let status = if checks.all_passed() {
        "valid".to_string()
    } else {
        "invalid".to_string()
    };

    Ok(VerifyResult {
        status,
        checks,
        share_profile,
        warnings,
        site_size_bytes,
    })
}

fn failed_check_details(verification: &VerifyResult) -> String {
    [
        ("required_files", &verification.checks.required_files),
        ("config_schema", &verification.checks.config_schema),
        ("payload_manifest", &verification.checks.payload_manifest),
        ("size_limits", &verification.checks.size_limits),
        ("integrity", &verification.checks.integrity),
        (
            "no_secrets_in_site",
            &verification.checks.no_secrets_in_site,
        ),
        ("share_profile", &verification.checks.share_profile),
    ]
    .into_iter()
    .filter(|(_, check)| !check.passed)
    .map(|(name, check)| match check.details.as_deref() {
        Some(details) => format!("{name}: {details}"),
        None => name.to_string(),
    })
    .collect::<Vec<_>>()
    .join("; ")
}

/// Require every full-bundle verification check to pass.
///
/// This is the fail-closed gate for completed local/config exports. It returns
/// the detailed verification result only when the bundle is safe to report as
/// successfully built or ready for manual deployment.
pub fn ensure_valid_bundle(path: &Path, verbose: bool) -> Result<VerifyResult> {
    let site_dir = super::resolve_site_dir(path)?;
    let verification = verify_bundle(&site_dir, verbose)?;
    if verification.status != "valid" {
        bail!(
            "Pages bundle at {} failed full verification: {}",
            site_dir.display(),
            failed_check_details(&verification)
        );
    }
    Ok(verification)
}

/// Run a deployment action only after the exact site path it receives passes
/// every Pages bundle verification check.
///
/// Keeping path resolution, verification, and action dispatch in one helper
/// prevents callers from validating one directory and accidentally deploying a
/// different one. The action is never invoked for an invalid bundle.
pub fn with_verified_bundle_for_deployment<T>(
    path: &Path,
    verbose: bool,
    action: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let site_dir = super::resolve_site_dir(path)?;
    let verification = verify_bundle(&site_dir, verbose)?;
    if verification.status != "valid" {
        bail!(
            "Refusing to deploy invalid Pages bundle at {}: {}",
            site_dir.display(),
            failed_check_details(&verification)
        );
    }

    action(&site_dir)
}

/// Check that all required files exist
fn check_required_files(site_dir: &Path) -> CheckResult {
    let mut missing = Vec::new();
    let mut invalid = Vec::new();

    for file in REQUIRED_FILES {
        let path = site_dir.join(file);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_file() {
                    continue;
                }
                invalid.push(format!("{file} (must be a regular file)"));
            }
            Err(_) => missing.push(*file),
        }
    }

    // Also check payload/ directory exists
    if !site_dir.join("payload").is_dir() {
        missing.push("payload/");
    }

    if let Err(error) = validate_pinned_vendor_assets(site_dir) {
        invalid.push(format!("vendor runtime ({error:#})"));
    }

    if missing.is_empty() && invalid.is_empty() {
        CheckResult::pass()
    } else {
        let mut parts = Vec::new();
        if !missing.is_empty() {
            parts.push(format!("Missing files: {}", missing.join(", ")));
        }
        if !invalid.is_empty() {
            parts.push(format!("Invalid required files: {}", invalid.join(", ")));
        }
        CheckResult::fail(parts.join("; "))
    }
}

/// Check config.json schema validity
fn check_config_schema(site_dir: &Path) -> CheckResult {
    let config_path = site_dir.join("config.json");

    let content = match fs::read_to_string(&config_path).context("Failed to read config.json") {
        Ok(content) => content,
        Err(e) => return CheckResult::fail(format!("Failed to read config.json: {}", e)),
    };

    let config_json: Value =
        match serde_json::from_str(&content).context("Failed to parse JSON syntax") {
            Ok(json) => json,
            Err(e) => return CheckResult::fail(format!("Failed to parse config.json: {}", e)),
        };

    let unknown_field_errors = find_unknown_config_fields(&config_json);
    if !unknown_field_errors.is_empty() {
        return CheckResult::fail(unknown_field_errors.join("; "));
    }

    let config: ArchiveConfig = match serde_json::from_value(config_json) {
        Ok(c) => c,
        Err(e) => return CheckResult::fail(format!("Failed to parse config.json: {}", e)),
    };

    let errors = match &config {
        ArchiveConfig::Encrypted(enc) => validate_encrypted_config(enc),
        ArchiveConfig::Unencrypted(unenc) => validate_unencrypted_config(unenc),
    };

    if errors.is_empty() {
        CheckResult::pass()
    } else {
        CheckResult::fail(errors.join("; "))
    }
}

fn find_unknown_config_fields(value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root) = value.as_object() else {
        return errors;
    };

    if root.contains_key("encrypted") {
        collect_unknown_fields(root, UNENCRYPTED_CONFIG_KEYS, "", &mut errors);
        if let Some(payload) = root.get("payload").and_then(Value::as_object) {
            collect_unknown_fields(payload, UNENCRYPTED_PAYLOAD_KEYS, "payload", &mut errors);
        }
    } else {
        collect_unknown_fields(root, ENCRYPTED_CONFIG_KEYS, "", &mut errors);
        if let Some(payload) = root.get("payload").and_then(Value::as_object) {
            collect_unknown_fields(payload, ENCRYPTED_PAYLOAD_KEYS, "payload", &mut errors);
        }
        if let Some(params) = root.get("kdf_defaults").and_then(Value::as_object) {
            collect_unknown_fields(params, ARGON2_PARAM_KEYS, "kdf_defaults", &mut errors);
        }
        if let Some(slots) = root.get("key_slots").and_then(Value::as_array) {
            for (idx, slot) in slots.iter().enumerate() {
                if let Some(slot_obj) = slot.as_object() {
                    let slot_path = format!("key_slots[{idx}]");
                    collect_unknown_fields(slot_obj, KEY_SLOT_KEYS, &slot_path, &mut errors);
                    if let Some(params) = slot_obj.get("argon2_params").and_then(Value::as_object) {
                        collect_unknown_fields(
                            params,
                            ARGON2_PARAM_KEYS,
                            &format!("{slot_path}.argon2_params"),
                            &mut errors,
                        );
                    }
                }
            }
        }
    }

    errors
}

fn collect_unknown_fields(
    object: &Map<String, Value>,
    allowed_keys: &[&str],
    current_path: &str,
    errors: &mut Vec<String>,
) {
    for key in object.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            let path = if current_path.is_empty() {
                key.clone()
            } else {
                format!("{current_path}.{key}")
            };
            errors.push(format!("config.json contains unknown field: {path}"));
        }
    }
}

fn validate_encrypted_config(config: &EncryptionConfig) -> Vec<String> {
    let mut errors = Vec::new();

    if let Err(error) = validate_supported_payload_format(config) {
        // Unit-test fixtures pin the production Argon2 parameters, while the
        // encryption module deliberately compiles much cheaper parameters under
        // cfg(test). Ignore only that exact build-mode mismatch; all production
        // verification and every other shared-format failure remain fail-closed.
        #[cfg(test)]
        let expected_fixture_parameter_mismatch = config.kdf_defaults.memory_kb == 65_536
            && config.kdf_defaults.iterations == 3
            && config.kdf_defaults.parallelism == 4
            && matches!(
                error.downcast_ref::<DecryptError>(),
                Some(DecryptError::UnsupportedMetadata(field)) if field == "kdf_defaults"
            );
        #[cfg(not(test))]
        let expected_fixture_parameter_mismatch = false;

        if !expected_fixture_parameter_mismatch {
            errors.push(format!(
                "encrypted config is not supported by this build: {error:#}"
            ));
        }
    }

    if config.version != SCHEMA_VERSION {
        errors.push(format!(
            "version must be {}; got {}. The current encrypted pages format supports only schema version {}.",
            SCHEMA_VERSION, config.version, SCHEMA_VERSION
        ));
    }

    // Validate export_id (base64, 16 bytes)
    match BASE64_STANDARD.decode(&config.export_id) {
        Ok(bytes) if bytes.len() == 16 => {}
        Ok(bytes) => errors.push(format!("export_id should be 16 bytes, got {}", bytes.len())),
        Err(e) => errors.push(format!("export_id is not valid base64: {}", e)),
    }

    // Validate base_nonce (base64, 12 bytes)
    match BASE64_STANDARD.decode(&config.base_nonce) {
        Ok(bytes) if bytes.len() == 12 => {}
        Ok(bytes) => errors.push(format!(
            "base_nonce should be 12 bytes, got {}",
            bytes.len()
        )),
        Err(e) => errors.push(format!("base_nonce is not valid base64: {}", e)),
    }

    // Validate compression. The current encrypted archive format always emits
    // deflate chunks, and the Rust decryptor always inflates chunks as deflate.
    if config.compression != "deflate" {
        errors.push(format!(
            "compression must be 'deflate'; got '{}'. The current encrypted pages format supports only deflate.",
            config.compression
        ));
    }

    // Validate chunk_size
    if config.payload.chunk_size == 0 {
        errors.push("chunk_size cannot be zero".to_string());
    }
    if config.payload.chunk_size > MAX_CONFIG_CHUNK_SIZE {
        errors.push(format!(
            "chunk_size {} exceeds maximum {}",
            config.payload.chunk_size, MAX_CONFIG_CHUNK_SIZE
        ));
    }

    // Empty encrypted exports are valid: a zero-byte input produces an empty
    // file list and the decryptors concatenate zero chunks into an empty DB
    // byte buffer.

    // Validate files list matches chunk_count
    if config.payload.files.len() != config.payload.chunk_count {
        errors.push(format!(
            "files list length ({}) doesn't match chunk_count ({})",
            config.payload.files.len(),
            config.payload.chunk_count
        ));
    }
    if config.payload.chunk_count > u32::MAX as usize {
        errors.push(format!(
            "chunk_count {} exceeds the u32 nonce counter space",
            config.payload.chunk_count
        ));
    }
    if config.payload.chunk_count > MAX_BROWSER_ARCHIVE_CHUNKS {
        errors.push(format!(
            "chunk_count {} exceeds browser runtime limit {}",
            config.payload.chunk_count, MAX_BROWSER_ARCHIVE_CHUNKS
        ));
    }
    if config.payload.total_plaintext_size > MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE {
        errors.push(format!(
            "total_plaintext_size {} exceeds browser runtime limit {}",
            config.payload.total_plaintext_size, MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE
        ));
    }
    if config.payload.total_compressed_size > MAX_BROWSER_ARCHIVE_CIPHERTEXT_SIZE {
        errors.push(format!(
            "total_compressed_size {} exceeds browser runtime limit {}",
            config.payload.total_compressed_size, MAX_BROWSER_ARCHIVE_CIPHERTEXT_SIZE
        ));
    }

    // Validate payload file paths (relative, under payload/, no parent traversal)
    for (i, file) in config.payload.files.iter().enumerate() {
        let path = Path::new(file);
        if path.is_absolute() {
            errors.push(format!("payload.files[{}] must be relative", i));
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            errors.push(format!("payload.files[{}] must not contain '..'", i));
        }
        if !path.starts_with("payload") {
            errors.push(format!("payload.files[{}] must reside under payload/", i));
        }
    }

    // Validate key_slots
    if config.key_slots.is_empty() {
        errors.push("key_slots cannot be empty".to_string());
    }

    for (name, value) in [
        ("memory_kb", config.kdf_defaults.memory_kb),
        ("iterations", config.kdf_defaults.iterations),
        ("parallelism", config.kdf_defaults.parallelism),
    ] {
        if value == 0 {
            errors.push(format!("kdf_defaults.{name} must be greater than zero"));
        }
    }

    let mut slot_ids = HashSet::new();
    for (i, slot) in config.key_slots.iter().enumerate() {
        if !slot_ids.insert(slot.id) {
            errors.push(format!("key_slot[{i}].id duplicates slot id {}", slot.id));
        }

        let expected_kdf = match slot.slot_type {
            SlotType::Password => KdfAlgorithm::Argon2id,
            SlotType::Recovery => KdfAlgorithm::HkdfSha256,
        };
        if slot.kdf != expected_kdf {
            errors.push(format!(
                "key_slot[{i}].kdf does not match its {:?} slot type",
                slot.slot_type
            ));
        }

        match slot.slot_type {
            SlotType::Password => match slot.argon2_params.as_ref() {
                Some(params) if params == &config.kdf_defaults => {}
                Some(_) => errors.push(format!(
                    "key_slot[{i}].argon2_params must match kdf_defaults"
                )),
                None => errors.push(format!(
                    "key_slot[{i}] password slot is missing argon2_params"
                )),
            },
            SlotType::Recovery if slot.argon2_params.is_some() => errors.push(format!(
                "key_slot[{i}] recovery slot must not contain argon2_params"
            )),
            SlotType::Recovery => {}
        }

        match BASE64_STANDARD.decode(&slot.salt) {
            Ok(bytes) if bytes.is_empty() => {
                errors.push(format!("key_slot[{i}].salt must not be empty"));
            }
            Ok(_) => {}
            Err(_) => errors.push(format!("key_slot[{i}].salt is not valid base64")),
        }

        match BASE64_STANDARD.decode(&slot.wrapped_dek) {
            Ok(bytes) if bytes.len() == 48 => {}
            Ok(bytes) => errors.push(format!(
                "key_slot[{i}].wrapped_dek should be 48 bytes, got {}",
                bytes.len()
            )),
            Err(_) => errors.push(format!("key_slot[{i}].wrapped_dek is not valid base64")),
        }

        match BASE64_STANDARD.decode(&slot.nonce) {
            Ok(bytes) if bytes.len() == 12 => {}
            Ok(bytes) => errors.push(format!(
                "key_slot[{i}].nonce should be 12 bytes, got {}",
                bytes.len()
            )),
            Err(_) => errors.push(format!("key_slot[{i}].nonce is not valid base64")),
        }
    }

    errors
}

fn validate_unencrypted_config(config: &UnencryptedConfig) -> Vec<String> {
    let mut errors = Vec::new();

    if config.encrypted {
        errors.push("unencrypted config must set encrypted=false".to_string());
    }

    if config.version.trim().is_empty() {
        errors.push("version cannot be empty".to_string());
    }

    if config.payload.path.trim().is_empty() {
        errors.push("payload.path cannot be empty".to_string());
    } else {
        let path = Path::new(&config.payload.path);
        validate_payload_path(&mut errors, "payload.path", path);
        validate_browser_payload_url_path(&mut errors, "payload.path", &config.payload.path);
    }

    let valid_formats = ["sqlite"];
    if !valid_formats.contains(&config.payload.format.as_str()) {
        errors.push(format!(
            "payload.format should be one of {:?}, got '{}'",
            valid_formats, config.payload.format
        ));
    }

    match config.payload.size_bytes {
        None => errors.push("payload.size_bytes is required for bounded browser loading".to_string()),
        Some(0) => errors.push("payload.size_bytes must be greater than zero".to_string()),
        Some(size) if size > MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE => errors.push(format!(
            "payload.size_bytes {size} exceeds browser runtime limit {MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE}"
        )),
        Some(_) => {}
    }

    errors
}

fn validate_payload_path(errors: &mut Vec<String>, label: &str, path: &Path) -> bool {
    let mut ok = true;
    if path.is_absolute() {
        errors.push(format!("{label} must be relative"));
        ok = false;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        errors.push(format!("{label} must not contain '..'"));
        ok = false;
    }
    if !path.starts_with("payload") {
        errors.push(format!("{label} must reside under payload/"));
        ok = false;
    }
    ok
}

/// Mirror the browser's URL-path checks for an unencrypted payload.
///
/// `Path` validation alone is insufficient here: filesystems normalize empty
/// and `.` components, while URL fetches interpret percent escapes and reserve
/// query/fragment delimiters. A bundle must not verify successfully when the
/// shipped browser loader will reject it or request a different resource.
fn validate_browser_payload_url_path(errors: &mut Vec<String>, label: &str, raw_path: &str) {
    if raw_path.contains(['?', '#', '\\', '%']) {
        errors.push(format!(
            "{label} contains URL query, fragment, backslash, or percent-escape characters"
        ));
    }

    let segments = raw_path.split('/').collect::<Vec<_>>();
    if segments.len() < 2 {
        errors.push(format!("{label} must reference a file under payload/"));
    }

    for segment in segments {
        if segment.is_empty() || segment == "." || segment == ".." {
            errors.push(format!(
                "{label} contains an empty or traversal URL segment"
            ));
        }
    }
}

/// Check payload manifest validity
fn check_payload_manifest(site_dir: &Path) -> CheckResult {
    let config_path = site_dir.join("config.json");
    let payload_dir = site_dir.join("payload");

    if !payload_dir.exists() {
        return CheckResult::fail("payload/ directory not found");
    }

    // Parse config for expected payload
    let config: ArchiveConfig = match File::open(&config_path)
        .and_then(|f| Ok(serde_json::from_reader(BufReader::new(f))?))
    {
        Ok(c) => c,
        Err(_) => return CheckResult::fail("Could not parse config.json"),
    };

    let mut errors = Vec::new();

    match &config {
        ArchiveConfig::Encrypted(enc) => {
            // Check each expected chunk file exists
            for (i, expected_file) in enc.payload.files.iter().enumerate() {
                // Security: Verify filename follows expected pattern first (defense-in-depth)
                // This also implicitly prevents path traversal since valid patterns are "payload/chunk-NNNNN.bin"
                let expected_name = format!("payload/chunk-{:05}.bin", i);
                if *expected_file != expected_name {
                    errors.push(format!(
                        "Chunk {} has unexpected name: {} (expected {})",
                        i, expected_file, expected_name
                    ));
                    // Skip existence check for malformed paths to prevent path traversal
                    continue;
                }

                let chunk_path = site_dir.join(expected_file);
                match fs::symlink_metadata(&chunk_path) {
                    Ok(meta) => {
                        let file_type = meta.file_type();
                        if file_type.is_symlink() {
                            errors.push(format!("{expected_file} must not be a symlink"));
                        } else if !file_type.is_file() {
                            errors.push(format!("{expected_file} must be a regular file"));
                        }
                    }
                    Err(_) => errors.push(format!("Missing chunk file: {}", expected_file)),
                }
            }

            // Inventory chunk files to detect malformed names and out-of-range indices.
            match fs::read_dir(&payload_dir) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(err) => {
                                errors
                                    .push(format!("Failed to read payload directory entry: {err}"));
                                continue;
                            }
                        };
                        let name = entry.file_name();
                        let name_str = name.to_string_lossy();
                        if !name_str.starts_with("chunk-") || !name_str.ends_with(".bin") {
                            continue;
                        }

                        let Some(num_str) = name_str
                            .strip_prefix("chunk-")
                            .and_then(|s| s.strip_suffix(".bin"))
                        else {
                            errors.push(format!("Malformed chunk filename: {name_str}"));
                            continue;
                        };

                        if num_str.len() < 5 || !num_str.chars().all(|c| c.is_ascii_digit()) {
                            errors.push(format!("Malformed chunk filename: {name_str}"));
                            continue;
                        }

                        let idx = match num_str.parse::<usize>() {
                            Ok(idx) => idx,
                            Err(_) => {
                                errors.push(format!("Malformed chunk filename: {name_str}"));
                                continue;
                            }
                        };

                        if idx >= enc.payload.files.len() {
                            errors.push(format!("Unexpected chunk file index: chunk-{idx:05}.bin"));
                        }
                    }
                }
                Err(err) => errors.push(format!("Failed to read payload/ directory: {err}")),
            }
        }
        ArchiveConfig::Unencrypted(unenc) => {
            let rel_path = Path::new(&unenc.payload.path);
            if validate_payload_path(&mut errors, "payload.path", rel_path) {
                let payload_path = site_dir.join(rel_path);
                match fs::symlink_metadata(&payload_path) {
                    Ok(meta) => {
                        let file_type = meta.file_type();
                        if file_type.is_symlink() {
                            errors.push(format!("{} must not be a symlink", unenc.payload.path));
                        } else if !file_type.is_file() {
                            errors.push(format!("{} must be a regular file", unenc.payload.path));
                        } else if let Some(expected) = unenc.payload.size_bytes
                            && expected != meta.len()
                        {
                            errors.push(format!(
                                "{} size does not match payload.size_bytes (actual {}, declared {})",
                                unenc.payload.path,
                                meta.len(),
                                expected
                            ));
                        }
                    }
                    Err(_) => errors.push(format!("Missing payload file: {}", unenc.payload.path)),
                }
            }
        }
    }

    if errors.is_empty() {
        CheckResult::pass()
    } else {
        CheckResult::fail(errors.join("; "))
    }
}

/// Check size limits for chunk files
fn check_size_limits(site_dir: &Path) -> CheckResult {
    let mut errors = Vec::new();

    let config_path = site_dir.join("config.json");
    let config: ArchiveConfig = match File::open(&config_path)
        .context("Failed to open config.json")
        .and_then(|f| serde_json::from_reader(BufReader::new(f)).context("Failed to parse JSON"))
    {
        Ok(c) => c,
        Err(e) => {
            return CheckResult::fail(format!("Failed to parse config.json: {}", e));
        }
    };

    match &config {
        ArchiveConfig::Encrypted(_) => {
            let payload_dir = site_dir.join("payload");
            if !payload_dir.is_dir() {
                errors.push("payload/ directory not found for size check".to_string());
            } else {
                match fs::read_dir(&payload_dir) {
                    Ok(entries) => {
                        for entry in entries {
                            let entry = match entry {
                                Ok(entry) => entry,
                                Err(err) => {
                                    errors.push(format!(
                                        "Failed to read payload directory entry: {err}"
                                    ));
                                    continue;
                                }
                            };
                            let path = entry.path();
                            if path.extension().map(|e| e == "bin").unwrap_or(false) {
                                match fs::symlink_metadata(&path) {
                                    Ok(meta) => {
                                        let file_type = meta.file_type();
                                        if file_type.is_symlink() {
                                            errors.push(format!(
                                                "{} must not be a symlink",
                                                path.file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                            ));
                                            continue;
                                        }
                                        if !file_type.is_file() {
                                            errors.push(format!(
                                                "{} must be a regular file",
                                                path.file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                            ));
                                            continue;
                                        }
                                        if meta.len() > MAX_CHUNK_SIZE {
                                            errors.push(format!(
                                                "{} exceeds 100MB limit ({} bytes)",
                                                path.file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy(),
                                                meta.len()
                                            ));
                                        }
                                    }
                                    Err(err) => errors.push(format!(
                                        "failed to stat {}: {}",
                                        path.file_name().unwrap_or_default().to_string_lossy(),
                                        err
                                    )),
                                }
                            }
                        }
                    }
                    Err(err) => errors.push(format!("Failed to read payload/ directory: {err}")),
                }
            }
        }
        ArchiveConfig::Unencrypted(unenc) => {
            let payload_path = Path::new(&unenc.payload.path);
            if validate_payload_path(&mut errors, "payload.path", payload_path) {
                let payload_path = site_dir.join(payload_path);
                if !payload_path.exists() {
                    errors.push(format!(
                        "payload file not found for size check: {}",
                        unenc.payload.path
                    ));
                } else {
                    match fs::symlink_metadata(&payload_path) {
                        Ok(meta) => {
                            let file_type = meta.file_type();
                            if file_type.is_symlink() {
                                errors
                                    .push(format!("{} must not be a symlink", unenc.payload.path));
                            } else if !file_type.is_file() {
                                errors
                                    .push(format!("{} must be a regular file", unenc.payload.path));
                            } else if meta.len() > MAX_CHUNK_SIZE {
                                errors.push(format!(
                                    "{} exceeds 100MB limit ({} bytes)",
                                    unenc.payload.path,
                                    meta.len()
                                ));
                            }
                        }
                        Err(err) => errors.push(format!(
                            "failed to stat payload file {}: {}",
                            unenc.payload.path, err
                        )),
                    }
                }
            }
        }
    }

    if errors.is_empty() {
        CheckResult::pass()
    } else {
        CheckResult::fail(errors.join("; "))
    }
}

/// Check integrity.json hashes match file contents
fn check_integrity(site_dir: &Path, verbose: bool) -> CheckResult {
    let integrity_path = site_dir.join("integrity.json");

    let manifest: IntegrityManifest = match File::open(&integrity_path)
        .context("Failed to open integrity.json")
        .and_then(|f| serde_json::from_reader(BufReader::new(f)).context("Failed to parse JSON"))
    {
        Ok(m) => m,
        Err(e) => return CheckResult::fail(format!("Failed to parse integrity.json: {}", e)),
    };

    if manifest.version != INTEGRITY_MANIFEST_VERSION {
        return CheckResult::fail(format!(
            "Unsupported integrity manifest version {}; expected {}",
            manifest.version, INTEGRITY_MANIFEST_VERSION
        ));
    }

    let mut errors = Vec::new();
    let mut checked_files: HashSet<String> = HashSet::new();
    let canonical_site = match site_dir.canonicalize() {
        Ok(path) => path,
        Err(e) => {
            return CheckResult::fail(format!(
                "Failed to resolve site directory for integrity checks: {}",
                e
            ));
        }
    };

    // Verify each file in manifest
    for (rel_path, entry) in &manifest.files {
        checked_files.insert(rel_path.clone());

        if let Some(reason) = detect_encoded_path_violation(rel_path) {
            errors.push(format!(
                "integrity.json contains {reason} (security violation): {}",
                rel_path
            ));
            continue;
        }

        // Security: Validate path doesn't escape site_dir via traversal
        let path = Path::new(rel_path);
        if path.is_absolute() {
            errors.push(format!(
                "integrity.json contains absolute path (security violation): {}",
                rel_path
            ));
            continue;
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            errors.push(format!(
                "integrity.json contains path traversal (security violation): {}",
                rel_path
            ));
            continue;
        }

        let file_path = site_dir.join(rel_path);
        let metadata = match fs::symlink_metadata(&file_path) {
            Ok(meta) => meta,
            Err(_) => {
                errors.push(format!("File in manifest but missing: {}", rel_path));
                continue;
            }
        };

        let file_type = metadata.file_type();

        if !file_type.is_file() && !file_type.is_symlink() {
            errors.push(format!(
                "integrity.json references non-file entry (security violation): {}",
                rel_path
            ));
            continue;
        }

        // Resolve symlinks and ensure final target remains within site_dir.
        let canonical_file = match file_path.canonicalize() {
            Ok(path) => path,
            Err(_) => {
                errors.push(format!("File in manifest but missing: {}", rel_path));
                continue;
            }
        };
        if !canonical_file.starts_with(&canonical_site) {
            errors.push(format!(
                "integrity.json path escapes site directory (security violation): {}",
                rel_path
            ));
            continue;
        }

        // For symlinks, only permit links to regular files within site_dir.
        if file_type.is_symlink() {
            match fs::metadata(&file_path) {
                Ok(target_meta) if target_meta.file_type().is_file() => {}
                Ok(_) => {
                    errors.push(format!(
                        "integrity.json symlink target is not a regular file (security violation): {}",
                        rel_path
                    ));
                    continue;
                }
                Err(e) => {
                    errors.push(format!(
                        "Failed to resolve symlink target for {}: {}",
                        rel_path, e
                    ));
                    continue;
                }
            }
        }

        // Fast-fail on size mismatch before the expensive SHA256 hash.
        // Use the canonical path so symlinks resolve to the actual target size.
        if let Ok(actual_meta) = fs::metadata(&canonical_file)
            && actual_meta.len() != entry.size
        {
            errors.push(format!(
                "Size mismatch for {}: expected {}, got {}",
                rel_path,
                entry.size,
                actual_meta.len()
            ));
            continue;
        }

        // Compute hash
        let computed_hash = match compute_file_hash(&file_path) {
            Ok(h) => h,
            Err(e) => {
                errors.push(format!("Failed to hash {}: {}", rel_path, e));
                continue;
            }
        };

        if computed_hash != entry.sha256 {
            errors.push(format!(
                "Hash mismatch for {}: expected {}, got {}",
                rel_path, entry.sha256, computed_hash
            ));
        } else if verbose {
            println!("    ✓ {}", rel_path);
        }
    }

    // Check for extra files not in manifest
    let actual_files = match collect_all_files(site_dir) {
        Ok(files) => files,
        Err(e) => return CheckResult::fail(format!("Failed to enumerate files: {}", e)),
    };
    for file in actual_files {
        // Skip integrity.json itself
        if file == "integrity.json" {
            continue;
        }
        if !checked_files.contains(&file) {
            errors.push(format!("File not in manifest: {}", file));
        }
    }

    if errors.is_empty() {
        CheckResult::pass()
    } else {
        CheckResult::fail(errors.join("; "))
    }
}

#[derive(Debug)]
enum PercentDecodeError {
    InvalidEncoding,
    InvalidUtf8,
    NullByte,
}

impl fmt::Display for PercentDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEncoding => write!(f, "invalid percent-encoding"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 after percent-decoding"),
            Self::NullByte => write!(f, "null byte in decoded path"),
        }
    }
}

struct DecodeOutcome {
    decoded: String,
    changed: bool,
}

fn percent_decode_once(input: &str) -> Result<DecodeOutcome, PercentDecodeError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut changed = false;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(PercentDecodeError::InvalidEncoding);
            }
            let hi = bytes[i + 1];
            let lo = bytes[i + 2];
            let hex = [hi, lo];
            let hex_str =
                std::str::from_utf8(&hex).map_err(|_| PercentDecodeError::InvalidEncoding)?;
            let val =
                u8::from_str_radix(hex_str, 16).map_err(|_| PercentDecodeError::InvalidEncoding)?;
            out.push(val);
            i += 3;
            changed = true;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }

    if out.contains(&0) {
        return Err(PercentDecodeError::NullByte);
    }

    let decoded = String::from_utf8(out).map_err(|_| PercentDecodeError::InvalidUtf8)?;
    Ok(DecodeOutcome { decoded, changed })
}

fn contains_path_traversal_like(input: &str) -> bool {
    input.split(['/', '\\']).any(|segment| segment == "..")
}

fn is_absolute_like(input: &str) -> bool {
    let normalized = input.replace('\\', "/");
    if normalized.starts_with('/') || normalized.starts_with("//") {
        return true;
    }
    let bytes = normalized.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

/// Check for Unicode characters that are visual look-alikes for path-sensitive
/// ASCII characters (`.`, `/`, `\`). These could bypass text-based path checks
/// on filesystems that perform Unicode compatibility normalization (NFKC).
fn contains_unicode_path_attack(input: &str) -> bool {
    for ch in input.chars() {
        match ch {
            // Fullwidth look-alikes (NFKC maps to ASCII equivalents)
            '\u{FF0E}' // FULLWIDTH FULL STOP → .
            | '\u{FF0F}' // FULLWIDTH SOLIDUS → /
            | '\u{FF3C}' // FULLWIDTH REVERSE SOLIDUS → \
            // Small form variants
            | '\u{FE52}' // SMALL FULL STOP → .
            // Dot leaders / ellipsis components
            | '\u{2024}' // ONE DOT LEADER → .
            // Halfwidth forms
            | '\u{FF61}' // HALFWIDTH IDEOGRAPHIC FULL STOP
            // Combining characters that could modify path-sensitive chars
            | '\u{0338}' // COMBINING LONG SOLIDUS OVERLAY (could visually disguise)
            | '\u{0337}' // COMBINING SHORT SOLIDUS OVERLAY
            // Zero-width characters (invisible, could split tokens)
            | '\u{200D}' // ZERO WIDTH JOINER
            | '\u{200C}' // ZERO WIDTH NON-JOINER
            | '\u{200B}' // ZERO WIDTH SPACE
            | '\u{FEFF}' // BYTE ORDER MARK / ZERO WIDTH NO-BREAK SPACE
            // Right-to-left override (can visually reverse path display)
            | '\u{202E}' // RIGHT-TO-LEFT OVERRIDE
            | '\u{202D}' // LEFT-TO-RIGHT OVERRIDE
            | '\u{202C}' // POP DIRECTIONAL FORMATTING
            | '\u{202A}' // LEFT-TO-RIGHT EMBEDDING
            | '\u{202B}' // RIGHT-TO-LEFT EMBEDDING
            | '\u{2066}' // LEFT-TO-RIGHT ISOLATE
            | '\u{2067}' // RIGHT-TO-LEFT ISOLATE
            | '\u{2068}' // FIRST STRONG ISOLATE
            | '\u{2069}' // POP DIRECTIONAL ISOLATE
            // Confusable slash characters
            | '\u{2044}' // FRACTION SLASH (visually similar to /)
            | '\u{2215}' // DIVISION SLASH (visually similar to /)
            | '\u{29F8}' // BIG SOLIDUS
            | '\u{1735}' // PHILIPPINE SINGLE PUNCTUATION (looks like /)
            // Confusable dot characters
            | '\u{2E2E}' // REVERSED QUESTION MARK (can look like period in some fonts)
            | '\u{0701}' // SYRIAC SUPRALINEAR FULL STOP
            | '\u{0702}' // SYRIAC SUBLINEAR FULL STOP
            | '\u{A60E}' // VAI FULL STOP
            | '\u{10A50}' // KHAROSHTHI PUNCTUATION DOT
            => return true,
            _ => {}
        }
    }
    false
}

fn detect_encoded_path_violation(rel_path: &str) -> Option<String> {
    if contains_path_traversal_like(rel_path) {
        return Some("path traversal".to_string());
    }
    if is_absolute_like(rel_path) {
        return Some("absolute path".to_string());
    }
    if contains_unicode_path_attack(rel_path) {
        return Some("unicode normalization attack".to_string());
    }

    if !rel_path.contains('%') {
        return None;
    }

    let mut current = rel_path.to_string();
    for _ in 0..3 {
        let outcome = match percent_decode_once(&current) {
            Ok(o) => o,
            Err(e) => return Some(e.to_string()),
        };
        if !outcome.changed {
            break;
        }
        current = outcome.decoded;
        if contains_path_traversal_like(&current) {
            return Some("url-encoded path traversal".to_string());
        }
        if is_absolute_like(&current) {
            return Some("url-encoded absolute path".to_string());
        }
        if contains_unicode_path_attack(&current) {
            return Some("url-encoded unicode normalization attack".to_string());
        }
        if !current.contains('%') {
            break;
        }
    }

    None
}

/// Check for secret leakage in site/
fn check_no_secrets(site_dir: &Path) -> CheckResult {
    let mut errors = Vec::new();

    // Detect forbidden artifacts at every depth. ASCII-case-insensitive matching
    // prevents trivial case changes from bypassing this gate on case-sensitive
    // hosts while matching the behavior users see on common case-folding hosts.
    find_secrets_recursive(site_dir, site_dir, &mut errors);

    // Check config.json doesn't contain plaintext secrets.
    // Walk the parsed JSON tree instead of doing brittle raw substring checks so
    // formatting changes like `"secret" : "..."` or nested objects can't hide leakage.
    let config_path = site_dir.join("config.json");
    if config_path.exists()
        && let Ok(content) = fs::read_to_string(&config_path)
        && let Ok(config_json) = serde_json::from_str::<Value>(&content)
    {
        find_forbidden_config_keys(&config_json, "", &mut errors);
    }

    if errors.is_empty() {
        CheckResult::pass()
    } else {
        CheckResult::fail(errors.join("; "))
    }
}

fn matches_forbidden_name(name: &str, forbidden_names: &[&str]) -> bool {
    forbidden_names
        .iter()
        .any(|forbidden| name.eq_ignore_ascii_case(forbidden))
}

fn find_forbidden_config_keys(value: &Value, current_path: &str, findings: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = if current_path.is_empty() {
                    key.clone()
                } else {
                    format!("{current_path}.{key}")
                };
                if let Some((_, description)) = FORBIDDEN_CONFIG_KEYS
                    .iter()
                    .find(|(forbidden, _)| key.eq_ignore_ascii_case(forbidden))
                {
                    findings.push(format!(
                        "config.json contains forbidden field: {} at {}",
                        description, child_path
                    ));
                }
                find_forbidden_config_keys(child, &child_path, findings);
            }
        }
        Value::Array(items) => {
            for (idx, child) in items.iter().enumerate() {
                let child_path = if current_path.is_empty() {
                    format!("[{idx}]")
                } else {
                    format!("{current_path}[{idx}]")
                };
                find_forbidden_config_keys(child, &child_path, findings);
            }
        }
        _ => {}
    }
}

/// Recursively scan a directory tree for secret files and directories.
/// Finds entries whose name (not full path) matches SECRET_FILES or SECRET_DIRS
/// at any depth, catching secrets hidden in subdirectories.
fn find_secrets_recursive(base: &Path, current: &Path, findings: &mut Vec<String>) {
    let entries = match fs::read_dir(current) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let name = match entry.file_name().to_str() {
            Some(n) => n.to_string(),
            None => continue,
        };
        let is_secret_file = matches_forbidden_name(&name, SECRET_FILES);
        let is_secret_dir = matches_forbidden_name(&name, SECRET_DIRS);

        let rel_path = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        if is_secret_dir {
            if current == base {
                findings.push(format!("Secret directory found in site/: {rel_path}/"));
            } else {
                findings.push(format!(
                    "Secret directory found in site subdirectory: {rel_path}/"
                ));
            }
        } else if is_secret_file {
            if current == base {
                findings.push(format!("Secret file found in site/: {rel_path}"));
            } else {
                findings.push(format!(
                    "Secret file found in site subdirectory: {rel_path}"
                ));
            }
        }

        if file_type.is_dir() {
            // Only recurse into real directories. Symlinked directories are handled below
            // so a malicious or accidental loop cannot drag verification outside site/.
            find_secrets_recursive(base, &path, findings);
        }
    }
}

/// Compute SHA256 hash of a file
fn compute_file_hash(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];

    loop {
        let bytes_read = reader.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }

    // sha2 ≥ 0.11 dropped `LowerHex` on the digest output;
    // `hex::encode` produces the same lowercase-hex representation.
    Ok(hex::encode(hasher.finalize()))
}

/// Collect all files in a directory recursively
fn collect_all_files(dir: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_files_recursive(dir, dir, &mut files)?;
    Ok(files)
}

fn collect_files_recursive(base: &Path, current: &Path, files: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        let file_type = metadata.file_type();

        if file_type.is_symlink() {
            if let Ok(rel) = path.strip_prefix(base) {
                files.push(rel.to_string_lossy().replace('\\', "/"));
            }
            continue;
        }

        if file_type.is_dir() {
            collect_files_recursive(base, &path, files)?;
        } else if file_type.is_file()
            && let Ok(rel) = path.strip_prefix(base)
        {
            files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// Calculate total size of a directory
fn calculate_dir_size(dir: &Path) -> Result<u64> {
    let mut total = 0u64;

    fn calc_recursive(path: &Path, total: &mut u64) -> Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        let file_type = metadata.file_type();

        if file_type.is_symlink() {
            return Ok(());
        }

        if file_type.is_dir() {
            for entry in fs::read_dir(path)? {
                calc_recursive(&entry?.path(), total)?;
            }
        } else if file_type.is_file() {
            *total += metadata.len();
        }
        Ok(())
    }

    calc_recursive(dir, &mut total)?;
    Ok(total)
}

/// Print verification result in human-readable format
/// Text surfaces a Pages export redacts, as (label, table, column, holds JSON).
/// Both FTS tables are rescanned too: a value left in the search index is as
/// public as one left in the message it indexes.
const SHARE_PROFILE_SURFACES: &[(&str, &str, &str, bool)] = &[
    ("conversations.agent", "conversations", "agent", false),
    ("conversations.title", "conversations", "title", false),
    (
        "conversations.workspace",
        "conversations",
        "workspace",
        false,
    ),
    (
        "conversations.source_path",
        "conversations",
        "source_path",
        false,
    ),
    (
        "conversations.metadata_json",
        "conversations",
        "metadata_json",
        true,
    ),
    ("messages.role", "messages", "role", false),
    ("messages.model", "messages", "model", false),
    ("messages.content", "messages", "content", false),
    (
        "messages.attachment_refs",
        "messages",
        "attachment_refs",
        true,
    ),
    ("snippets.language", "snippets", "language", false),
    ("snippets.file_path", "snippets", "file_path", false),
    ("snippets.snippet_text", "snippets", "snippet_text", false),
    ("messages_fts.content", "messages_fts", "content", false),
    (
        "messages_code_fts.content",
        "messages_code_fts",
        "content",
        false,
    ),
];

/// Rescan a plaintext archive with the share profile it declares (2l1b0.60).
///
/// Fails when the archive declares a profile verification cannot check, or
/// when that profile's rules would still rewrite an exported value; the
/// residual is reported as counts per surface, never the values. Workspaces
/// are rescanned as plain text because project-name anonymization is a
/// mapping, not a pattern. The home-path and username rules use the verifying
/// account's home directory, so they catch the exporting account's paths when
/// the exporting account verifies, as every export does before it reports
/// success. What this check cannot read is a warning; the payload checks own
/// structural failures.
fn check_share_profile(
    site_dir: &Path,
    warnings: &mut Vec<String>,
) -> (CheckResult, ShareProfileEvidence) {
    let mut evidence = ShareProfileEvidence::default();
    let config = File::open(site_dir.join("config.json"))
        .map_err(anyhow::Error::from)
        .and_then(|file| {
            Ok(serde_json::from_reader::<_, ArchiveConfig>(
                BufReader::new(file),
            )?)
        });
    // An encrypted archive records its profile inside the payload.
    let Ok(ArchiveConfig::Unencrypted(config)) = config else {
        return (CheckResult::pass(), evidence);
    };
    let relative = Path::new(&config.payload.path);
    let payload = site_dir.join(relative);
    if !validate_payload_path(&mut Vec::new(), "payload.path", relative)
        || !fs::symlink_metadata(&payload).is_ok_and(|meta| meta.file_type().is_file())
    {
        return (CheckResult::pass(), evidence);
    }
    let conn = match super::open_existing_sqlite_db(&payload) {
        Ok(conn) => conn,
        Err(error) => {
            warnings.push(format!(
                "share profile not checked: the plaintext payload could not be opened ({error:#})"
            ));
            return (CheckResult::pass(), evidence);
        }
    };
    let declared = conn
        .query_row("SELECT value FROM export_meta WHERE key = 'share_profile'")
        .ok()
        .and_then(|row| row.get_typed::<String>(0).ok());
    let Some(declared) = declared else {
        warnings.push(
            "the plaintext archive records no share profile, so it was exported without \
             share-profile redaction of usernames, hostnames and home paths"
                .to_string(),
        );
        return (CheckResult::pass(), evidence);
    };
    evidence.declared = Some(declared.clone());
    let Some(profile) = [
        ShareProfile::Public,
        ShareProfile::Team,
        ShareProfile::Personal,
    ]
    .into_iter()
    .find(|profile| profile.label() == declared) else {
        return (
            CheckResult::fail(format!(
                "archive declares share profile '{declared}', which verification cannot check"
            )),
            evidence,
        );
    };
    let engine = RedactionEngine::new(profile.export_redaction_config());
    for &(label, table, column, json) in SHARE_PROFILE_SURFACES {
        let sql = format!("SELECT \"{column}\" FROM \"{table}\" WHERE \"{column}\" IS NOT NULL");
        let mut residual = 0_u64;
        let scanned = conn.query_with_params_for_each(&sql, &[], |row| {
            residual += residual_values(&engine, profile, &row.get_typed::<String>(0)?, json);
            Ok(())
        });
        if let Err(error) = scanned {
            return (
                CheckResult::fail(format!(
                    "could not rescan {label} for the '{declared}' share profile: {error}"
                )),
                evidence,
            );
        }
        if residual > 0 {
            evidence.residual.insert(label.to_string(), residual);
        }
    }
    evidence.rescanned = true;
    if evidence.residual.is_empty() {
        return (CheckResult::pass(), evidence);
    }
    let surfaces = evidence
        .residual
        .iter()
        .map(|(surface, count)| format!("{surface} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    (
        CheckResult::fail(format!(
            "values the '{declared}' share profile removes remain in {surfaces}"
        )),
        evidence,
    )
}

/// How many values in `text` the engine would still rewrite. JSON is rescanned
/// by key and string value, as the export redacted it; text that does not parse is
/// rescanned whole.
fn residual_values(engine: &RedactionEngine, profile: ShareProfile, text: &str, json: bool) -> u64 {
    if profile.omits_injections() && crate::export::is_skill_injection(text) {
        return 1;
    }
    fn walk(engine: &RedactionEngine, node: &Value) -> u64 {
        match node {
            Value::String(text) => u64::from(!engine.redact_text(text).changes.is_empty()),
            Value::Array(items) => items.iter().map(|item| walk(engine, item)).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| {
                    u64::from(!engine.redact_text(key).changes.is_empty()) + walk(engine, value)
                })
                .sum(),
            _ => 0,
        }
    }
    if json && let Ok(value) = serde_json::from_str::<Value>(text) {
        // A duplicate can hide values from the parsed map. Verification
        // cannot certify that surface even when the last member looks clean.
        if !matches!(
            crate::indexer::redact_secrets::json_has_duplicate_keys(text),
            Ok(false)
        ) {
            return 1;
        }
        if profile.omits_injections() && super::is_injected_json(&value) {
            return 1;
        }
        return walk(engine, &value);
    }
    u64::from(!engine.redact_text(text).changes.is_empty())
}

pub fn print_result(result: &VerifyResult, verbose: bool) {
    let status_icon = if result.status == "valid" {
        "✓"
    } else {
        "✗"
    };
    println!(
        "\n{} Bundle status: {}",
        status_icon,
        result.status.to_uppercase()
    );

    println!("\nChecks:");
    print_check("  Required files", &result.checks.required_files, verbose);
    print_check("  Config schema", &result.checks.config_schema, verbose);
    print_check(
        "  Payload manifest",
        &result.checks.payload_manifest,
        verbose,
    );
    print_check("  Size limits", &result.checks.size_limits, verbose);
    print_check("  Integrity", &result.checks.integrity, verbose);
    print_check("  No secrets", &result.checks.no_secrets_in_site, verbose);
    print_check("  Share profile", &result.checks.share_profile, verbose);
    if let Some(profile) = &result.share_profile.declared {
        let scope = if result.share_profile.rescanned {
            "rescanned"
        } else {
            "not rescanned"
        };
        println!("\nShare profile: {profile} ({scope})");
    }

    if !result.warnings.is_empty() {
        println!("\nWarnings:");
        for warning in &result.warnings {
            println!("  ⚠ {}", warning);
        }
    }

    println!(
        "\nTotal site size: {} bytes ({:.2} MB)",
        result.site_size_bytes,
        result.site_size_bytes as f64 / (1024.0 * 1024.0)
    );
}

fn print_check(name: &str, result: &CheckResult, verbose: bool) {
    let icon = if result.passed { "✓" } else { "✗" };
    print!("{}: {} ", name, icon);

    if result.passed {
        println!("OK");
    } else if let Some(details) = &result.details {
        if verbose {
            println!("FAILED");
            println!("      {}", details);
        } else {
            // Truncate long error messages (char-safe slicing)
            let display = if details.chars().count() > 60 {
                let truncated: String = details.chars().take(60).collect();
                format!("{truncated}...")
            } else {
                details.clone()
            };
            println!("FAILED: {}", display);
        }
    } else {
        println!("FAILED");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::bundle::{
        IntegrityEntry, generate_integrity_manifest, write_pinned_vendor_assets,
    };
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Path to the pages_verify fixtures directory
    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pages_verify")
    }

    /// Copy a fixture directory to the destination.
    /// `fixture_name` is the subdirectory under tests/fixtures/pages_verify/ (e.g., "valid", "unencrypted")
    fn copy_fixture(fixture_name: &str, dest: &Path) -> Result<()> {
        let src = fixtures_dir().join(fixture_name).join("site");
        let had_integrity_manifest = src.join("integrity.json").is_file();
        copy_dir_recursive(&src, dest)?;
        write_pinned_vendor_assets(dest)?;

        if had_integrity_manifest {
            let manifest = generate_integrity_manifest(dest)?;
            fs::write(
                dest.join("integrity.json"),
                serde_json::to_vec_pretty(&manifest)?,
            )?;
        }

        Ok(())
    }

    /// Recursively copy a directory and its contents
    fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
        if !dest.exists() {
            fs::create_dir_all(dest)?;
        }
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let dest_path = dest.join(entry.file_name());
            if file_type.is_dir() {
                copy_dir_recursive(&entry.path(), &dest_path)?;
            } else {
                fs::copy(entry.path(), &dest_path)?;
            }
        }
        Ok(())
    }

    fn assert_integrity_path_blocked(rel_path: &str) {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        let mut files = BTreeMap::new();
        files.insert(
            rel_path.to_string(),
            IntegrityEntry {
                sha256: "deadbeef".repeat(8),
                size: 100,
            },
        );
        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        let manifest_json = serde_json::to_string(&manifest).unwrap();
        fs::write(site_dir.join("integrity.json"), manifest_json).unwrap();

        let result = check_integrity(site_dir, false);
        assert!(!result.passed, "Path should be blocked: {rel_path}");
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("security violation"))
                .unwrap_or(false),
            "Should mention security violation"
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_collect_all_files_lists_symlink_without_recursing() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        fs::write(temp.path().join("root.txt"), "root").unwrap();
        fs::create_dir_all(outside.path().join("nested")).unwrap();
        fs::write(outside.path().join("nested/hidden.txt"), "hidden").unwrap();
        symlink(
            outside.path().join("nested"),
            temp.path().join("linked-dir"),
        )
        .unwrap();

        let files = collect_all_files(temp.path()).unwrap();
        assert!(files.contains(&"root.txt".to_string()));
        assert!(files.contains(&"linked-dir".to_string()));
        assert!(!files.iter().any(|f| f.starts_with("linked-dir/")));
    }

    #[test]
    #[cfg(unix)]
    fn test_calculate_dir_size_skips_symlink_targets() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        fs::write(temp.path().join("small.txt"), vec![0u8; 8]).unwrap();
        fs::write(outside.path().join("large.bin"), vec![0u8; 8192]).unwrap();
        symlink(
            outside.path().join("large.bin"),
            temp.path().join("linked.bin"),
        )
        .unwrap();

        let size = calculate_dir_size(temp.path()).unwrap();
        assert_eq!(size, 8);
    }

    #[test]
    #[cfg(unix)]
    fn test_integrity_rejects_symlink_manifest_entry_to_directory() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        fs::create_dir_all(site_dir.join("payload/real-dir")).unwrap();
        fs::write(site_dir.join("payload/real-dir/content.txt"), b"payload").unwrap();
        symlink(
            site_dir.join("payload/real-dir"),
            site_dir.join("payload/alias-dir"),
        )
        .unwrap();

        let mut files = BTreeMap::new();
        files.insert(
            "payload/alias-dir".to_string(),
            IntegrityEntry {
                // Hash/size are irrelevant here; verification should fail before hashing.
                sha256: "deadbeef".repeat(8),
                size: 0,
            },
        );
        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(site_dir, false);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("not a regular file"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_verify_minimal_valid_site() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy the valid fixture to temp directory
        copy_fixture("valid", &site_dir).unwrap();

        let result = verify_bundle(&site_dir, true).unwrap();

        // Debug: print which checks failed
        if !result.checks.required_files.passed {
            eprintln!(
                "FAILED: required_files - {:?}",
                result.checks.required_files.details
            );
        }
        if !result.checks.config_schema.passed {
            eprintln!(
                "FAILED: config_schema - {:?}",
                result.checks.config_schema.details
            );
        }
        if !result.checks.payload_manifest.passed {
            eprintln!(
                "FAILED: payload_manifest - {:?}",
                result.checks.payload_manifest.details
            );
        }
        if !result.checks.size_limits.passed {
            eprintln!(
                "FAILED: size_limits - {:?}",
                result.checks.size_limits.details
            );
        }
        if !result.checks.integrity.passed {
            eprintln!("FAILED: integrity - {:?}", result.checks.integrity.details);
        }
        if !result.checks.no_secrets_in_site.passed {
            eprintln!(
                "FAILED: no_secrets_in_site - {:?}",
                result.checks.no_secrets_in_site.details
            );
        }

        assert_eq!(result.status, "valid");
        assert!(result.checks.required_files.passed);
        assert!(result.checks.config_schema.passed);
    }

    #[test]
    fn verify_rejects_same_size_vendor_runtime_tampering() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir).unwrap();

        let runtime_path = site_dir.join("vendor/fflate.js");
        let mut runtime = fs::read(&runtime_path).unwrap();
        runtime[0] ^= 0x01;
        fs::write(runtime_path, runtime).unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert_eq!(result.status, "invalid");
        assert!(!result.checks.required_files.passed);
        assert!(
            result
                .checks
                .required_files
                .details
                .as_deref()
                .is_some_and(|details| {
                    details.contains("vendor/fflate.js") && details.contains("SHA-256")
                })
        );
        assert!(!result.checks.integrity.passed);
    }

    #[test]
    fn test_config_schema_allows_zero_chunk_encrypted_archive() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 0,
            "total_compressed_size": 0,
            "total_plaintext_size": 0,
            "files": []
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();

        let result = check_config_schema(&site_dir);
        assert!(
            result.passed,
            "zero-chunk encrypted config should match Rust/worker validators: {:?}",
            result.details
        );
    }

    #[test]
    fn test_config_schema_rejects_base64_wrapped_dek_with_wrong_length() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir).unwrap();
        let config_path = site_dir.join("config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        config["key_slots"][0]["wrapped_dek"] = Value::String("AA==".to_string());
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

        let result = check_config_schema(&site_dir);

        assert!(!result.passed, "a one-byte wrapped DEK must be rejected");
        assert!(
            result
                .details
                .as_deref()
                .is_some_and(|details| details.contains("wrapped_dek should be 48 bytes")),
            "wrong-length wrapped DEK should have an actionable error: {:?}",
            result.details
        );
    }

    #[test]
    fn test_config_schema_rejects_self_consistent_unsupported_argon_parameters() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir).unwrap();
        let config_path = site_dir.join("config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        config["kdf_defaults"]["memory_kb"] = Value::from(1);
        config["key_slots"][0]["argon2_params"]["memory_kb"] = Value::from(1);
        fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

        let result = check_config_schema(&site_dir);

        assert!(
            !result.passed,
            "self-consistent metadata unsupported by the decryptor must be rejected"
        );
        assert!(
            result.details.as_deref().is_some_and(|details| {
                details.contains("encrypted config is not supported by this build")
            }),
            "unsupported Argon2 parameters should name the compatibility failure: {:?}",
            result.details
        );
    }

    #[test]
    fn test_verify_unencrypted_site() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy the unencrypted fixture to temp directory
        copy_fixture("unencrypted", &site_dir).unwrap();

        let result = verify_bundle(&site_dir, true).unwrap();
        assert!(
            result.checks.config_schema.passed,
            "config schema: {:?}",
            result.checks.config_schema
        );
        assert!(
            result.checks.payload_manifest.passed,
            "payload manifest: {:?}",
            result.checks.payload_manifest
        );
        assert_eq!(result.status, "valid", "checks: {:?}", result.checks);
    }

    #[test]
    fn unencrypted_payload_requires_a_bounded_exact_declared_size() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("unencrypted", &site_dir).unwrap();
        let config_path = site_dir.join("config.json");
        let original: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();

        let mut missing = original.clone();
        missing["payload"]
            .as_object_mut()
            .unwrap()
            .remove("size_bytes");
        fs::write(&config_path, serde_json::to_vec_pretty(&missing).unwrap()).unwrap();
        let schema = check_config_schema(&site_dir);
        assert!(
            !schema.passed
                && schema
                    .details
                    .as_deref()
                    .is_some_and(|details| details.contains("size_bytes is required")),
            "missing size metadata must fail before the browser fetches the database: {:?}",
            schema.details
        );

        let mut oversized = original.clone();
        oversized["payload"]["size_bytes"] = Value::from(MAX_BROWSER_ARCHIVE_PLAINTEXT_SIZE + 1);
        fs::write(&config_path, serde_json::to_vec_pretty(&oversized).unwrap()).unwrap();
        let schema = check_config_schema(&site_dir);
        assert!(
            !schema.passed
                && schema
                    .details
                    .as_deref()
                    .is_some_and(|details| details.contains("browser runtime limit")),
            "oversized unencrypted databases must be rejected: {:?}",
            schema.details
        );

        let mut mismatched = original;
        mismatched["payload"]["size_bytes"] = Value::from(18);
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&mismatched).unwrap(),
        )
        .unwrap();
        let manifest = check_payload_manifest(&site_dir);
        assert!(
            !manifest.passed
                && manifest
                    .details
                    .as_deref()
                    .is_some_and(|details| details.contains("size does not match")),
            "payload bytes must exactly match their declaration: {:?}",
            manifest.details
        );
    }

    #[test]
    fn unencrypted_payload_path_must_match_browser_url_semantics() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("unencrypted", &site_dir).unwrap();
        let config_path = site_dir.join("config.json");
        let original: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();

        for invalid_path in [
            "payload//data.sqlite",
            "payload/./data.sqlite",
            "payload/%2e%2e/data.sqlite",
            "payload/subdir%2fdata.sqlite",
            "payload/subdir%5cdata.sqlite",
            "payload/data.sqlite?download=1",
            "payload/data.sqlite#fragment",
            "payload/%zz.sqlite",
            "payload/data%20copy.sqlite",
        ] {
            let mut config = original.clone();
            config["payload"]["path"] = Value::from(invalid_path);
            fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

            let schema = check_config_schema(&site_dir);
            assert!(
                !schema.passed,
                "browser-incompatible payload path must fail verification: {invalid_path}"
            );
        }

        let mut ordinary_filename = original;
        ordinary_filename["payload"]["path"] = Value::from("payload/data copy.sqlite");
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&ordinary_filename).unwrap(),
        )
        .unwrap();
        let schema = check_config_schema(&site_dir);
        assert!(
            schema.passed,
            "ordinary filename characters should remain valid: {:?}",
            schema.details
        );
    }

    #[test]
    fn verified_deployment_invokes_action_for_valid_exact_site() -> Result<()> {
        let temp = TempDir::new()?;
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir)?;
        let invoked = std::cell::Cell::new(false);

        let value = with_verified_bundle_for_deployment(temp.path(), false, |verified_site| {
            invoked.set(true);
            assert_eq!(verified_site, site_dir);
            Ok(17_u8)
        })?;

        assert!(invoked.get());
        assert_eq!(value, 17);
        Ok(())
    }

    #[test]
    fn invalid_bundle_never_reaches_deployment_action() -> Result<()> {
        let temp = TempDir::new()?;
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir)?;
        fs::write(
            site_dir.join("recovery-secret.txt"),
            b"must never be deployed",
        )?;
        let invoked = std::cell::Cell::new(false);

        let error = with_verified_bundle_for_deployment(&site_dir, false, |_| {
            invoked.set(true);
            Ok(())
        })
        .expect_err("a private recovery artifact must block deployment");

        assert!(!invoked.get(), "invalid bundle reached deployment action");
        let message = format!("{error:#}");
        assert!(message.contains("Refusing to deploy invalid Pages bundle"));
        assert!(message.contains("no_secrets_in_site"));
        Ok(())
    }

    #[test]
    fn completed_bundle_gate_rejects_post_build_private_artifact() -> Result<()> {
        let temp = TempDir::new()?;
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir)?;
        ensure_valid_bundle(&site_dir, false)?;

        fs::write(
            site_dir.join("recovery-secret.txt"),
            b"post-build private material",
        )?;
        let error = ensure_valid_bundle(&site_dir, false)
            .expect_err("post-build private artifacts must block success reporting");

        let message = format!("{error:#}");
        assert!(message.contains("failed full verification"));
        assert!(message.contains("no_secrets_in_site"));
        Ok(())
    }

    #[test]
    fn test_verify_missing_required_files() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy the missing_required_no_viewer fixture (missing viewer.js)
        copy_fixture("missing_required_no_viewer", &site_dir).unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert_eq!(result.status, "invalid");
        assert!(!result.checks.required_files.passed);
    }

    #[test]
    fn test_verify_rejects_required_file_replaced_by_directory() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        let viewer_backup = temp.path().join("viewer.js.backup");

        copy_fixture("valid", &site_dir).unwrap();
        fs::rename(site_dir.join("viewer.js"), &viewer_backup).unwrap();
        fs::create_dir(site_dir.join("viewer.js")).unwrap();

        let mut manifest: IntegrityManifest = serde_json::from_reader(BufReader::new(
            File::open(site_dir.join("integrity.json")).unwrap(),
        ))
        .unwrap();
        manifest.files.remove("viewer.js");
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert_eq!(result.status, "invalid");
        assert!(!result.checks.required_files.passed);
        assert!(
            result
                .checks
                .required_files
                .details
                .as_ref()
                .map(|details| details.contains("viewer.js (must be a regular file)"))
                .unwrap_or(false),
            "required file directories should be rejected: {:?}",
            result.checks.required_files.details
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_required_files_reject_symlinked_regular_file() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new()?;
        let site_dir = temp.path().join("site");
        let outside = TempDir::new()?;
        copy_fixture("valid", &site_dir)?;
        fs::rename(
            site_dir.join("viewer.js"),
            outside.path().join("viewer-original.js"),
        )?;
        fs::write(outside.path().join("viewer.js"), "outside viewer")?;
        symlink(outside.path().join("viewer.js"), site_dir.join("viewer.js"))?;

        let result = check_required_files(&site_dir);

        if result.passed {
            anyhow::bail!("symlinked required file was accepted");
        }
        match result.details.as_deref() {
            Some(details) if details.contains("viewer.js (must be a regular file)") => Ok(()),
            details => anyhow::bail!(
                "symlinked required files should be rejected; got details: {:?}",
                details
            ),
        }
    }

    #[test]
    fn test_verify_invalid_config() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy valid fixture then overwrite config with invalid one
        copy_fixture("valid", &site_dir).unwrap();

        // Write invalid config
        fs::write(
            site_dir.join("config.json"),
            r#"{"version": 2, "export_id": "invalid"}"#,
        )
        .unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert!(!result.checks.config_schema.passed);
    }

    #[test]
    fn test_verify_rejects_unsupported_encrypted_compression() {
        for compression in ["zstd", "none"] {
            let temp = TempDir::new().unwrap();
            let site_dir = temp.path().join("site");

            copy_fixture("valid", &site_dir).unwrap();
            let config_path = site_dir.join("config.json");
            let mut config: Value =
                serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
            config["compression"] = Value::String(compression.to_string());
            fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

            let result = check_config_schema(&site_dir);

            assert!(
                !result.passed,
                "{compression} should fail schema validation"
            );
            let details = result.details.unwrap_or_default();
            assert!(
                details.contains("supports only deflate") && details.contains(compression),
                "unexpected validation details for {compression}: {details}"
            );
        }
    }

    #[test]
    fn test_verify_rejects_unsupported_encrypted_schema_version() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        copy_fixture("valid", &site_dir).unwrap();
        let config_path = site_dir.join("config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        config["version"] = Value::from(1);
        fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

        let result = check_config_schema(&site_dir);

        assert!(!result.passed, "unsupported schema version should fail");
        let details = result.details.unwrap_or_default();
        assert!(
            details.contains("version must be 2") && details.contains("got 1"),
            "unexpected validation details: {details}"
        );
    }

    #[test]
    fn test_verify_rejects_unknown_config_fields() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        copy_fixture("valid", &site_dir).unwrap();
        fs::write(
            site_dir.join("config.json"),
            r#"{
                "encrypted": false,
                "version": "1.0",
                "payload": {
                    "path": "payload/data.sqlite",
                    "format": "sqlite"
                },
                "totally_unknown_field": 123
            }"#,
        )
        .unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert!(!result.checks.config_schema.passed);
        assert!(
            result
                .checks
                .config_schema
                .details
                .as_ref()
                .map(|details| details.contains("unknown field"))
                .unwrap_or(false),
            "unknown config fields should fail schema validation: {:?}",
            result.checks.config_schema.details
        );
    }

    #[test]
    fn test_verify_secret_leakage() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy the secret_leak fixture (contains recovery-secret.txt)
        copy_fixture("secret_leak", &site_dir).unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert!(!result.checks.no_secrets_in_site.passed);
    }

    #[test]
    fn deployment_refuses_legacy_public_source_analytics() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir).unwrap();
        fs::write(
            site_dir.join("analytics_status.json"),
            r#"{"coverage":{"total_messages":912345}}"#,
        )
        .unwrap();

        let error = with_verified_bundle_for_deployment(&site_dir, false, |_| -> Result<()> {
            panic!("source archive diagnostics reached deployment")
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("analytics_status.json"));
    }

    #[test]
    fn test_check_no_secrets_rejects_nested_mixed_case_private_artifacts() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(site_dir.join("nested/Private")).unwrap();
        fs::write(
            site_dir.join("nested/Master-Key.json"),
            "wrapped key metadata",
        )
        .unwrap();

        let result = check_no_secrets(&site_dir);

        assert!(!result.passed);
        let details = result.details.unwrap_or_default();
        assert!(
            details.contains("nested/Private/"),
            "mixed-case private directory bypassed the scan: {details}"
        );
        assert!(
            details.contains("nested/Master-Key.json"),
            "mixed-case secret filename bypassed the scan: {details}"
        );
    }

    #[test]
    fn test_check_no_secrets_flags_nested_config_secret_key_with_whitespace() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();
        fs::write(
            site_dir.join("config.json"),
            r#"{
                "encrypted": false,
                "version": "1.0",
                "payload": { "path": "payload/data.sqlite", "format": "sqlite" },
                "metadata": { "secret" : "leaked" }
            }"#,
        )
        .unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|details| {
                    details.contains(
                        "config.json contains forbidden field: secret field at metadata.secret",
                    )
                })
                .unwrap_or(false),
            "nested secret key with whitespace should be detected: {:?}",
            result.details
        );
    }

    #[test]
    fn test_check_no_secrets_flags_forbidden_config_key_inside_array() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();
        fs::write(
            site_dir.join("config.json"),
            r#"{
                "encrypted": false,
                "version": "1.0",
                "payload": { "path": "payload/data.sqlite", "format": "sqlite" },
                "metadata": [{ "private_key" : "leaked" }]
            }"#,
        )
        .unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|details| {
                    details.contains(
                        "config.json contains forbidden field: private_key field at metadata[0].private_key",
                    )
                })
                .unwrap_or(false),
            "forbidden key inside arrays should be detected: {:?}",
            result.details
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_check_no_secrets_does_not_follow_symlinked_directories() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&site_dir).unwrap();
        fs::create_dir_all(outside_dir.join("private")).unwrap();
        fs::write(outside_dir.join("private/recovery-secret.txt"), "secret").unwrap();
        symlink(&outside_dir, site_dir.join("linked-assets")).unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(
            result.passed,
            "symlink targets outside site/ should not be scanned as in-tree secrets: {:?}",
            result.details
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_check_no_secrets_flags_secret_named_symlink_without_recursing() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        let benign_dir = temp.path().join("benign");
        fs::create_dir_all(site_dir.join("nested")).unwrap();
        fs::create_dir_all(&benign_dir).unwrap();
        symlink(&benign_dir, site_dir.join("nested/private")).unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|details| {
                    details.contains("Secret directory found in site subdirectory: nested/private/")
                })
                .unwrap_or(false),
            "secret-named symlink should still be reported: {:?}",
            result.details
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_check_no_secrets_flags_top_level_secret_file_broken_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();
        symlink(
            temp.path().join("missing-recovery-secret"),
            site_dir.join("recovery-secret.txt"),
        )
        .unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|details| details.contains("Secret file found in site/: recovery-secret.txt"))
                .unwrap_or(false),
            "top-level dangling secret symlink should still be reported: {:?}",
            result.details
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_check_no_secrets_flags_top_level_secret_dir_broken_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();
        symlink(
            temp.path().join("missing-private"),
            site_dir.join("private"),
        )
        .unwrap();

        let result = check_no_secrets(&site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|details| details.contains("Secret directory found in site/: private/"))
                .unwrap_or(false),
            "top-level dangling private symlink should still be reported: {:?}",
            result.details
        );
    }

    #[test]
    fn test_verify_with_integrity() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy valid fixture
        copy_fixture("valid", &site_dir).unwrap();

        // Create integrity.json over EVERY file in the site: the integrity
        // check's coverage rule flags any uncovered file, and the prepared
        // site contains more than REQUIRED_FILES (payload chunks, the
        // materialized vendor/ assets, ...). Walking the tree keeps this
        // manifest builder honest as the bundle contract grows.
        let mut files = BTreeMap::new();
        for entry in walkdir::WalkDir::new(&site_dir) {
            let entry = entry.unwrap();
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&site_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "integrity.json" {
                continue;
            }
            let hash = compute_file_hash(entry.path()).unwrap();
            let size = fs::metadata(entry.path()).unwrap().len();
            files.insert(rel, IntegrityEntry { sha256: hash, size });
        }

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2024-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert!(
            result.checks.integrity.passed,
            "integrity check failed: {:?}",
            result.checks.integrity
        );
    }

    #[test]
    fn test_integrity_rejects_unknown_manifest_version() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");
        copy_fixture("valid", &site_dir).unwrap();
        let integrity_path = site_dir.join("integrity.json");
        let mut manifest: IntegrityManifest =
            serde_json::from_reader(BufReader::new(File::open(&integrity_path).unwrap())).unwrap();
        manifest.version = INTEGRITY_MANIFEST_VERSION + 1;
        fs::write(
            &integrity_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(&site_dir, false);

        assert!(!result.passed);
        assert!(
            result
                .details
                .as_deref()
                .is_some_and(|details| details.contains("Unsupported integrity manifest version")),
            "unknown integrity schema should fail explicitly: {:?}",
            result.details
        );
    }

    #[test]
    fn test_verify_integrity_mismatch() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path().join("site");

        // Copy valid fixture
        copy_fixture("valid", &site_dir).unwrap();

        // Create integrity.json with wrong hash
        let mut files = BTreeMap::new();
        files.insert(
            "index.html".to_string(),
            IntegrityEntry {
                sha256: "0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
                size: 10,
            },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2024-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let result = verify_bundle(&site_dir, false).unwrap();
        assert!(!result.checks.integrity.passed);
        let details = result.checks.integrity.details.as_ref().unwrap();
        assert!(
            details.contains("Size mismatch") || details.contains("Hash mismatch"),
            "expected size or hash mismatch, got: {details}"
        );
    }

    #[test]
    fn test_resolve_site_dir() {
        let temp = TempDir::new().unwrap();

        // Test with site/ subdirectory
        let site_dir = temp.path().join("site");
        fs::create_dir_all(&site_dir).unwrap();

        let resolved = crate::pages::resolve_site_dir(temp.path()).unwrap();
        assert!(resolved.ends_with("site"));

        // Test with direct path
        let resolved_direct = crate::pages::resolve_site_dir(&site_dir).unwrap();
        assert_eq!(resolved_direct, site_dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_resolve_site_dir_rejects_symlinked_site_directory() {
        use std::os::unix::fs::symlink;

        let bundle_root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_site = outside.path().join("site");
        fs::create_dir_all(&outside_site).unwrap();
        fs::write(outside_site.join("index.html"), "<html></html>").unwrap();
        symlink(&outside_site, bundle_root.path().join("site")).unwrap();

        let err = crate::pages::resolve_site_dir(bundle_root.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be a symlink"));

        let direct_err = crate::pages::resolve_site_dir(&bundle_root.path().join("site"))
            .unwrap_err()
            .to_string();
        assert!(direct_err.contains("must not be a symlink"));
    }

    #[test]
    fn test_chunk_size_limit() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        // Create config.json for encrypted archive (required by check_size_limits)
        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();

        // Create a small file (should pass)
        fs::write(payload_dir.join("chunk-00000.bin"), "small").unwrap();

        let result = check_size_limits(site_dir);
        assert!(result.passed);
    }

    #[test]
    fn test_payload_manifest_rejects_unexpected_high_chunk_index() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();

        fs::write(payload_dir.join("chunk-00000.bin"), "small").unwrap();
        fs::write(payload_dir.join("chunk-99999.bin"), "unexpected").unwrap();

        let result = check_payload_manifest(site_dir);
        assert!(!result.passed);
        let details = result.details.unwrap_or_default();
        assert!(details.contains("Unexpected chunk file index: chunk-99999.bin"));
    }

    #[test]
    fn test_payload_manifest_rejects_non_file_chunk_entry() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();
        fs::create_dir_all(payload_dir.join("chunk-00000.bin")).unwrap();

        let result = check_payload_manifest(site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("payload/chunk-00000.bin must be a regular file"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_payload_manifest_rejects_malformed_chunk_filename() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();
        fs::write(payload_dir.join("chunk-00000.bin"), "small").unwrap();
        fs::write(payload_dir.join("chunk-1.bin"), "malformed").unwrap();

        let result = check_payload_manifest(site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("Malformed chunk filename: chunk-1.bin"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_payload_manifest_treats_six_digit_chunk_name_as_unexpected_not_malformed() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();
        fs::write(payload_dir.join("chunk-00000.bin"), "small").unwrap();
        fs::write(payload_dir.join("chunk-100000.bin"), "unexpected").unwrap();

        let result = check_payload_manifest(site_dir);
        assert!(!result.passed);
        let details = result.details.unwrap_or_default();
        assert!(details.contains("Unexpected chunk file index: chunk-100000.bin"));
        assert!(!details.contains("Malformed chunk filename: chunk-100000.bin"));
    }

    #[test]
    fn test_unencrypted_payload_must_be_regular_file() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();
        fs::create_dir_all(payload_dir.join("data.sqlite")).unwrap();

        let config = r#"{
          "encrypted": false,
          "version": "1.0",
          "payload": {
            "path": "payload/data.sqlite",
            "format": "sqlite"
          }
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();

        let manifest_result = check_payload_manifest(site_dir);
        assert!(!manifest_result.passed);
        assert!(
            manifest_result
                .details
                .as_ref()
                .map(|d| d.contains("payload/data.sqlite must be a regular file"))
                .unwrap_or(false)
        );

        let size_result = check_size_limits(site_dir);
        assert!(!size_result.passed);
        assert!(
            size_result
                .details
                .as_ref()
                .map(|d| d.contains("payload/data.sqlite must be a regular file"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_size_limits_rejects_non_file_chunk_entry() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();
        fs::create_dir_all(payload_dir.join("chunk-00000.bin")).unwrap();

        let result = check_size_limits(site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("chunk-00000.bin must be a regular file"))
                .unwrap_or(false)
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_size_limits_rejects_symlinked_chunk() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let site_dir = temp.path();
        let payload_dir = site_dir.join("payload");
        fs::create_dir_all(&payload_dir).unwrap();

        let config = r#"{
          "version": 2,
          "export_id": "AAAAAAAAAAAAAAAAAAAAAA==",
          "base_nonce": "AAAAAAAAAAAAAAAA",
          "compression": "deflate",
          "kdf_defaults": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 },
          "payload": {
            "chunk_size": 1024,
            "chunk_count": 1,
            "total_compressed_size": 14,
            "total_plaintext_size": 100,
            "files": ["payload/chunk-00000.bin"]
          },
          "key_slots": [{
            "id": 0,
            "slot_type": "password",
            "kdf": "argon2id",
            "salt": "AAAAAAAAAAAAAAAAAAAAAA==",
            "wrapped_dek": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "nonce": "AAAAAAAAAAAAAAAA",
            "argon2_params": { "memory_kb": 65536, "iterations": 3, "parallelism": 4 }
          }]
        }"#;
        fs::write(site_dir.join("config.json"), config).unwrap();

        fs::write(outside.path().join("chunk-00000.bin"), "external").unwrap();
        symlink(
            outside.path().join("chunk-00000.bin"),
            payload_dir.join("chunk-00000.bin"),
        )
        .unwrap();

        let result = check_size_limits(site_dir);
        assert!(!result.passed);
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("must not be a symlink"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_integrity_path_traversal_blocked() {
        use std::collections::BTreeMap;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        // Create integrity.json with path traversal attempt
        let mut files = BTreeMap::new();
        files.insert(
            "../../../etc/passwd".to_string(),
            crate::pages::bundle::IntegrityEntry {
                sha256: "deadbeef".repeat(8),
                size: 100,
            },
        );
        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        let manifest_json = serde_json::to_string(&manifest).unwrap();
        fs::write(site_dir.join("integrity.json"), manifest_json).unwrap();

        // Verify the check catches the path traversal
        let result = check_integrity(site_dir, false);
        assert!(!result.passed, "Path traversal should be blocked");
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("security violation"))
                .unwrap_or(false),
            "Should mention security violation"
        );
    }

    #[test]
    fn test_integrity_absolute_path_blocked() {
        use std::collections::BTreeMap;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        // Create integrity.json with absolute path
        let mut files = BTreeMap::new();
        files.insert(
            "/etc/passwd".to_string(),
            crate::pages::bundle::IntegrityEntry {
                sha256: "deadbeef".repeat(8),
                size: 100,
            },
        );
        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        let manifest_json = serde_json::to_string(&manifest).unwrap();
        fs::write(site_dir.join("integrity.json"), manifest_json).unwrap();

        // Verify the check catches the absolute path
        let result = check_integrity(site_dir, false);
        assert!(!result.passed, "Absolute path should be blocked");
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("security violation"))
                .unwrap_or(false),
            "Should mention security violation"
        );
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_single() {
        assert_integrity_path_blocked("%2e%2e/%2e%2e/etc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_double() {
        assert_integrity_path_blocked("%252e%252e/%252e%252e/etc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_mixed() {
        assert_integrity_path_blocked("%2e./etc/passwd");
        assert_integrity_path_blocked(".%2e/etc/passwd");
        assert_integrity_path_blocked("..%2fetc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_uppercase() {
        assert_integrity_path_blocked("%2E%2E/%2Fetc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_overlong_utf8() {
        assert_integrity_path_blocked("%c0%ae%c0%ae/%c0%ae%c0%ae/etc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_null_byte() {
        assert_integrity_path_blocked("valid%00/../etc/passwd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_backslash() {
        assert_integrity_path_blocked("..\\..\\etc\\passwd");
        assert_integrity_path_blocked("..%5c..%5cetc%5cpasswd");
    }

    #[test]
    fn test_integrity_url_encoded_traversal_blocked_separator_confusion() {
        assert_integrity_path_blocked(r"..\/..\/etc\/passwd");
    }

    // --- Unicode normalization attack tests ---

    #[test]
    fn test_integrity_unicode_fullwidth_dots_blocked() {
        // U+FF0E FULLWIDTH FULL STOP looks like '.' but is a different codepoint.
        // Two fullwidth dots form a visual ".." that bypasses naive ASCII checks.
        assert_integrity_path_blocked("\u{FF0E}\u{FF0E}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_fullwidth_slash_blocked() {
        // U+FF0F FULLWIDTH SOLIDUS looks like '/' but is a different codepoint.
        assert_integrity_path_blocked("payload\u{FF0F}..\\..\\etc\\passwd");
    }

    #[test]
    fn test_integrity_unicode_fullwidth_backslash_blocked() {
        // U+FF3C FULLWIDTH REVERSE SOLIDUS looks like '\' but is a different codepoint.
        assert_integrity_path_blocked("payload\u{FF3C}..\\..\\etc\\passwd");
    }

    #[test]
    fn test_integrity_unicode_small_full_stop_blocked() {
        // U+FE52 SMALL FULL STOP - a compatibility variant of '.'
        assert_integrity_path_blocked("\u{FE52}\u{FE52}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_one_dot_leader_blocked() {
        // U+2024 ONE DOT LEADER - looks nearly identical to '.'
        assert_integrity_path_blocked("\u{2024}\u{2024}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_halfwidth_ideographic_full_stop_blocked() {
        // U+FF61 HALFWIDTH IDEOGRAPHIC FULL STOP
        assert_integrity_path_blocked("\u{FF61}\u{FF61}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_mixed_fullwidth_and_ascii_blocked() {
        // Mix fullwidth and ASCII dots — the fullwidth char alone should trigger
        assert_integrity_path_blocked(".\u{FF0E}/etc/passwd");
        assert_integrity_path_blocked("\u{FF0E}./etc/passwd");
    }

    #[test]
    fn test_integrity_percent_encoded_unicode_fullwidth_dot_blocked() {
        // Percent-encoded UTF-8 for U+FF0E (FULLWIDTH FULL STOP): 0xEF 0xBC 0x8E
        assert_integrity_path_blocked("%ef%bc%8e%ef%bc%8e/etc/passwd");
    }

    // --- Case sensitivity / Windows path tests ---

    #[test]
    fn test_integrity_windows_drive_letter_blocked() {
        assert_integrity_path_blocked("C:\\Windows\\System32\\config\\SAM");
    }

    #[test]
    fn test_integrity_windows_drive_letter_lowercase_blocked() {
        assert_integrity_path_blocked("c:\\windows\\system32");
    }

    #[test]
    fn test_integrity_windows_drive_letter_forward_slash_blocked() {
        assert_integrity_path_blocked("C:/Windows/System32");
    }

    #[test]
    fn test_integrity_windows_unc_path_blocked() {
        // UNC paths start with \\ — should be caught as absolute
        assert_integrity_path_blocked("\\\\server\\share\\file.txt");
    }

    // --- Symlink traversal tests ---

    #[test]
    #[cfg(unix)]
    fn test_integrity_symlink_traversal_blocked() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        // Create a target file outside the site directory
        let outside_dir = TempDir::new().unwrap();
        let secret_file = outside_dir.path().join("secret.txt");
        fs::write(&secret_file, "sensitive data").unwrap();

        // Create a symlink inside the site directory that points outside
        let link_path = site_dir.join("evil_link.txt");
        symlink(&secret_file, &link_path).unwrap();

        // Compute hash of the file the symlink points to
        let hash = compute_file_hash(&link_path).unwrap();
        let size = fs::metadata(&link_path).unwrap().len();

        let mut files = BTreeMap::new();
        files.insert(
            "evil_link.txt".to_string(),
            IntegrityEntry { sha256: hash, size },
        );
        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        // The canonicalize check should detect the symlink escapes site_dir
        let result = check_integrity(site_dir, false);
        assert!(
            !result.passed,
            "Symlink traversal outside site_dir should be blocked"
        );
        assert!(
            result
                .details
                .as_ref()
                .map(|d| d.contains("security violation"))
                .unwrap_or(false),
            "Should mention security violation for symlink escape"
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_integrity_symlink_within_site_dir_allowed() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        // Create a real file inside site_dir
        let real_file = site_dir.join("real.txt");
        fs::write(&real_file, "legitimate data").unwrap();

        // Create a symlink that points to a file inside site_dir
        let link_path = site_dir.join("link_to_real.txt");
        symlink(&real_file, &link_path).unwrap();

        let hash = compute_file_hash(&link_path).unwrap();
        let size = fs::metadata(&link_path).unwrap().len();

        let mut files = BTreeMap::new();
        files.insert(
            "link_to_real.txt".to_string(),
            IntegrityEntry { sha256: hash, size },
        );
        // Also include the real file and integrity.json in manifest
        let real_hash = compute_file_hash(&real_file).unwrap();
        let real_size = fs::metadata(&real_file).unwrap().len();
        files.insert(
            "real.txt".to_string(),
            IntegrityEntry {
                sha256: real_hash,
                size: real_size,
            },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        // Symlink within site_dir should be OK
        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Symlink within site_dir should be allowed: {:?}",
            result.details
        );
    }

    // --- False positive tests: legitimate paths should NOT be blocked ---

    #[test]
    fn test_integrity_legitimate_dotted_version_not_blocked() {
        // "v2.1.0" contains dots but they're version numbers, not traversal
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let target = site_dir.join("assets/v2.1.0/bundle.js");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "// bundle").unwrap();

        let hash = compute_file_hash(&target).unwrap();
        let size = fs::metadata(&target).unwrap().len();
        let mut files = BTreeMap::new();
        files.insert(
            "assets/v2.1.0/bundle.js".to_string(),
            IntegrityEntry { sha256: hash, size },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Dotted version path should not be blocked: {:?}",
            result.details
        );
    }

    #[test]
    fn test_integrity_legitimate_hidden_file_not_blocked() {
        // ".nojekyll" starts with a dot — should not be confused with traversal
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let target = site_dir.join(".nojekyll");
        fs::write(&target, "").unwrap();

        let hash = compute_file_hash(&target).unwrap();
        let size = fs::metadata(&target).unwrap().len();
        let mut files = BTreeMap::new();
        files.insert(
            ".nojekyll".to_string(),
            IntegrityEntry { sha256: hash, size },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Hidden file (.nojekyll) should not be blocked: {:?}",
            result.details
        );
    }

    #[test]
    fn test_integrity_legitimate_payload_subdir_not_blocked() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let target = site_dir.join("payload/data/sessions.db");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "sqlite").unwrap();

        let hash = compute_file_hash(&target).unwrap();
        let size = fs::metadata(&target).unwrap().len();
        let mut files = BTreeMap::new();
        files.insert(
            "payload/data/sessions.db".to_string(),
            IntegrityEntry { sha256: hash, size },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Legitimate payload subdirectory should not be blocked: {:?}",
            result.details
        );
    }

    #[test]
    fn test_integrity_legitimate_hyphens_underscores_not_blocked() {
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();
        let target = site_dir.join("css/main-v2_final.css");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "body{}").unwrap();

        let hash = compute_file_hash(&target).unwrap();
        let size = fs::metadata(&target).unwrap().len();
        let mut files = BTreeMap::new();
        files.insert(
            "css/main-v2_final.css".to_string(),
            IntegrityEntry { sha256: hash, size },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Path with hyphens/underscores should not be blocked: {:?}",
            result.details
        );
    }

    // --- Unit tests for helper functions ---

    #[test]
    fn test_contains_unicode_path_attack_detects_fullwidth_period() {
        assert!(contains_unicode_path_attack("\u{FF0E}"));
        assert!(contains_unicode_path_attack("foo\u{FF0E}bar"));
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_fullwidth_solidus() {
        assert!(contains_unicode_path_attack("\u{FF0F}"));
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_fullwidth_reverse_solidus() {
        assert!(contains_unicode_path_attack("\u{FF3C}"));
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_small_full_stop() {
        assert!(contains_unicode_path_attack("\u{FE52}"));
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_one_dot_leader() {
        assert!(contains_unicode_path_attack("\u{2024}"));
    }

    #[test]
    fn test_contains_unicode_path_attack_allows_ascii() {
        assert!(!contains_unicode_path_attack("payload/chunk-00000.bin"));
        assert!(!contains_unicode_path_attack("../etc/passwd")); // traversal, but ASCII
        assert!(!contains_unicode_path_attack(".nojekyll"));
    }

    #[test]
    fn test_detect_encoded_path_violation_unicode_attack() {
        let result = detect_encoded_path_violation("\u{FF0E}\u{FF0E}/etc/passwd");
        assert_eq!(result, Some("unicode normalization attack".to_string()));
    }

    #[test]
    fn test_detect_encoded_path_violation_percent_encoded_unicode() {
        // %EF%BC%8E = UTF-8 encoding of U+FF0E (FULLWIDTH FULL STOP)
        let result = detect_encoded_path_violation("%ef%bc%8e%ef%bc%8e/etc/passwd");
        assert_eq!(
            result,
            Some("url-encoded unicode normalization attack".to_string())
        );
    }

    // --- Additional Unicode normalization attack tests (coding_agent_session_search-13za) ---

    #[test]
    fn test_integrity_unicode_combining_long_solidus_overlay_blocked() {
        // U+0338 COMBINING LONG SOLIDUS OVERLAY - could visually disguise characters
        assert_integrity_path_blocked(".\u{0338}./etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_combining_short_solidus_overlay_blocked() {
        // U+0337 COMBINING SHORT SOLIDUS OVERLAY
        assert_integrity_path_blocked(".\u{0337}./etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_rtl_override_blocked() {
        // U+202E RIGHT-TO-LEFT OVERRIDE - can visually reverse path display
        // This could make "etc/passwd/../" appear as a safe path when it's actually traversal
        assert_integrity_path_blocked("etc/passwd/\u{202E}../");
    }

    #[test]
    fn test_integrity_unicode_ltr_override_blocked() {
        // U+202D LEFT-TO-RIGHT OVERRIDE - directional override
        assert_integrity_path_blocked("\u{202D}../etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_rtl_embedding_blocked() {
        // U+202B RIGHT-TO-LEFT EMBEDDING
        assert_integrity_path_blocked("\u{202B}../etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_rtl_isolate_blocked() {
        // U+2067 RIGHT-TO-LEFT ISOLATE
        assert_integrity_path_blocked("\u{2067}../etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_zero_width_joiner_blocked() {
        // U+200D ZERO WIDTH JOINER - invisible character that could split tokens
        assert_integrity_path_blocked(".\u{200D}./etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_zero_width_non_joiner_blocked() {
        // U+200C ZERO WIDTH NON-JOINER
        assert_integrity_path_blocked(".\u{200C}./etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_zero_width_space_blocked() {
        // U+200B ZERO WIDTH SPACE - invisible character
        assert_integrity_path_blocked("..\u{200B}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_bom_blocked() {
        // U+FEFF BYTE ORDER MARK (ZERO WIDTH NO-BREAK SPACE)
        assert_integrity_path_blocked("\u{FEFF}../etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_fraction_slash_blocked() {
        // U+2044 FRACTION SLASH - visually similar to /
        assert_integrity_path_blocked("..\u{2044}etc\u{2044}passwd");
    }

    #[test]
    fn test_integrity_unicode_division_slash_blocked() {
        // U+2215 DIVISION SLASH - visually similar to /
        assert_integrity_path_blocked("..\u{2215}etc\u{2215}passwd");
    }

    #[test]
    fn test_integrity_unicode_big_solidus_blocked() {
        // U+29F8 BIG SOLIDUS - another slash look-alike
        assert_integrity_path_blocked("..\u{29F8}etc\u{29F8}passwd");
    }

    #[test]
    fn test_integrity_unicode_vai_full_stop_blocked() {
        // U+A60E VAI FULL STOP - dot look-alike
        assert_integrity_path_blocked("\u{A60E}\u{A60E}/etc/passwd");
    }

    #[test]
    fn test_integrity_unicode_syriac_full_stop_blocked() {
        // U+0701 SYRIAC SUPRALINEAR FULL STOP - dot look-alike
        assert_integrity_path_blocked("\u{0701}\u{0701}/etc/passwd");
    }

    // --- NFD/NFC normalization form tests ---

    #[test]
    fn test_integrity_unicode_nfd_decomposed_not_exploitable() {
        // NFD decomposition of certain characters could potentially be exploited
        // For example, some characters have canonical decompositions
        // This test verifies that legitimate paths with accented chars work
        let temp = TempDir::new().unwrap();
        let site_dir = temp.path();

        // Create a file with an accented filename (NFC form - precomposed)
        let target = site_dir.join("café.txt");
        fs::write(&target, "coffee").unwrap();

        let hash = compute_file_hash(&target).unwrap();
        let size = fs::metadata(&target).unwrap().len();
        let mut files = BTreeMap::new();
        files.insert(
            "café.txt".to_string(),
            IntegrityEntry { sha256: hash, size },
        );

        let manifest = IntegrityManifest {
            version: 1,
            generated_at: "2025-01-01T00:00:00Z".to_string(),
            files,
        };
        fs::write(
            site_dir.join("integrity.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        // Legitimate accented filenames should be allowed
        let result = check_integrity(site_dir, false);
        assert!(
            result.passed,
            "Legitimate accented filename should be allowed: {:?}",
            result.details
        );
    }

    // --- Unit tests for extended helper functions ---

    #[test]
    fn test_contains_unicode_path_attack_detects_combining_overlay() {
        assert!(contains_unicode_path_attack("\u{0338}")); // COMBINING LONG SOLIDUS OVERLAY
        assert!(contains_unicode_path_attack("\u{0337}")); // COMBINING SHORT SOLIDUS OVERLAY
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_zero_width() {
        assert!(contains_unicode_path_attack("\u{200D}")); // ZERO WIDTH JOINER
        assert!(contains_unicode_path_attack("\u{200C}")); // ZERO WIDTH NON-JOINER
        assert!(contains_unicode_path_attack("\u{200B}")); // ZERO WIDTH SPACE
        assert!(contains_unicode_path_attack("\u{FEFF}")); // BOM
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_rtl_overrides() {
        assert!(contains_unicode_path_attack("\u{202E}")); // RTL OVERRIDE
        assert!(contains_unicode_path_attack("\u{202D}")); // LTR OVERRIDE
        assert!(contains_unicode_path_attack("\u{202B}")); // RTL EMBEDDING
        assert!(contains_unicode_path_attack("\u{2067}")); // RTL ISOLATE
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_confusable_slashes() {
        assert!(contains_unicode_path_attack("\u{2044}")); // FRACTION SLASH
        assert!(contains_unicode_path_attack("\u{2215}")); // DIVISION SLASH
        assert!(contains_unicode_path_attack("\u{29F8}")); // BIG SOLIDUS
    }

    #[test]
    fn test_contains_unicode_path_attack_detects_confusable_dots() {
        assert!(contains_unicode_path_attack("\u{A60E}")); // VAI FULL STOP
        assert!(contains_unicode_path_attack("\u{0701}")); // SYRIAC SUPRALINEAR FULL STOP
        assert!(contains_unicode_path_attack("\u{0702}")); // SYRIAC SUBLINEAR FULL STOP
    }

    #[test]
    fn test_detect_encoded_path_violation_rtl_override() {
        let result = detect_encoded_path_violation("etc/passwd/\u{202E}../");
        assert_eq!(result, Some("unicode normalization attack".to_string()));
    }

    #[test]
    fn test_detect_encoded_path_violation_zero_width_joiner() {
        let result = detect_encoded_path_violation(".\u{200D}./etc/passwd");
        assert_eq!(result, Some("unicode normalization attack".to_string()));
    }

    #[test]
    fn test_detect_encoded_path_violation_fraction_slash() {
        let result = detect_encoded_path_violation("..\u{2044}etc\u{2044}passwd");
        assert_eq!(result, Some("unicode normalization attack".to_string()));
    }
}
