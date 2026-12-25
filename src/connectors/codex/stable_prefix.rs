//! A bounded immutable parser view of an append-oriented session transcript.
//!
//! This is content-verified evidence, not a filesystem transaction. We retain
//! the original descriptor, check the named object's identity, and verify the
//! admitted bytes before and after delivery: by hashing them, or by a hash
//! that the file's change metadata shows to be current. No claim covers a
//! future write.
//! Non-Unix platforms keep the existing strict snapshot path until an equally
//! strong file-object identity is available.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{NormalizedConversation, NormalizedMessage};

mod tail;

const COPY_BUFFER_BYTES: usize = 64 * 1024;
const RECEIPT_VERSION: u32 = 1;

/// The parser is part of the admission proof. A newline in an arbitrary file
/// never authorizes another connector to bypass its active-writer policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StablePrefixProvider {
    #[default]
    Codex,
    ClaudeCode,
    PiAgent,
    Omp,
}

impl StablePrefixProvider {
    pub(crate) const ALL: [Self; 4] = [Self::Codex, Self::ClaudeCode, Self::PiAgent, Self::Omp];

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "codex" => Some(Self::Codex),
            "claude_code" => Some(Self::ClaudeCode),
            "pi_agent" => Some(Self::PiAgent),
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }

    pub(crate) const fn slug(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::PiAgent => "pi_agent",
            Self::Omp => "omp",
        }
    }

    /// The tool an error names when it refuses one of its sources.
    const fn display_name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::ClaudeCode => "Claude Code",
            Self::PiAgent => "Pi Agent",
            Self::Omp => "Oh My Pi",
        }
    }

    pub(crate) const fn observation_key(self) -> &'static str {
        match self {
            Self::Codex => "codex_prefix",
            Self::ClaudeCode => "claude_prefix",
            Self::PiAgent => "pi_prefix",
            Self::Omp => "omp_prefix",
        }
    }

    pub(crate) const fn metadata_key(self) -> &'static str {
        match self {
            Self::Codex => "codex_stable_prefix",
            Self::ClaudeCode => "claude_stable_prefix",
            Self::PiAgent => "pi_stable_prefix",
            Self::Omp => "omp_stable_prefix",
        }
    }

    pub(crate) const fn requirement_key(self) -> &'static str {
        match self {
            Self::Codex => "codex_prefix_required",
            Self::ClaudeCode => "claude_prefix_required",
            Self::PiAgent => "pi_prefix_required",
            Self::Omp => "omp_prefix_required",
        }
    }

    fn is_codex(&self) -> bool {
        *self == Self::Codex
    }

    fn plain_jsonl(self, path: &Path) -> bool {
        cfg!(unix)
            && path.to_str().is_some()
            && path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            && match self {
                Self::Codex => path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("rollout-")),
                Self::ClaudeCode => !path.components().any(|component| {
                    matches!(
                        component.as_os_str().to_str(),
                        Some("claude-code-sessions" | "local-agent-mode-sessions")
                    )
                }),
                Self::PiAgent | Self::Omp => true,
            }
    }

    fn read_budget(self, path: &Path) -> Result<u64> {
        match self {
            Self::Codex => super::source_read_budget(path),
            Self::ClaudeCode => crate::connectors::claude_code::source_read_budget(),
            Self::PiAgent | Self::Omp => pi_family_source_read_budget(),
        }
    }
}

const PI_FAMILY_SOURCE_LIMIT_ENV: &str = "CASS_PI_MAX_SOURCE_BYTES";
const PI_FAMILY_DEFAULT_SOURCE_BYTES: u64 = 100 * 1024 * 1024;
const PI_FAMILY_MAX_CONFIGURED_SOURCE_BYTES: u64 = 1024 * 1024 * 1024;

fn invalid_pi_family_source_budget() -> anyhow::Error {
    anyhow::anyhow!(
        "{PI_FAMILY_SOURCE_LIMIT_ENV} must be a decimal byte count from 1 through {PI_FAMILY_MAX_CONFIGURED_SOURCE_BYTES}; unset it for the 100 MiB default"
    )
}

fn parse_pi_family_source_read_budget(value: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_pi_family_source_budget());
    }
    let bytes = value
        .parse::<u64>()
        .map_err(|_| invalid_pi_family_source_budget())?;
    if !(1..=PI_FAMILY_MAX_CONFIGURED_SOURCE_BYTES).contains(&bytes) {
        return Err(invalid_pi_family_source_budget());
    }
    Ok(bytes)
}

/// GH #621: the Pi and Oh My Pi JSONL admission budget, 100 MiB unless
/// `CASS_PI_MAX_SOURCE_BYTES` raises it (up to 1 GiB). The pinned pi_wire
/// parser reads a whole session into memory; the Pi-family scan hands it this
/// same budget, so it bounds input bytes and that read, not process RSS.
pub(crate) fn pi_family_source_read_budget() -> Result<u64> {
    match dotenvy::var(PI_FAMILY_SOURCE_LIMIT_ENV) {
        Ok(value) => parse_pi_family_source_read_budget(&value),
        Err(dotenvy::Error::EnvVar(std::env::VarError::NotPresent)) => {
            Ok(PI_FAMILY_DEFAULT_SOURCE_BYTES)
        }
        // Invalid/non-Unicode configuration is never echoed or silently reset.
        Err(_) => Err(invalid_pi_family_source_budget()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StablePrefixReceipt {
    pub(crate) schema_version: u32,
    // Legacy Codex receipts remain byte-compatible. Every other parser must
    // identify itself explicitly; moving its receipt under another key fails.
    #[serde(default, skip_serializing_if = "StablePrefixProvider::is_codex")]
    pub(crate) provider: StablePrefixProvider,
    pub(crate) source_path: PathBuf,
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) admitted_bytes: u64,
    pub(crate) committed_bytes: u64,
    pub(crate) blake3: String,
    pub(crate) partial: bool,
    pub(crate) message_count: usize,
    pub(crate) messages_blake3: String,
    /// Existing whole-file EOF/recovery policy, admitted only while inactive.
    /// This never grants permission to read a live unterminated record.
    #[serde(default)]
    pub(crate) inactive_eof: bool,
}

fn named_receipt(
    object: &serde_json::Map<String, serde_json::Value>,
    key: impl Fn(StablePrefixProvider) -> &'static str,
) -> Result<Option<StablePrefixReceipt>> {
    let mut found = None;
    for provider in StablePrefixProvider::ALL {
        let Some(value) = object.get(key(provider)) else {
            continue;
        };
        anyhow::ensure!(found.is_none(), "conflicting parser prefix evidence");
        let receipt: StablePrefixReceipt =
            serde_json::from_value(value.clone()).context("invalid session prefix evidence")?;
        anyhow::ensure!(
            receipt.provider == provider,
            "prefix evidence is stored under another parser's key"
        );
        found = Some(receipt);
    }
    Ok(found)
}

/// Decode durable evidence without granting source or publication authority.
/// A caller still compares the actual provider/path and revalidates the bytes.
pub(crate) fn observation_receipt(
    observation: &serde_json::Value,
) -> Result<Option<StablePrefixReceipt>> {
    let object = observation
        .as_object()
        .context("previous source observation must be a JSON object")?;
    named_receipt(object, StablePrefixProvider::observation_key)
}

/// Conversation metadata uses a separate namespace from the source ledger.
/// Neither malformed evidence nor a different provider marker means "absent".
pub(crate) fn metadata_receipt(
    metadata: &serde_json::Value,
) -> Result<Option<StablePrefixReceipt>> {
    if metadata.is_null() {
        return Ok(None);
    }
    let object = metadata
        .as_object()
        .context("session metadata must be a JSON object")?;
    let Some(cass) = object.get("cass").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let cass = cass
        .as_object()
        .context("CASS session metadata must be a JSON object")?;
    named_receipt(cass, StablePrefixProvider::metadata_key)
}

/// Name `original` in a conversation's parser evidence after a verified copy
/// of that source was parsed at `parsed`. The sizes, digests and boundary
/// describe bytes, which the copy shares. Device and inode stay the copy's:
/// persisted evidence is rebound to the current file before any reuse.
pub(crate) fn rebind_metadata_source(
    metadata: &mut serde_json::Value,
    parsed: &Path,
    original: &Path,
) -> Result<()> {
    let Some(receipt) = metadata_receipt(metadata)? else {
        return Ok(());
    };
    anyhow::ensure!(
        receipt.source_path == parsed,
        "session prefix evidence names another source than the parsed copy"
    );
    metadata["cass"][receipt.provider.metadata_key()]["source_path"] =
        serde_json::to_value(original)?;
    Ok(())
}

fn changed(message: impl Into<String>) -> anyhow::Error {
    io::Error::new(io::ErrorKind::Interrupted, message.into()).into()
}

fn digest_is_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Eligibility is deliberately narrower than the general Codex parser.
pub(crate) fn eligible(path: &Path) -> bool {
    eligible_for(StablePrefixProvider::Codex, path)
}

pub(crate) fn eligible_for(provider: StablePrefixProvider, path: &Path) -> bool {
    provider.plain_jsonl(path)
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn open_source(provider: StablePrefixProvider, path: &Path) -> Result<File> {
    anyhow::ensure!(
        provider.plain_jsonl(path),
        "stable-prefix admission requires a supported plain session transcript"
    );
    let name = provider.display_name();
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(changed(format!(
            "{name} prefix source no longer names a regular file"
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open admitted {name} prefix"))?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "{name} prefix source is not a regular file"
    );
    Ok(file)
}

fn identity(metadata: &Metadata) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "stable file identity is unavailable on this platform",
        )
        .into())
    }
}

/// Asks with a shared lock: a writer's lock refuses it, another reader's does
/// not. Several connectors scan a configured folder at the same time, and with
/// exclusive locks they took each other for a writer.
fn require_unlocked(provider: StablePrefixProvider, file: &File) -> Result<()> {
    let name = provider.display_name();
    file.try_lock_shared()
        .with_context(|| format!("{name} prefix source is advisory-locked"))?;
    file.unlock()
        .with_context(|| format!("release {name} prefix admission lock"))
}

fn hash_prefix(
    provider: StablePrefixProvider,
    file: &File,
    bytes: u64,
    tick: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<String> {
    let mut source = file;
    source.rewind()?;
    let mut remaining = bytes;
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut hasher = blake3::Hasher::new();
    while remaining > 0 {
        let count = usize::try_from(remaining.min(buffer.len() as u64))?;
        source.read_exact(&mut buffer[..count]).with_context(|| {
            format!(
                "{} prefix was truncated during verification",
                provider.display_name()
            )
        })?;
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
        if let Some(tick) = tick {
            tick();
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Two writes within one tick of a filesystem's clock leave equal timestamps.
/// Two seconds is the coarsest tick in use (FAT).
pub(crate) const SETTLED_SOURCE_NS: i128 = 2_000_000_000;

pub(crate) fn unix_now_ns() -> Option<i128> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i128::try_from(now.as_nanos()).ok()
}

/// Whether a file whose ctime is `changed` (seconds, nanoseconds) had been
/// still for longer than a timestamp tick when a content check began at
/// `checked`. Any later change then has a later ctime, so the check stands
/// while the metadata stays equal. Without that margin (as for git's "racily
/// clean" files) a same-size rewrite could go unnoticed.
pub(crate) fn settled_before(checked: i128, changed: (i64, i64)) -> bool {
    let changed = i128::from(changed.0) * 1_000_000_000 + i128::from(changed.1);
    checked
        .checked_sub(changed)
        .is_some_and(|age| age >= SETTLED_SOURCE_NS)
}

/// A content check of a settled file, and the metadata it stands for.
#[derive(PartialEq, Eq)]
struct CheckedPrefix {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    committed_bytes: u64,
    blake3: String,
}

/// Every step from capture to publication checks the same prefix, which read a
/// transcript twelve more times (GH #557). This holds the sources in flight.
static CHECKED_PREFIXES: Mutex<VecDeque<CheckedPrefix>> = Mutex::new(VecDeque::new());
const MAX_CHECKED_PREFIXES: usize = 1024;

fn checked_prefixes() -> MutexGuard<'static, VecDeque<CheckedPrefix>> {
    CHECKED_PREFIXES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl CheckedPrefix {
    /// None without a ctime, which leaves every check to read the content.
    fn new(metadata: &Metadata, committed_bytes: u64, blake3: &str) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                size: metadata.len(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                committed_bytes,
                blake3: blake3.to_owned(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (metadata, committed_bytes, blake3);
            None
        }
    }

    fn is_known(&self) -> bool {
        checked_prefixes().contains(self)
    }

    /// Keep a check that began at `checked`, if the file was settled then and
    /// has not changed since its metadata was taken.
    fn remember(self, checked: Option<i128>, file: &File) -> Result<()> {
        if checked.is_some_and(|checked| settled_before(checked, self.changed))
            && Self::new(&file.metadata()?, self.committed_bytes, &self.blake3).as_ref()
                == Some(&self)
        {
            let mut known = checked_prefixes();
            if !known.contains(&self) {
                if known.len() == MAX_CHECKED_PREFIXES {
                    known.pop_front();
                }
                known.push_back(self);
            }
        }
        Ok(())
    }
}

/// Make the next check of this file read its content.
#[cfg(all(test, unix))]
pub(crate) fn forget_checked_prefix(path: &Path) -> Result<()> {
    let (device, inode) = identity(&fs::metadata(path)?)?;
    checked_prefixes().retain(|known| (known.device, known.inode) != (device, inode));
    Ok(())
}

impl StablePrefixReceipt {
    pub(crate) fn validate_shape(&self) -> Result<()> {
        anyhow::ensure!(
            self.schema_version == RECEIPT_VERSION
                && self.committed_bytes > 0
                && self.committed_bytes <= self.admitted_bytes
                && self.admitted_bytes <= self.provider.read_budget(&self.source_path)?
                && (!self.inactive_eof
                    || (!self.partial && self.committed_bytes == self.admitted_bytes))
                && digest_is_valid(&self.blake3)
                && digest_is_valid(&self.messages_blake3),
            "invalid {} stable-prefix receipt",
            self.provider.display_name()
        );
        Ok(())
    }

    fn validate_identity(&self, file: &File) -> Result<()> {
        let name = self.provider.display_name();
        let opened = file.metadata()?;
        let named = fs::symlink_metadata(&self.source_path)
            .with_context(|| format!("recheck named {name} prefix source"))?;
        if !opened.is_file()
            || !named.is_file()
            || opened.len() < self.admitted_bytes
            || named.len() < self.admitted_bytes
            || identity(&opened)? != (self.device, self.inode)
            || identity(&named)? != (self.device, self.inode)
        {
            return Err(changed(format!(
                "{name} prefix source was truncated or replaced"
            )));
        }
        require_unlocked(self.provider, file)
    }

    fn validate_opened(&self, file: &File, tick: Option<&(dyn Fn() + Send + Sync)>) -> Result<()> {
        self.validate_shape()?;
        self.validate_identity(file)?;
        // Before the metadata and the content, so that a change during either
        // can never look settled.
        let checked = unix_now_ns();
        let check = CheckedPrefix::new(&file.metadata()?, self.committed_bytes, &self.blake3)
            .filter(|check| !check.is_known());
        let must_hash = cfg!(not(unix)) || check.is_some();
        let name = self.provider.display_name();
        if must_hash && hash_prefix(self.provider, file, self.committed_bytes, tick)? != self.blake3
        {
            return Err(changed(format!(
                "{name} admitted prefix was modified in place"
            )));
        }
        let mut source = file;
        source.seek(SeekFrom::Start(self.committed_bytes - 1))?;
        let mut last = [0_u8; 1];
        source.read_exact(&mut last)?;
        anyhow::ensure!(
            self.inactive_eof || last == *b"\n",
            "{name} prefix boundary is not a complete record"
        );
        self.validate_identity(file)?;
        match check {
            Some(check) => check.remember(checked, file),
            None => Ok(()),
        }
    }

    /// Validate the retained source descriptor used by a bounded raw capture.
    /// This reuses the byte/object proof and grants no parser-delivery or EOF
    /// authority. Validation moves the descriptor cursor; readers must rewind
    /// before consuming their independently bounded range.
    pub(crate) fn validate_opened_source(&self, file: &File) -> Result<()> {
        self.validate_opened(file, None)
    }

    /// Revalidate persisted evidence before delayed raw capture or reuse.
    pub(crate) fn validate_source(&self) -> Result<()> {
        self.validate_shape()?;
        let file = open_source(self.provider, &self.source_path)?;
        self.validate_opened(&file, None)
    }

    /// Recheck everything but the content. Only for a source whose change
    /// metadata already proves that its content is the one last hashed.
    pub(crate) fn validate_settled_source(&self) -> Result<()> {
        self.validate_shape()?;
        self.validate_identity(&open_source(self.provider, &self.source_path)?)
    }

    /// A mount's device number can change between runs (GH #597), and a rollout
    /// can be copied or restored onto a new inode between runs while preserving
    /// every previously committed byte and only appending after them (GH #614).
    /// Rebind only durable persisted evidence, never a live snapshot or
    /// retained descriptor: the current pathname must still name an unlocked
    /// regular file (no symlink) whose length is at least `admitted_bytes` and
    /// within the provider's read budget, whose entire committed prefix matches
    /// `self.blake3` with an intact record boundary, and whose opened/named
    /// identity stays stable before and after hashing. Reuse remains ineligible
    /// until a successful reparse verifies the message projection and publishes
    /// a fresh source-completion receipt for the new `(device, inode)`.
    fn revalidate_persisted_source(mut self) -> Result<Self> {
        self.validate_shape()?;
        let file = open_source(self.provider, &self.source_path)?;
        let opened = file.metadata()?;
        let limit = self.provider.read_budget(&self.source_path)?;
        if opened.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "{} prefix source exceeds its admitted byte budget",
                    self.provider.display_name()
                ),
            )
            .into());
        }
        let (device, inode) = identity(&opened)?;
        if (device, inode) != (self.device, self.inode) {
            self.device = device;
            self.inode = inode;
        }
        self.validate_opened(&file, None)?;
        Ok(self)
    }

    /// Recreate only the previously admitted bytes. Never consume a later EOF.
    #[cfg(test)]
    pub(crate) fn capture_view(&self) -> Result<StablePrefixSnapshot> {
        self.validate_shape()?;
        let file = open_source(self.provider, &self.source_path)?;
        self.validate_opened(&file, None)?;
        let before = file.metadata()?;
        let copied = copy_view(
            &self.source_path,
            &file,
            self.committed_bytes,
            None,
            None,
            self.inactive_eof,
            false,
        )?;
        anyhow::ensure!(
            copied.bytes == self.committed_bytes && copied.digest == self.blake3,
            "{} prefix capture changed during copying",
            self.provider.display_name()
        );
        self.validate_opened(&file, None)?;
        Ok(StablePrefixSnapshot {
            file,
            before,
            _directory: copied.directory,
            path: copied.path,
            receipt: self.clone(),
        })
    }
}

pub(crate) struct StablePrefixSnapshot {
    file: File,
    before: Metadata,
    _directory: tempfile::TempDir,
    path: PathBuf,
    receipt: StablePrefixReceipt,
}

struct CopiedPrefix {
    directory: tempfile::TempDir,
    path: PathBuf,
    bytes: u64,
    digest: String,
    deferred_tail: bool,
}

/// Copy at most the admission length, remember the last LF, and discard only
/// the private view's incomplete suffix. Hash state at LF avoids retaining a
/// potentially huge final line in memory. The source is opened read-only.
fn copy_view(
    original: &Path,
    file: &File,
    admitted: u64,
    mut previous: Option<&StablePrefixReceipt>,
    tick: Option<&(dyn Fn() + Send + Sync)>,
    inactive_eof: bool,
    defer_prompt_tail: bool,
) -> Result<CopiedPrefix> {
    let directory = tempfile::Builder::new()
        .prefix("cass-codex-prefix-")
        .tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // tempfile honors the process umask for directories. Seal the empty
        // directory before creating or copying any private transcript bytes.
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    }
    let path = directory.path().join(
        original
            .file_name()
            .context("prefix source has no basename")?,
    );
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut view = options.open(&path)?;
    let mut source = file;
    source.rewind()?;
    let mut remaining = admitted;
    let mut copied = 0_u64;
    let mut boundary = 0_u64;
    let mut hasher = blake3::Hasher::new();
    let mut digest = hasher.finalize();
    let mut preceding_boundary = 0_u64;
    let mut preceding_digest = digest;
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    while remaining > 0 {
        // End a read at the durable boundary so the same running hash covers
        // exactly the old bytes *as copied*, even if a writer edits in place.
        let until_boundary = previous.map_or(remaining, |prior| prior.committed_bytes - copied);
        let count = usize::try_from(until_boundary.min(buffer.len() as u64))?;
        source
            .read_exact(&mut buffer[..count])
            .context("prefix source was truncated while capturing it")?;
        view.write_all(&buffer[..count])?;
        if let Some(last_lf) = buffer[..count].iter().rposition(|byte| *byte == b'\n') {
            let start = if let Some(previous_lf) =
                buffer[..last_lf].iter().rposition(|byte| *byte == b'\n')
            {
                let previous_end = previous_lf + 1;
                hasher.update(&buffer[..previous_end]);
                preceding_boundary = copied + previous_end as u64;
                preceding_digest = hasher.finalize();
                previous_end
            } else {
                preceding_boundary = boundary;
                preceding_digest = digest;
                0
            };
            let end = last_lf + 1;
            hasher.update(&buffer[start..end]);
            digest = hasher.finalize();
            boundary = copied + end as u64;
            hasher.update(&buffer[end..count]);
        } else {
            hasher.update(&buffer[..count]);
        }
        copied += count as u64;
        remaining -= count as u64;
        if let Some(prior) = previous
            && copied == prior.committed_bytes
        {
            let name = prior.provider.display_name();
            if hasher.finalize().to_hex().as_str() != prior.blake3 {
                return Err(changed(format!(
                    "{name} admitted prefix was modified in place"
                )));
            }
            anyhow::ensure!(
                prior.inactive_eof || buffer[count - 1] == b'\n',
                "{name} prefix boundary is not a complete record"
            );
            previous = None;
        }
        if let Some(tick) = tick {
            tick();
        }
    }
    if inactive_eof {
        boundary = admitted;
        digest = hasher.finalize();
        // The pinned parser applies the same host inactivity predicate to
        // this private EOF view. The original source is independently held
        // to strict snapshot/inactivity checks before and after delivery.
    }
    let deferred_tail = defer_prompt_tail
        && boundary > 0
        && tail::needs_next_record(&view, preceding_boundary, boundary)?;
    if deferred_tail {
        boundary = preceding_boundary;
        digest = preceding_digest;
    }
    view.set_len(boundary)?;
    view.flush()?;
    if inactive_eof {
        view.set_modified(file.metadata()?.modified()?)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        view.set_permissions(fs::Permissions::from_mode(0o400))?;
    }
    drop(view);
    Ok(CopiedPrefix {
        directory,
        path,
        bytes: boundary,
        digest: digest.to_hex().to_string(),
        deferred_tail,
    })
}

impl StablePrefixSnapshot {
    /// None leaves empty or unsupported inputs on the strict path. A nonempty
    /// active JSONL source must establish a record boundary before delivery.
    /// Existing inactive EOF/recovery policy is applied to a complete private
    /// view, while retaining any previously published prefix's overlap proof.
    pub(crate) fn capture(
        source: &Path,
        limit: u64,
        previous: Option<&StablePrefixReceipt>,
        tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<Option<Self>> {
        Self::capture_for(StablePrefixProvider::Codex, source, limit, previous, tick)
    }

    pub(crate) fn capture_for(
        provider: StablePrefixProvider,
        source: &Path,
        limit: u64,
        previous: Option<&StablePrefixReceipt>,
        tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<Option<Self>> {
        let name = provider.display_name();
        if !eligible_for(provider, source) {
            anyhow::ensure!(
                previous.is_none(),
                "{name} prefix source no longer has a supported identity"
            );
            return Ok(None);
        }
        // Without bytes, a prior receipt claims only its messages, which
        // `receipt_for` compares with the new projection.
        let proven = previous.filter(|previous| previous.committed_bytes > 0);
        let file = open_source(provider, source)?;
        let checked = unix_now_ns();
        let before = file.metadata()?;
        if before.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("{name} prefix source exceeds its admitted byte budget"),
            )
            .into());
        }
        require_unlocked(provider, &file)?;
        if let Some(previous) = proven {
            anyhow::ensure!(
                previous.provider == provider,
                "prior prefix belongs to another parser"
            );
            if before.len() < previous.admitted_bytes {
                return Err(changed(format!(
                    "{name} admission length moved behind its previous receipt"
                )));
            }
            anyhow::ensure!(
                previous.source_path == source,
                "{name} prior prefix belongs to another source"
            );
            previous.validate_shape()?;
            previous.validate_identity(&file)?;
        }
        if before.len() == 0 {
            if previous.is_some() {
                return Err(changed(format!("{name} prefix source was emptied")));
            }
            return Ok(None);
        }
        let mut input = &file;
        input.seek(SeekFrom::Start(before.len() - 1))?;
        let mut last = [0_u8; 1];
        input.read_exact(&mut last)?;
        let inactive = crate::indexer::source_can_recover_incomplete_tail(source);
        let inactive_eof = last != *b"\n" && inactive;
        let copied = copy_view(
            source,
            &file,
            before.len(),
            proven,
            tick,
            inactive_eof,
            provider == StablePrefixProvider::Codex && !inactive,
        )?;
        let boundary = copied.bytes;
        if proven.is_some_and(|receipt| boundary < receipt.committed_bytes) {
            return Err(changed(format!(
                "{name} admitted prefix boundary moved backwards"
            )));
        }
        if boundary == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                if copied.deferred_tail {
                    format!("{name} trailing record awaits its neighbor or source inactivity")
                } else {
                    format!(
                        "{name} active source has no newline-committed record; retry this source"
                    )
                },
            )
            .into());
        }
        let (device, inode) = identity(&before)?;
        let receipt = StablePrefixReceipt {
            schema_version: RECEIPT_VERSION,
            provider,
            source_path: source.to_path_buf(),
            device,
            inode,
            admitted_bytes: before.len(),
            committed_bytes: boundary,
            blake3: copied.digest,
            partial: !inactive_eof,
            message_count: 0,
            messages_blake3: blake3::hash(b"").to_hex().to_string(),
            inactive_eof,
        };
        // The copy hashed what it read from the source.
        if let Some(check) = CheckedPrefix::new(&before, boundary, &receipt.blake3) {
            check.remember(checked, &file)?;
        }
        let snapshot = Self {
            file,
            before,
            _directory: copied.directory,
            path: copied.path,
            receipt,
        };
        snapshot.validate(tick)?;
        Ok(Some(snapshot))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn validate(&self, tick: Option<&(dyn Fn() + Send + Sync)>) -> Result<()> {
        self.receipt.validate_opened(&self.file, tick)?;
        if self.receipt.inactive_eof {
            let after = self.file.metadata()?;
            if after.len() != self.before.len()
                || after.modified()? != self.before.modified()?
                || !crate::indexer::source_can_recover_incomplete_tail(&self.receipt.source_path)
            {
                return Err(changed(format!(
                    "{} inactive EOF source became active or changed",
                    self.receipt.provider.display_name()
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn receipt_for(
        &self,
        conversation: Option<&NormalizedConversation>,
        previous: Option<&StablePrefixReceipt>,
    ) -> Result<StablePrefixReceipt> {
        self.validate(None)?;
        let mut receipt = self.receipt.clone();
        anyhow::ensure!(
            previous.is_none_or(|previous| {
                previous.provider == receipt.provider && previous.source_path == receipt.source_path
            }),
            "prior projection belongs to another parser or source"
        );
        if let Some(conversation) = conversation {
            anyhow::ensure!(
                conversation.agent_slug == receipt.provider.slug()
                    && conversation.source_path == receipt.source_path,
                "prefix projection belongs to another parser or source"
            );
            if let Some(previous) = previous
                && (conversation.messages.len() < previous.message_count
                    || messages_digest(&conversation.messages[..previous.message_count])?
                        != previous.messages_blake3)
            {
                return Err(changed(format!(
                    "{} message projection changed before its published boundary; source reconciliation is required",
                    receipt.provider.display_name()
                )));
            }
            receipt.message_count = conversation.messages.len();
            receipt.messages_blake3 = messages_digest(&conversation.messages)?;
        }
        // "Full" requires both strict snapshot stability and the existing
        // inactivity policy. An idle held descriptor cannot certify future EOF.
        let after = self.file.metadata()?;
        receipt.partial = receipt.committed_bytes != receipt.admitted_bytes
            || after.len() != self.before.len()
            || after.modified()? != self.before.modified()?
            || !crate::indexer::source_can_recover_incomplete_tail(&receipt.source_path);
        Ok(receipt)
    }

    pub(crate) fn finish_receipt(
        &self,
        mut receipt: StablePrefixReceipt,
    ) -> Result<StablePrefixReceipt> {
        let now = self.receipt_for(None, None)?;
        // Never upgrade a previously partial delivery to full in the same scan.
        receipt.partial |= now.partial;
        Ok(receipt)
    }
}

/// Hash the canonical indexed identity/content, without duplicating rollout
/// bodies. Raw extras can be compacted at a size threshold; they are not stable
/// indexed-message identities and cannot authorize append-only storage.
pub(crate) fn messages_digest(messages: &[NormalizedMessage]) -> Result<String> {
    let mut digest = ProjectionDigest::default();
    for message in messages {
        digest.push(
            message.idx,
            &message.role,
            message.author.as_deref(),
            message.created_at,
            &message.content,
        )?;
    }
    Ok(digest.finish())
}

/// Stream the same projection from a parser packet or from bounded archive
/// rows. The receipt format is the JSON tuple followed by one NUL per row.
#[derive(Default)]
pub(crate) struct ProjectionDigest(blake3::Hasher);

impl ProjectionDigest {
    pub(crate) fn push(
        &mut self,
        idx: i64,
        role: &str,
        author: Option<&str>,
        created_at: Option<i64>,
        content: &str,
    ) -> Result<()> {
        serde_json::to_writer(&mut self.0, &(idx, role, author, created_at, content))?;
        self.0.update(&[0]);
        Ok(())
    }

    pub(crate) fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<(StablePrefixReceipt, bool)>> = const { RefCell::new(None) };
    static PREVIOUS: RefCell<Option<StablePrefixReceipt>> = const { RefCell::new(None) };
    static REWRITTEN: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static UNCHECKED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static PARSER_VIEW: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Enable occurrence ordering only while the pinned parser consumes this
/// privately captured view. This grants no source-delivery or EOF authority.
pub(crate) struct PrefixParserViewGuard<'a> {
    previous: Option<PathBuf>,
    _scope: std::marker::PhantomData<(&'a StablePrefixSnapshot, std::rc::Rc<()>)>,
}

impl<'a> PrefixParserViewGuard<'a> {
    pub(crate) fn enter(snapshot: &'a StablePrefixSnapshot) -> Self {
        let previous = PARSER_VIEW.with(|current| current.replace(Some(snapshot.path.clone())));
        Self {
            previous,
            _scope: std::marker::PhantomData,
        }
    }
}

impl Drop for PrefixParserViewGuard<'_> {
    fn drop(&mut self) {
        PARSER_VIEW.with(|current| *current.borrow_mut() = self.previous.take());
    }
}

pub(crate) fn guarded_parser_view(path: &Path) -> bool {
    PARSER_VIEW.with(|current| current.borrow().as_deref() == Some(path))
}

/// A pathname or JSON metadata alone cannot grant active-source admission.
pub(crate) struct PrefixDeliveryGuard {
    previous: Option<(StablePrefixReceipt, bool)>,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl PrefixDeliveryGuard {
    pub(crate) fn enter(receipt: StablePrefixReceipt) -> Self {
        Self::enter_phase(receipt, true)
    }

    pub(crate) fn enter_completion(receipt: StablePrefixReceipt) -> Self {
        Self::enter_phase(receipt, false)
    }

    fn enter_phase(receipt: StablePrefixReceipt, delivery: bool) -> Self {
        let previous = CURRENT.with(|current| current.replace(Some((receipt, delivery))));
        Self {
            previous,
            _thread_bound: std::marker::PhantomData,
        }
    }
}

impl Drop for PrefixDeliveryGuard {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.previous.take());
    }
}

pub(crate) fn current_prefix_receipt(path: &Path) -> Option<StablePrefixReceipt> {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .filter(|(receipt, _)| receipt.source_path == path)
            .map(|(receipt, _)| receipt.clone())
    })
}

pub(crate) fn guarded_prefix_delivery(path: &Path) -> bool {
    guarded_prefix_delivery_for(StablePrefixProvider::Codex, path)
}

pub(crate) fn guarded_prefix_delivery_for(provider: StablePrefixProvider, path: &Path) -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|(receipt, delivery)| {
                *delivery
                    && receipt.provider == provider
                    && receipt.source_path == path
                    && receipt.validate_source().is_ok()
            })
    })
}

fn persisted_receipt(
    provider: StablePrefixProvider,
    path: &Path,
    observation: &str,
) -> Result<Option<StablePrefixReceipt>> {
    let value: serde_json::Value = serde_json::from_str(observation)?;
    let receipt = observation_receipt(&value)?;
    anyhow::ensure!(
        receipt
            .as_ref()
            .is_none_or(|receipt| receipt.provider == provider && receipt.source_path == path),
        "previous prefix receipt belongs to another parser or source"
    );
    Ok(receipt)
}

/// Keep what a saved receipt says about messages, for a source whose indexed
/// bytes were rewritten. Claude Code replaces the header of a session it
/// resumes, which changes no message (GH #616). The next capture must then
/// reproduce every message published before, unchanged and in place.
pub(crate) fn set_previous_messages_for(
    provider: StablePrefixProvider,
    path: &Path,
    observation: &str,
) -> Result<()> {
    clear_previous_prefix_receipt();
    let mut receipt =
        persisted_receipt(provider, path, observation)?.context("no earlier prefix receipt")?;
    receipt.validate_shape()?;
    anyhow::ensure!(
        receipt.message_count > 0,
        "an earlier prefix receipt without messages proves nothing about rewritten bytes"
    );
    receipt.admitted_bytes = 0;
    receipt.committed_bytes = 0;
    PREVIOUS.with(|previous| *previous.borrow_mut() = Some(receipt));
    REWRITTEN.with(|rewritten| *rewritten.borrow_mut() = Some(path.to_path_buf()));
    Ok(())
}

/// Whether the scan of this source had only its earlier messages to go by,
/// because its indexed bytes were rewritten.
pub(crate) fn indexed_bytes_were_rewritten(path: &Path) -> bool {
    REWRITTEN.with(|rewritten| rewritten.borrow().as_deref() == Some(path))
}

/// Note that this scan of a rewritten source did not compare its earlier
/// messages with the saved receipt. Only the archive can confirm them, so the
/// saved receipt stays in place until the archive has taken the session.
pub(crate) fn note_unchecked_history(path: &Path) {
    UNCHECKED.with(|unchecked| *unchecked.borrow_mut() = Some(path.to_path_buf()));
}

/// Whether this scan of the source left its earlier messages to the archive.
pub(crate) fn history_unchecked(path: &Path) -> bool {
    UNCHECKED.with(|unchecked| unchecked.borrow().as_deref() == Some(path))
}

/// The host supplies the last durable observation before admission. Invalidated
/// publication receipts retain overlap evidence; they grant no reuse authority.
#[cfg(test)]
pub(crate) fn set_previous_prefix_receipt(path: &Path, observation: Option<&str>) -> Result<()> {
    set_previous_prefix_receipt_for(StablePrefixProvider::Codex, path, observation)
}

pub(crate) fn set_previous_prefix_receipt_for(
    provider: StablePrefixProvider,
    path: &Path,
    observation: Option<&str>,
) -> Result<()> {
    clear_previous_prefix_receipt();
    let Some(observation) = observation else {
        return Ok(());
    };
    let Some(receipt) = persisted_receipt(provider, path, observation)? else {
        return Ok(());
    };
    // Admission may take the legacy strict path (for example after a pathname
    // becomes a symlink). Such a transition must not bypass a prior prefix's
    // object/content proof merely because the new format is ineligible.
    let receipt = receipt.revalidate_persisted_source()?;
    PREVIOUS.with(|previous| *previous.borrow_mut() = Some(receipt));
    Ok(())
}

pub(crate) fn clear_previous_prefix_receipt() {
    PREVIOUS.with(|previous| *previous.borrow_mut() = None);
    REWRITTEN.with(|rewritten| *rewritten.borrow_mut() = None);
    UNCHECKED.with(|unchecked| *unchecked.borrow_mut() = None);
}

pub(crate) fn take_previous_prefix_receipt(path: &Path) -> Result<Option<StablePrefixReceipt>> {
    take_previous_prefix_receipt_for(StablePrefixProvider::Codex, path)
}

pub(crate) fn take_previous_prefix_receipt_for(
    provider: StablePrefixProvider,
    path: &Path,
) -> Result<Option<StablePrefixReceipt>> {
    let previous = PREVIOUS.with(|previous| previous.borrow_mut().take());
    UNCHECKED.with(|unchecked| *unchecked.borrow_mut() = None);
    anyhow::ensure!(
        previous
            .as_ref()
            .is_none_or(|receipt| receipt.provider == provider && receipt.source_path == path),
        "previous prefix admission belongs to another parser or source"
    );
    Ok(previous)
}

/// Preflight is bounded and grants no delivery or publication authority.
pub(crate) fn can_attempt(path: &Path, limit: u64) -> bool {
    can_attempt_for(StablePrefixProvider::Codex, path, limit)
}

pub(crate) fn can_attempt_for(provider: StablePrefixProvider, path: &Path, limit: u64) -> bool {
    let attempt = || -> Result<bool> {
        if !eligible_for(provider, path) {
            return Ok(false);
        }
        let file = open_source(provider, path)?;
        let metadata = file.metadata()?;
        if metadata.len() == 0 || metadata.len() > limit {
            return Ok(false);
        }
        require_unlocked(provider, &file)?;
        let mut reader = (&file).take(metadata.len());
        let mut buffer = [0_u8; COPY_BUFFER_BYTES];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                return Ok(false);
            }
            if buffer[..count].contains(&b'\n') {
                return Ok(true);
            }
        }
    };
    attempt().unwrap_or(false)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod projection_tests;

#[cfg(all(test, unix))]
mod zero_boundary_tests;

#[cfg(test)]
mod receipt_shape_tests;

#[cfg(all(test, unix))]
mod provider_tests;
