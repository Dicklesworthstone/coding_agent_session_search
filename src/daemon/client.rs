//! Daemon client for connecting to the semantic model daemon.
//!
//! This client connects via Unix Domain Socket and provides methods for
//! embedding and reranking. It implements the `DaemonClient` trait from
//! `search::daemon_client` for integration with the fallback wrappers.

mod exchange;
mod transport;

use std::io::Read;
#[cfg(test)]
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use frankensearch::{
    AttestedDaemonEmbeddingResponseV1, DaemonChallengeV1, DaemonConnectionIdentityV1,
    DaemonEmbeddingAttestationV1, DaemonOperationV1, PinnedDaemonVerifierV1,
};
use fs2::FileExt;
use parking_lot::Mutex;
use tracing::debug;

use super::protocol::{EmbeddingJobInfo, HealthStatus, Request, Response, default_socket_path};
#[cfg(test)]
use super::protocol::{FramedMessage, PROTOCOL_VERSION, decode_message, encode_message};
use super::worker::EmbeddingJobConfig;
use super::{
    DAEMON_ATTESTATION_PROTOCOL_REVISION, DaemonRunLockMetadata, daemon_run_lock_path,
    daemon_socket_endpoint_fingerprint, daemon_socket_path_for_data_dir,
    load_daemon_attestation_key, published_lexical_generation,
};
use crate::search::daemon_client::{DaemonClient, DaemonError};

/// Hard ceiling for the status/doctor daemon probe. The worker owns its socket
/// and may finish after a timeout, but the diagnostic caller never waits past
/// this bound and never auto-spawns or mutates daemon state.
pub const DEFAULT_RUNTIME_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

const AVAILABILITY_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const AVAILABILITY_PROBE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct RuntimeProbeSocketResult {
    socket_connectable: bool,
    responded_to_ping: bool,
    connect_error: Option<String>,
}

fn connection_not_established() -> DaemonError {
    DaemonError::Unavailable("connection not established".to_string())
}

fn unexpected_response(_response: Response) -> DaemonError {
    // A response can contain query text, source paths or credentials. Even this
    // defensive path must never format the peer's payload into diagnostics.
    DaemonError::Failed("unexpected daemon response type".into())
}

/// Configuration for the daemon client.
#[derive(Debug, Clone)]
pub struct DaemonClientConfig {
    /// Path to the Unix socket.
    pub socket_path: PathBuf,
    /// Shared connection/startup budget, including spawn-lock admission.
    pub connect_timeout: Duration,
    /// Whole exchange budget, including encoding, connection admission and I/O.
    /// Filesystem/process calls and decoding are cooperatively checked.
    pub request_timeout: Duration,
    /// Whether to auto-spawn daemon if not running.
    pub auto_spawn: bool,
    /// Path to the daemon binary (if auto-spawn is enabled).
    pub daemon_binary: Option<PathBuf>,
    /// Data directory passed to an auto-spawned daemon. This must match the
    /// client's pinned attestation key and model assets.
    pub data_dir: Option<PathBuf>,
    /// Embedder identity required by the caller's vector index.
    ///
    /// Selecting an index requires a verified producer. A matching model
    /// label and dimension alone cannot authorize an unsigned result (#347).
    pub expected_embedder_id: Option<String>,
}

impl Default for DaemonClientConfig {
    fn default() -> Self {
        Self {
            socket_path: default_socket_path(),
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(30),
            auto_spawn: true,
            daemon_binary: None, // Will use current executable with --daemon flag
            data_dir: None,
            expected_embedder_id: None,
        }
    }
}

impl DaemonClientConfig {
    /// Load config from environment variables.
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(path) = dotenvy::var("CASS_DAEMON_SOCKET") {
            cfg.socket_path = PathBuf::from(path);
        }

        if let Ok(val) = dotenvy::var("CASS_DAEMON_CONNECT_TIMEOUT_MS")
            && let Ok(ms) = val.parse::<u64>()
        {
            cfg.connect_timeout = Duration::from_millis(ms);
        }

        if let Ok(val) = dotenvy::var("CASS_DAEMON_REQUEST_TIMEOUT_MS")
            && let Ok(ms) = val.parse::<u64>()
        {
            cfg.request_timeout = Duration::from_millis(ms);
        }

        if let Ok(val) = dotenvy::var("CASS_DAEMON_AUTO_SPAWN") {
            cfg.auto_spawn = val.eq_ignore_ascii_case("true") || val == "1";
        }

        if let Ok(path) = dotenvy::var("CASS_DAEMON_BINARY") {
            cfg.daemon_binary = Some(PathBuf::from(path));
        }

        cfg
    }
}

// A proof belongs to this socket. Replacing the stream always discards it,
// even when a health probe has already marked the new connection available.
struct DaemonStream {
    socket: UnixStream,
    authenticated: bool,
}

impl From<UnixStream> for DaemonStream {
    fn from(socket: UnixStream) -> Self {
        Self {
            socket,
            authenticated: false,
        }
    }
}

/// Unix Domain Socket client for the semantic daemon.
pub struct UdsDaemonClient {
    config: DaemonClientConfig,
    // A reconnect may replace the socket, never the producer a caller selected.
    // Keep the key local. The connection is still a candidate until the signed
    // handshake and health checks in the verified embedder have completed.
    attestation: OnceLock<(DaemonConnectionIdentityV1, super::DaemonAttestationKeyV1)>,
    connection: Mutex<Option<DaemonStream>>,
    available: AtomicBool,
    ever_connected: AtomicBool,
    request_counter: AtomicU64,
    last_health_check: Mutex<Option<Instant>>,
    failed_availability_probe: Mutex<Option<Instant>>,
}

impl UdsDaemonClient {
    /// Create a new client with the given configuration.
    pub fn new(config: DaemonClientConfig) -> Self {
        Self {
            config,
            attestation: OnceLock::new(),
            connection: Mutex::new(None),
            available: AtomicBool::new(false),
            ever_connected: AtomicBool::new(false),
            request_counter: AtomicU64::new(0),
            last_health_check: Mutex::new(None),
            failed_availability_probe: Mutex::new(None),
        }
    }

    /// Create a client with default configuration.
    pub fn with_defaults() -> Self {
        Self::new(DaemonClientConfig::from_env())
    }

    fn mark_unavailable(&self) {
        self.available.store(false, Ordering::SeqCst);
        *self.last_health_check.lock() = None;
    }

    fn has_recent_health(&self) -> bool {
        self.available.load(Ordering::SeqCst)
            && self
                .last_health_check
                .lock()
                .is_some_and(|last| last.elapsed() < AVAILABILITY_PROBE_INTERVAL)
    }

    fn validate_embedder_id(&self, actual: &str) -> Result<(), DaemonError> {
        if let Some(expected) = self.config.expected_embedder_id.as_deref()
            && actual != expected
        {
            return Err(DaemonError::InvalidInput(
                "daemon embedder does not match the selected embedding profile".into(),
            ));
        }
        Ok(())
    }

    /// Bind an authenticated producer to the caller's selected native profile.
    /// A same-width daemon for another profile is still the wrong producer.
    /// An absent selector retains the explicit candidate-and-verifier API.
    fn validate_attested_identity(
        &self,
        connection: &DaemonConnectionIdentityV1,
    ) -> Result<(), DaemonError> {
        connection.validate()?;
        let storage = &connection.embedding_identity.storage;
        if !storage.format.starts_with("in-memory-")
            || connection.endpoint_fingerprint
                != daemon_socket_endpoint_fingerprint(&self.config.socket_path)
            || connection.protocol_revision != DAEMON_ATTESTATION_PROTOCOL_REVISION
            || self
                .attestation
                .get()
                .is_some_and(|(pinned, _)| pinned != connection)
        {
            return Err(DaemonError::UnverifiableRemoteSpace);
        }
        if let Some(expected) = self.config.expected_embedder_id.as_deref() {
            let declared =
                crate::search::fastembed_embedder::FastEmbedder::declared_identity_for(expected)
                    .map_err(|_| DaemonError::UnverifiableRemoteSpace)?;
            if connection.embedding_identity != declared
                || connection.model_category != frankensearch::ModelCategory::TransformerEmbedder
            {
                return Err(DaemonError::UnverifiableRemoteSpace);
            }
        }
        Ok(())
    }

    /// Check daemon health. The exchange updates its cache while it still
    /// owns the connection, so a late caller cannot recache an invalid stream.
    pub fn health(&self) -> Result<HealthStatus, DaemonError> {
        match self.send_request(Request::Health)? {
            Response::Health(status) => Ok(status),
            other => Err(unexpected_response(other)),
        }
    }

    /// Fetch the daemon's candidate connection identity and bind it to the
    /// owner-private key pinned in this CASS data directory. The candidate is
    /// still untrusted here; `DaemonFallbackEmbedder::new_verified` immediately
    /// proves it with fresh handshake and health challenges before exposing an
    /// embedder.
    pub fn attestation_channel(
        &self,
        data_dir: &Path,
    ) -> Result<(DaemonConnectionIdentityV1, PinnedDaemonVerifierV1), DaemonError> {
        let identity = match self.send_request_with_timeout(
            Request::ConnectionIdentity,
            self.config.request_timeout,
            Some(data_dir),
        )? {
            Response::ConnectionIdentity(identity) => identity,
            other => return Err(unexpected_response(other)),
        };
        let (pinned, authority) = self
            .attestation
            .get()
            .ok_or(DaemonError::UnverifiableRemoteSpace)?;
        if pinned != &identity {
            return Err(DaemonError::UnverifiableRemoteSpace);
        }
        let verifier = authority
            .pinned_verifier()
            .map_err(|_| DaemonError::UnverifiableRemoteSpace)?;
        Ok((identity, verifier))
    }

    // Called with the connection lock held, after the daemon has had a
    // chance to create its private key during auto-start.
    fn pin_authority(
        &self,
        identity: &DaemonConnectionIdentityV1,
        data_dir: &Path,
    ) -> Result<(), DaemonError> {
        let authority = load_daemon_attestation_key(data_dir)
            .map_err(|_| DaemonError::UnverifiableRemoteSpace)?;
        if authority.key_id() != identity.key_id.as_str() {
            return Err(DaemonError::UnverifiableRemoteSpace);
        }
        let (pinned, _) = self
            .attestation
            .get_or_init(|| (identity.clone(), authority));
        if pinned != identity {
            return Err(DaemonError::UnverifiableRemoteSpace);
        }
        Ok(())
    }

    /// Check the actual method and input order before sending any text. A
    /// correctly signed challenge can still belong to a different invocation.
    fn check_challenge(
        &self,
        challenge: &DaemonChallengeV1,
        operation: DaemonOperationV1,
        inputs: &[&str],
    ) -> Result<(), DaemonError> {
        challenge.validate()?;
        if challenge.operation != operation
            || usize::try_from(challenge.input_count).ok() != Some(inputs.len())
            || challenge.ordered_request_sha256
                != frankensearch::core::daemon_ordered_request_sha256(operation, inputs)
            || self.attestation.get().is_none_or(|(identity, _)| {
                challenge.expected_connection_fingerprint != identity.fingerprint()
            })
        {
            return Err(DaemonError::UnverifiableRemoteSpace);
        }
        Ok(())
    }

    /// Request daemon shutdown. The exchange closes its owned stream before
    /// releasing it, rather than reacquiring and possibly closing a new stream.
    pub fn shutdown(&self) -> Result<(), DaemonError> {
        match self.send_request(Request::Shutdown)? {
            Response::Shutdown { .. } => Ok(()),
            other => Err(unexpected_response(other)),
        }
    }

    /// Submit a background embedding job to the daemon.
    pub fn submit_embedding_job(&self, config: EmbeddingJobConfig) -> Result<String, DaemonError> {
        let response = self.send_request(Request::SubmitEmbeddingJob {
            db_path: config.db_path,
            index_path: config.index_path,
            two_tier: config.two_tier,
            fast_model: config.fast_model,
            quality_model: config.quality_model,
        })?;
        match response {
            Response::JobSubmitted { job_id, .. } => Ok(job_id),
            other => Err(unexpected_response(other)),
        }
    }

    /// Query the status of embedding jobs for a database.
    pub fn embedding_job_status(&self, db_path: &str) -> Result<EmbeddingJobInfo, DaemonError> {
        let response = self.send_request(Request::EmbeddingJobStatus {
            db_path: db_path.to_string(),
        })?;
        match response {
            Response::JobStatus(info) => Ok(info),
            other => Err(unexpected_response(other)),
        }
    }

    /// Cancel embedding jobs for a database.
    pub fn cancel_embedding_job(
        &self,
        db_path: &str,
        model_id: Option<&str>,
    ) -> Result<usize, DaemonError> {
        let response = self.send_request(Request::CancelEmbeddingJob {
            db_path: db_path.to_string(),
            model_id: model_id.map(|s| s.to_string()),
        })?;
        match response {
            Response::JobCancelled { cancelled, .. } => Ok(cancelled),
            other => Err(unexpected_response(other)),
        }
    }
}

impl DaemonClient for UdsDaemonClient {
    fn id(&self) -> &str {
        "uds-daemon"
    }

    fn is_available(&self) -> bool {
        // Merely constructing a client must not start a daemon. Once a real
        // connection has existed, transport failure must remain recoverable:
        // verified fallback wrappers ask this before they send any request.
        if !self.available.load(Ordering::SeqCst) && !self.ever_connected.load(Ordering::SeqCst) {
            return false;
        }
        if self.has_recent_health() {
            return true;
        }

        // Coalesce health/reconnect probes without queueing callers behind a
        // dead peer. No exchange path acquires this mutex, so holding it while
        // send_request owns its separate connection lock cannot invert locks.
        let Some(mut failed_probe) = self.failed_availability_probe.try_lock() else {
            return false;
        };
        if self.has_recent_health() {
            return true;
        }
        if failed_probe.is_some_and(|last| last.elapsed() < AVAILABILITY_PROBE_INTERVAL) {
            return false;
        }

        // The transport invalidates a failed exchange while it owns the
        // stream. A waiting probe's timeout or a peer's retryable overload
        // must not poison another caller's still-valid shared connection.
        match self.send_request_with_timeout(Request::Health, AVAILABILITY_PROBE_TIMEOUT, None) {
            Ok(Response::Health(status)) if status.ready => {
                *failed_probe = None;
                true
            }
            _ => {
                *failed_probe = Some(Instant::now());
                false
            }
        }
    }

    fn handshake_attested(
        &self,
        challenge: &DaemonChallengeV1,
    ) -> Result<DaemonEmbeddingAttestationV1, DaemonError> {
        self.check_challenge(challenge, DaemonOperationV1::Handshake, &[])?;
        match self.send_request(Request::HandshakeAttested {
            challenge: challenge.clone(),
        })? {
            Response::Attestation(attestation) => Ok(attestation),
            other => Err(unexpected_response(other)),
        }
    }

    fn health_attested(
        &self,
        challenge: &DaemonChallengeV1,
    ) -> Result<DaemonEmbeddingAttestationV1, DaemonError> {
        self.check_challenge(challenge, DaemonOperationV1::Health, &[])?;
        match self.send_request(Request::HealthAttested {
            challenge: challenge.clone(),
        })? {
            Response::Attestation(attestation) => Ok(attestation),
            other => Err(unexpected_response(other)),
        }
    }

    fn embed_attested(
        &self,
        text: &str,
        challenge: &DaemonChallengeV1,
    ) -> Result<AttestedDaemonEmbeddingResponseV1, DaemonError> {
        self.check_challenge(challenge, DaemonOperationV1::Embed, &[text])?;
        match self.send_request(Request::EmbedAttested {
            texts: vec![text.to_string()],
            model: "default".to_string(),
            dims: None,
            challenge: challenge.clone(),
        })? {
            Response::AttestedEmbedding(response) => Ok(response),
            other => Err(unexpected_response(other)),
        }
    }

    fn embed_batch_attested(
        &self,
        texts: &[&str],
        challenge: &DaemonChallengeV1,
    ) -> Result<AttestedDaemonEmbeddingResponseV1, DaemonError> {
        self.check_challenge(challenge, DaemonOperationV1::EmbedBatch, texts)?;
        match self.send_request(Request::EmbedAttested {
            texts: texts.iter().map(|text| (*text).to_string()).collect(),
            model: "default".to_string(),
            dims: None,
            challenge: challenge.clone(),
        })? {
            Response::AttestedEmbedding(response) => Ok(response),
            other => Err(unexpected_response(other)),
        }
    }

    fn rerank_attested(
        &self,
        query: &str,
        documents: &[&str],
        challenge: &DaemonChallengeV1,
    ) -> Result<AttestedDaemonEmbeddingResponseV1, DaemonError> {
        let mut inputs = Vec::with_capacity(documents.len() + 1);
        inputs.push(query);
        inputs.extend_from_slice(documents);
        self.check_challenge(challenge, DaemonOperationV1::Rerank, &inputs)?;
        match self.send_request(Request::RerankAttested {
            query: query.to_string(),
            documents: documents
                .iter()
                .map(|document| (*document).to_string())
                .collect(),
            model: "default".to_string(),
            challenge: challenge.clone(),
        })? {
            Response::AttestedEmbedding(response) => Ok(response),
            other => Err(unexpected_response(other)),
        }
    }

    fn embed(&self, text: &str, request_id: &str) -> Result<Vec<f32>, DaemonError> {
        debug!(
            request_id = request_id,
            text_len = text.len(),
            "Daemon embed request"
        );

        let response = self.send_request(Request::Embed {
            texts: vec![text.to_string()],
            model: "default".to_string(),
            dims: None,
        })?;

        match response {
            Response::Embed(embed) => {
                self.validate_embedder_id(&embed.model)?;
                if embed.embeddings.is_empty() {
                    return Err(DaemonError::Failed("no embeddings returned".to_string()));
                }
                debug!(
                    request_id = request_id,
                    elapsed_ms = embed.elapsed_ms,
                    dimension = embed.embeddings[0].len(),
                    "Daemon embed completed"
                );
                // Safety: We've verified embeddings is not empty above
                embed
                    .embeddings
                    .into_iter()
                    .next()
                    .ok_or_else(|| DaemonError::Failed("embedding unexpectedly empty".to_string()))
            }
            other => Err(unexpected_response(other)),
        }
    }

    fn embed_batch(&self, texts: &[&str], request_id: &str) -> Result<Vec<Vec<f32>>, DaemonError> {
        debug!(
            request_id = request_id,
            batch_size = texts.len(),
            "Daemon embed batch request"
        );

        let response = self.send_request(Request::Embed {
            texts: texts.iter().map(|s| s.to_string()).collect(),
            model: "default".to_string(),
            dims: None,
        })?;

        match response {
            Response::Embed(embed) => {
                self.validate_embedder_id(&embed.model)?;
                if embed.embeddings.len() != texts.len() {
                    return Err(DaemonError::Failed(format!(
                        "embedding count mismatch: expected {}, got {}",
                        texts.len(),
                        embed.embeddings.len()
                    )));
                }
                debug!(
                    request_id = request_id,
                    elapsed_ms = embed.elapsed_ms,
                    batch_size = texts.len(),
                    "Daemon embed batch completed"
                );
                Ok(embed.embeddings)
            }
            other => Err(unexpected_response(other)),
        }
    }

    fn rerank(
        &self,
        query: &str,
        documents: &[&str],
        request_id: &str,
    ) -> Result<Vec<f32>, DaemonError> {
        debug!(
            request_id = request_id,
            query_len = query.len(),
            doc_count = documents.len(),
            "Daemon rerank request"
        );

        let response = self.send_request(Request::Rerank {
            query: query.to_string(),
            documents: documents.iter().map(|s| s.to_string()).collect(),
            model: "default".to_string(),
        })?;

        match response {
            Response::Rerank(rerank) => {
                if rerank.scores.len() != documents.len() {
                    return Err(DaemonError::Failed(format!(
                        "score count mismatch: expected {}, got {}",
                        documents.len(),
                        rerank.scores.len()
                    )));
                }
                debug!(
                    request_id = request_id,
                    elapsed_ms = rerank.elapsed_ms,
                    doc_count = documents.len(),
                    "Daemon rerank completed"
                );
                Ok(rerank.scores)
            }
            other => Err(unexpected_response(other)),
        }
    }
}

/// Gather a read-only, deadline-bounded daemon observation for status/doctor.
/// No auto-spawn and no stale-artifact cleanup occurs on this path. A slow
/// connect or liveness request yields a truthful `unresponsive` diagnostic with
/// the already-collected lock/socket metadata still present.
pub fn probe_daemon_runtime(
    data_dir: &Path,
    timeout: Duration,
) -> crate::daemon_runtime_state::DaemonRuntimeDiagnostic {
    let mut config = DaemonClientConfig::from_env();
    if dotenvy::var("CASS_DAEMON_SOCKET").is_err() {
        config.socket_path = daemon_socket_path_for_data_dir(data_dir);
    }
    config.auto_spawn = false;
    config.data_dir = Some(data_dir.to_path_buf());
    config.connect_timeout = timeout;
    // The caller's receive deadline is the authoritative hard bound. Keep the
    // worker's socket timeout longer so the two clocks cannot race and turn a
    // deadline breach nondeterministically into a ghost-process response.
    config.request_timeout = timeout.saturating_mul(2);
    probe_daemon_runtime_with_config(data_dir, config, timeout)
}

fn probe_daemon_runtime_with_config(
    data_dir: &Path,
    config: DaemonClientConfig,
    timeout: Duration,
) -> crate::daemon_runtime_state::DaemonRuntimeDiagnostic {
    use crate::daemon_runtime_state::{DaemonRuntimeDiagnostic, DaemonRuntimeObservation};

    let socket_path = config.socket_path.clone();
    let run_lock_path = daemon_run_lock_path(&socket_path);
    let socket_present = std::fs::symlink_metadata(&socket_path).is_ok();
    let run_lock_present = std::fs::symlink_metadata(&run_lock_path).is_ok();
    let lock_metadata = read_daemon_run_lock_metadata(&run_lock_path);
    let run_lock_acquirable = probe_run_lock_acquirable(&run_lock_path);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    let mut observation = DaemonRuntimeObservation {
        socket_path: Some(socket_path.display().to_string()),
        data_dir: Some(data_dir.display().to_string()),
        run_lock_present,
        run_lock_acquirable,
        socket_present,
        daemon_generation: lock_metadata.and_then(|metadata| metadata.generation),
        published_generation: published_lexical_generation(data_dir),
        owner_pid: lock_metadata.map(|metadata| metadata.pid),
        last_heartbeat_unix_ms: lock_metadata.map(|metadata| metadata.heartbeat_unix_ms),
        last_heartbeat_age_ms: lock_metadata
            .map(|metadata| now_ms.saturating_sub(metadata.heartbeat_unix_ms)),
        ..Default::default()
    };

    if !socket_present {
        observation.socket_connectable = Some(false);
        return DaemonRuntimeDiagnostic::from_observation(observation);
    }

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let spawn = std::thread::Builder::new()
        .name("cass-daemon-runtime-probe".to_string())
        .spawn(move || {
            let client = UdsDaemonClient::new(config);
            let result = match client.connect() {
                Ok(()) => match client.health() {
                    Ok(_) => RuntimeProbeSocketResult {
                        socket_connectable: true,
                        responded_to_ping: true,
                        connect_error: None,
                    },
                    Err(error) => RuntimeProbeSocketResult {
                        socket_connectable: true,
                        responded_to_ping: false,
                        connect_error: Some(error.to_string()),
                    },
                },
                Err(error) => RuntimeProbeSocketResult {
                    socket_connectable: false,
                    responded_to_ping: false,
                    connect_error: Some(error.to_string()),
                },
            };
            let _ = tx.send(result);
        });

    if let Err(error) = spawn {
        observation.probe_incomplete = true;
        observation.connect_error = Some(format!("failed to start bounded daemon probe: {error}"));
        return DaemonRuntimeDiagnostic::from_observation(observation);
    }

    match rx.recv_timeout(timeout) {
        Ok(result) => {
            observation.socket_connectable = Some(result.socket_connectable);
            observation.responded_to_ping = result
                .socket_connectable
                .then_some(result.responded_to_ping);
            observation.connect_error = result.connect_error;
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            observation.socket_connectable = None;
            observation.responded_to_ping = None;
            observation.connect_timed_out = true;
            observation.connect_error = Some(format!(
                "daemon liveness probe exceeded {} ms",
                timeout.as_millis()
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            observation.probe_incomplete = true;
            observation.connect_error =
                Some("daemon liveness probe worker disconnected".to_string());
        }
    }

    DaemonRuntimeDiagnostic::from_observation(observation)
}

fn read_daemon_run_lock_metadata(path: &Path) -> Option<DaemonRunLockMetadata> {
    const MAX_RUN_LOCK_METADATA_BYTES: u64 = 4 * 1024;

    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_RUN_LOCK_METADATA_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)
        .ok()?
        .take(MAX_RUN_LOCK_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RUN_LOCK_METADATA_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn probe_run_lock_acquirable(path: &Path) -> Option<bool> {
    if std::fs::symlink_metadata(path)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let file = std::fs::OpenOptions::new().read(true).open(path).ok()?;
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = fs2::FileExt::unlock(&file);
            Some(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Some(false),
        Err(_) => None,
    }
}

fn remove_stale_daemon_socket(socket_path: &std::path::Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::FileTypeExt;

    match std::fs::symlink_metadata(socket_path) {
        Ok(metadata) if metadata.file_type().is_socket() || metadata.file_type().is_symlink() => {
            std::fs::remove_file(socket_path).map_err(|error| {
                DaemonError::Unavailable(format!(
                    "failed to remove stale daemon socket {}: {}",
                    socket_path.display(),
                    error
                ))
            })
        }
        Ok(metadata) => Err(DaemonError::Unavailable(format!(
            "refusing to remove non-socket daemon path {} (file type: {:?})",
            socket_path.display(),
            metadata.file_type()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DaemonError::Unavailable(format!(
            "failed to inspect daemon socket path {}: {}",
            socket_path.display(),
            error
        ))),
    }
}

/// Connect to an existing daemon or spawn a new one.
pub fn connect_or_spawn() -> Result<Arc<UdsDaemonClient>, DaemonError> {
    let client = UdsDaemonClient::with_defaults();
    client.connect()?;
    Ok(Arc::new(client))
}

/// Connect to an existing daemon or spawn one, requiring embeddings from the
/// model that owns the caller's vector index.
pub fn connect_or_spawn_for_embedder(
    expected_embedder_id: &str,
    data_dir: &Path,
) -> Result<Arc<UdsDaemonClient>, DaemonError> {
    let mut config = DaemonClientConfig::from_env();
    if dotenvy::var("CASS_DAEMON_SOCKET").is_err() {
        config.socket_path = daemon_socket_path_for_data_dir(data_dir);
    }
    config.expected_embedder_id = Some(expected_embedder_id.to_string());
    config.data_dir = Some(data_dir.to_path_buf());
    let client = UdsDaemonClient::new(config);
    client.connect()?;
    Ok(Arc::new(client))
}

/// Try to connect to an existing daemon without spawning.
pub fn try_connect() -> Option<Arc<UdsDaemonClient>> {
    let mut config = DaemonClientConfig::from_env();
    config.auto_spawn = false;
    let client = UdsDaemonClient::new(config);
    match client.connect() {
        Ok(()) => Some(Arc::new(client)),
        Err(_) => None,
    }
}

/// Try the default socket associated with one data directory without
/// spawning. This keeps independent CASS archives and attestation authorities
/// from sharing an ambiguous per-user endpoint.
pub fn try_connect_for_data_dir(data_dir: &Path) -> Option<Arc<UdsDaemonClient>> {
    let mut config = DaemonClientConfig::from_env();
    if dotenvy::var("CASS_DAEMON_SOCKET").is_err() {
        config.socket_path = daemon_socket_path_for_data_dir(data_dir);
    }
    config.auto_spawn = false;
    config.data_dir = Some(data_dir.to_path_buf());
    let client = UdsDaemonClient::new(config);
    match client.connect() {
        Ok(()) => Some(Arc::new(client)),
        Err(_) => None,
    }
}

/// Try an existing daemon without spawning and require embeddings from the
/// model that owns the caller's vector index.
pub fn try_connect_for_embedder(
    expected_embedder_id: &str,
    data_dir: &Path,
) -> Option<Arc<UdsDaemonClient>> {
    let mut config = DaemonClientConfig::from_env();
    if dotenvy::var("CASS_DAEMON_SOCKET").is_err() {
        config.socket_path = daemon_socket_path_for_data_dir(data_dir);
    }
    config.auto_spawn = false;
    config.expected_embedder_id = Some(expected_embedder_id.to_string());
    config.data_dir = Some(data_dir.to_path_buf());
    let client = UdsDaemonClient::new(config);
    match client.connect() {
        Ok(()) => Some(Arc::new(client)),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frankensearch::{
        DAEMON_CONNECTION_IDENTITY_SCHEMA_V1, DaemonChallengeV1, DaemonConnectionIdentityV1,
        DaemonEmbeddingAttestationV1, DaemonFallbackEmbedder, DaemonOperationV1, DaemonRetryConfig,
        Embedder as _, HashAlgorithm, HashEmbedder, ModelCategory, SyncEmbed as _,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn test_error(message: impl Into<String>) -> Box<dyn std::error::Error> {
        std::io::Error::other(message.into()).into()
    }

    #[test]
    fn gh409_attested_uds_channel_serves_verified_vectors_without_local_inference() -> TestResult {
        let data_dir = tempfile::tempdir()?;
        let socket_path = data_dir.path().join("logical-semantic.sock");
        let (authority, generation) =
            crate::daemon::initialize_daemon_attestation_authority(data_dir.path())?;
        let hash = HashEmbedder::new(3, HashAlgorithm::FnvModular);
        let connection = DaemonConnectionIdentityV1 {
            schema_version: DAEMON_CONNECTION_IDENTITY_SCHEMA_V1,
            endpoint_fingerprint: daemon_socket_endpoint_fingerprint(&socket_path),
            executable_fingerprint: "22".repeat(32),
            protocol_revision: DAEMON_ATTESTATION_PROTOCOL_REVISION.to_string(),
            key_id: authority.key_id().to_string(),
            generation,
            embedding_identity: hash.identity()?.clone(),
            model_category: ModelCategory::HashEmbedder,
        };
        connection.validate()?;

        let (client_stream, mut server_stream) = UnixStream::pair()?;
        let server_connection = connection.clone();
        let server = std::thread::spawn(
            move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                for step in 0..4 {
                    let mut len = [0_u8; 4];
                    server_stream.read_exact(&mut len)?;
                    let mut payload = vec![0_u8; u32::from_be_bytes(len) as usize];
                    server_stream.read_exact(&mut payload)?;
                    let request = decode_message::<Request>(&payload)?;
                    let response = match (step, request.payload) {
                        (0, Request::ConnectionIdentity) => {
                            Response::ConnectionIdentity(server_connection.clone())
                        }
                        (1, Request::HandshakeAttested { challenge }) => {
                            let expected = DaemonChallengeV1::for_inputs(
                                challenge.request_nonce.clone(),
                                DaemonOperationV1::Handshake,
                                &[],
                                &server_connection,
                            )?;
                            if expected != challenge {
                                return Err(
                                    std::io::Error::other("handshake challenge mismatch").into()
                                );
                            }
                            let mut attestation = DaemonEmbeddingAttestationV1::unsigned(
                                challenge,
                                server_connection.clone(),
                                &[],
                            )?;
                            attestation.sign_hmac_sha256(authority.secret())?;
                            Response::Attestation(attestation)
                        }
                        (2, Request::HealthAttested { challenge }) => {
                            let expected = DaemonChallengeV1::for_inputs(
                                challenge.request_nonce.clone(),
                                DaemonOperationV1::Health,
                                &[],
                                &server_connection,
                            )?;
                            if expected != challenge {
                                return Err(
                                    std::io::Error::other("health challenge mismatch").into()
                                );
                            }
                            let mut attestation = DaemonEmbeddingAttestationV1::unsigned(
                                challenge,
                                server_connection.clone(),
                                &[],
                            )?;
                            attestation.sign_hmac_sha256(authority.secret())?;
                            Response::Attestation(attestation)
                        }
                        (
                            3,
                            Request::EmbedAttested {
                                texts, challenge, ..
                            },
                        ) => {
                            let input_refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                            let expected = DaemonChallengeV1::for_inputs(
                                challenge.request_nonce.clone(),
                                DaemonOperationV1::Embed,
                                &input_refs,
                                &server_connection,
                            )?;
                            if expected != challenge {
                                return Err(
                                    std::io::Error::other("embed challenge mismatch").into()
                                );
                            }
                            Response::AttestedEmbedding(AttestedDaemonEmbeddingResponseV1::signed(
                                challenge,
                                server_connection.clone(),
                                vec![vec![0.25, 0.5, 0.75]],
                                authority.secret(),
                            )?)
                        }
                        _ => {
                            return Err(std::io::Error::other(
                                "unexpected attested request sequence",
                            )
                            .into());
                        }
                    };
                    let framed = FramedMessage::new(request.request_id, response);
                    server_stream.write_all(&encode_message(&framed)?)?;
                }
                Ok(())
            },
        );

        let client = Arc::new(UdsDaemonClient::new(DaemonClientConfig {
            socket_path,
            auto_spawn: false,
            data_dir: Some(data_dir.path().to_path_buf()),
            ..Default::default()
        }));
        *client.connection.lock() = Some(client_stream.into());
        client.available.store(true, Ordering::SeqCst);
        *client.last_health_check.lock() = Some(Instant::now());
        let (candidate, verifier) = client.attestation_channel(data_dir.path())?;
        let daemon: Arc<dyn DaemonClient> = client;
        let verified = DaemonFallbackEmbedder::new_verified(
            daemon,
            None,
            DaemonRetryConfig::default(),
            candidate,
            verifier,
        )?;
        let verified = crate::search::daemon_client::CassVerifiedDaemonEmbedder::new(
            verified,
            "cass-index-id",
            "cass-model-name",
        );
        ensure_eq(
            verified.id(),
            "cass-index-id",
            "CASS operational vector-index identifier",
        )?;
        ensure_eq(
            verified.embed_sync("attested input")?,
            vec![0.25, 0.5, 0.75],
            "verified daemon vector",
        )?;
        server
            .join()
            .map_err(|_| test_error("attested server thread panicked"))?
            .map_err(|error| test_error(error.to_string()))?;
        Ok(())
    }

    #[test]
    fn verified_embedder_recovers_transport_without_admitting_a_changed_generation() -> TestResult {
        use std::os::unix::net::UnixListener;

        // Real transport and authenticated protocol, with a synthetic hash
        // producer. This proves retained-client recovery and admission, not
        // neural inference or retrieval quality.
        // Cover both a replacement at reconnect and drift after a valid
        // reconnect handshake, as well as recovery of the original producer.
        for (changed_at_handshake, change_generation) in
            [(false, false), (true, true), (false, true)]
        {
            let data_dir = tempfile::tempdir()?;
            let socket_path = data_dir.path().join("recovery.sock");
            let listener = UnixListener::bind(&socket_path)?;
            listener.set_nonblocking(true)?;
            let (authority, generation) =
                crate::daemon::initialize_daemon_attestation_authority(data_dir.path())?;
            let hash = HashEmbedder::new(3, HashAlgorithm::FnvModular);
            let connection = DaemonConnectionIdentityV1 {
                schema_version: DAEMON_CONNECTION_IDENTITY_SCHEMA_V1,
                endpoint_fingerprint: daemon_socket_endpoint_fingerprint(&socket_path),
                executable_fingerprint: "22".repeat(32),
                protocol_revision: DAEMON_ATTESTATION_PROTOCOL_REVISION.into(),
                key_id: authority.key_id().into(),
                generation,
                embedding_identity: hash.identity()?.clone(),
                model_category: ModelCategory::HashEmbedder,
            };
            let server = std::thread::spawn(move || -> Result<Vec<String>, String> {
                let run = || -> Result<Vec<String>, Box<dyn std::error::Error>> {
                    let mut nonces = Vec::new();
                    for attempt in 0..2 {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut peer = loop {
                            match listener.accept() {
                                Ok((peer, _)) => break peer,
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::WouldBlock
                                        && Instant::now() < deadline =>
                                {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                Err(error) => return Err(error.into()),
                            }
                        };
                        peer.set_read_timeout(Some(Duration::from_secs(3)))?;
                        peer.set_write_timeout(Some(Duration::from_secs(3)))?;
                        let steps = if attempt == 0 { 5 } else { 3 };
                        for step in 0..steps {
                            let mut prefix = [0; 4];
                            peer.read_exact(&mut prefix)?;
                            let length = u32::from_be_bytes(prefix) as usize;
                            if length > 64 * 1024 {
                                return Err(test_error("oversized recovery fixture request"));
                            }
                            let mut payload = vec![0; length];
                            peer.read_exact(&mut payload)?;
                            let request = decode_message::<Request>(&payload)?;
                            let response = match (attempt, step, request.payload) {
                                (0, 0, Request::ConnectionIdentity) => {
                                    Response::ConnectionIdentity(connection.clone())
                                }
                                (0, 1, Request::Health) | (1, 0, Request::Health) => {
                                    Response::Health(HealthStatus {
                                        uptime_secs: 1,
                                        version: PROTOCOL_VERSION,
                                        ready: true,
                                        memory_bytes: 0,
                                    })
                                }
                                (0, 2, Request::HandshakeAttested { challenge })
                                | (0, 3, Request::HealthAttested { challenge }) => {
                                    let mut proof = DaemonEmbeddingAttestationV1::unsigned(
                                        challenge,
                                        connection.clone(),
                                        &[],
                                    )?;
                                    proof.sign_hmac_sha256(authority.secret())?;
                                    Response::Attestation(proof)
                                }
                                (0, 4, Request::EmbedAttested { challenge, .. }) => {
                                    nonces.push(challenge.request_nonce);
                                    // Exhaust this request's one attempt. The next
                                    // call must recover through is_available().
                                    break;
                                }
                                (1, 1, Request::HandshakeAttested { challenge }) => {
                                    nonces.push(challenge.request_nonce.clone());
                                    let mut actual = connection.clone();
                                    if changed_at_handshake {
                                        actual.generation += 1;
                                    }
                                    let challenge = DaemonChallengeV1::for_inputs(
                                        challenge.request_nonce,
                                        DaemonOperationV1::Handshake,
                                        &[],
                                        &actual,
                                    )?;
                                    let mut proof = DaemonEmbeddingAttestationV1::unsigned(
                                        challenge,
                                        actual,
                                        &[],
                                    )?;
                                    proof.sign_hmac_sha256(authority.secret())?;
                                    Response::Attestation(proof)
                                }
                                (
                                    1,
                                    2,
                                    Request::EmbedAttested {
                                        texts, challenge, ..
                                    },
                                ) => {
                                    nonces.push(challenge.request_nonce.clone());
                                    let mut actual = connection.clone();
                                    if change_generation {
                                        actual.generation += 1;
                                    }
                                    let inputs: Vec<_> = texts.iter().map(String::as_str).collect();
                                    let actual_challenge = DaemonChallengeV1::for_inputs(
                                        challenge.request_nonce,
                                        DaemonOperationV1::Embed,
                                        &inputs,
                                        &actual,
                                    )?;
                                    Response::AttestedEmbedding(
                                        AttestedDaemonEmbeddingResponseV1::signed(
                                            actual_challenge,
                                            actual,
                                            vec![vec![0.25, 0.5, 0.75]],
                                            authority.secret(),
                                        )?,
                                    )
                                }
                                _ => {
                                    return Err(test_error("unexpected recovery request sequence"));
                                }
                            };
                            peer.write_all(&encode_message(&FramedMessage::new(
                                request.request_id,
                                response,
                            ))?)?;
                            if attempt == 1 && step == 1 && changed_at_handshake {
                                ensure(
                                    peer.read(&mut [0])? == 0,
                                    "query reached a replacement producer",
                                )?;
                                break;
                            }
                        }
                    }
                    Ok(nonces)
                };
                run().map_err(|error| error.to_string())
            });

            let client = Arc::new(UdsDaemonClient::new(DaemonClientConfig {
                socket_path,
                auto_spawn: false,
                data_dir: Some(data_dir.path().to_path_buf()),
                request_timeout: Duration::from_secs(2),
                ..Default::default()
            }));
            let (candidate, verifier) = client.attestation_channel(data_dir.path())?;
            let daemon: Arc<dyn DaemonClient> = client.clone();
            let verified = DaemonFallbackEmbedder::new_verified(
                daemon,
                None,
                DaemonRetryConfig {
                    max_attempts: 1,
                    base_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    jitter_pct: 0.0,
                },
                candidate,
                verifier,
            )?;
            ensure(
                verified.embed_sync("interrupted request").is_err(),
                "the interrupted request must not return a vector",
            )?;
            ensure(
                !client.available.load(Ordering::SeqCst),
                "transport failure should invalidate the old stream",
            )?;
            let recovered = verified.embed_sync("subsequent request");
            let nonces = server
                .join()
                .map_err(|_| test_error("recovery server panicked"))?
                .map_err(test_error)?;
            let expected_nonces = if changed_at_handshake { 2 } else { 3 };
            ensure_eq(nonces.len(), expected_nonces, "unexpected wire sequence")?;
            ensure_eq(
                nonces
                    .into_iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                expected_nonces,
                "recovery must use a fresh nonce",
            )?;
            if change_generation {
                ensure(
                    matches!(
                        recovered,
                        Err(frankensearch::SearchError::UnverifiableRemoteSpace { .. })
                    ),
                    "a healthy replacement daemon must not bypass the pinned generation",
                )?;
            } else {
                ensure_eq(
                    recovered?,
                    vec![0.25, 0.5, 0.75],
                    "the retained verified embedder should recover the same producer",
                )?;
            }
        }
        Ok(())
    }

    fn ensure(condition: bool, message: impl Into<String>) -> TestResult {
        if condition {
            Ok(())
        } else {
            Err(test_error(message))
        }
    }

    fn ensure_eq<T>(actual: T, expected: T, message: impl Into<String>) -> TestResult
    where
        T: std::fmt::Debug + PartialEq,
    {
        if actual == expected {
            Ok(())
        } else {
            Err(test_error(format!(
                "{}: expected {expected:?}, got {actual:?}",
                message.into()
            )))
        }
    }

    fn write_test_lock_metadata(path: &Path, generation: Option<u64>) {
        let metadata = DaemonRunLockMetadata {
            pid: std::process::id(),
            heartbeat_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_millis() as u64,
            generation,
        };
        std::fs::write(
            path,
            serde_json::to_vec(&metadata).expect("serialize lock metadata"),
        )
        .expect("write lock metadata");
    }

    fn serve_one_health(listener: std::os::unix::net::UnixListener) {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let mut len = [0_u8; 4];
        stream.read_exact(&mut len).expect("read request length");
        let mut body = vec![0_u8; u32::from_be_bytes(len) as usize];
        stream.read_exact(&mut body).expect("read request body");
        let request = decode_message::<Request>(&body).expect("decode request");
        assert!(matches!(request.payload, Request::Health));
        let response = FramedMessage::new(
            request.request_id,
            Response::Health(HealthStatus {
                uptime_secs: 1,
                version: PROTOCOL_VERSION,
                ready: true,
                memory_bytes: 0,
            }),
        );
        stream
            .write_all(&encode_message(&response).expect("encode response"))
            .expect("write response");
    }

    #[test]
    fn b7tb0_runtime_probe_classifies_stale_socket_then_live_restart_without_archive_mutation() {
        use crate::daemon_runtime_state::DaemonRuntimeState;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("semantic.sock");
        let lock_path = daemon_run_lock_path(&socket_path);
        let stale_listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("bind stale socket fixture");
        drop(stale_listener);
        write_test_lock_metadata(&lock_path, Some(7));

        let config = DaemonClientConfig {
            socket_path: socket_path.clone(),
            auto_spawn: false,
            request_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let stale = probe_daemon_runtime_with_config(
            dir.path(),
            config.clone(),
            Duration::from_millis(100),
        );
        assert_eq!(stale.state, DaemonRuntimeState::StaleSocket);
        assert!(stale.recovery.disposable_runtime_artifact);
        assert_eq!(stale.observation.owner_pid, Some(std::process::id()));
        assert!(stale.observation.last_heartbeat_unix_ms.is_some());

        remove_stale_daemon_socket(&socket_path).expect("reclaim stale runtime socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("bind restarted daemon fixture");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open daemon run lock");
        lock.try_lock_exclusive()
            .expect("hold restarted daemon lock");
        let server = std::thread::spawn(move || serve_one_health(listener));

        let restarted =
            probe_daemon_runtime_with_config(dir.path(), config, Duration::from_millis(250));
        server.join().expect("health responder");
        assert_eq!(restarted.state, DaemonRuntimeState::Ok);
        assert_eq!(restarted.observation.responded_to_ping, Some(true));
        assert!(!restarted.recovery.action_needed);
    }

    #[test]
    fn b7tb0_runtime_probe_returns_partial_unresponsive_diagnostic_at_deadline() {
        use crate::daemon_runtime_state::DaemonRuntimeState;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("slow.sock");
        let lock_path = daemon_run_lock_path(&socket_path);
        let listener =
            std::os::unix::net::UnixListener::bind(&socket_path).expect("bind slow daemon fixture");
        write_test_lock_metadata(&lock_path, None);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open slow daemon lock");
        lock.try_lock_exclusive().expect("hold slow daemon lock");
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let accepted = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept slow probe");
            release_rx.recv().expect("release slow responder");
        });
        let timeout = Duration::from_millis(20);
        let started = Instant::now();
        let diagnostic = probe_daemon_runtime_with_config(
            dir.path(),
            DaemonClientConfig {
                socket_path,
                auto_spawn: false,
                request_timeout: Duration::from_millis(250),
                ..Default::default()
            },
            timeout,
        );
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(diagnostic.state, DaemonRuntimeState::Unresponsive);
        assert!(diagnostic.observation.connect_timed_out);
        assert!(diagnostic.observation.owner_pid.is_some());
        release_tx.send(()).expect("release slow responder");
        accepted.join().expect("slow responder");
    }

    #[test]
    fn test_config_defaults() {
        let config = DaemonClientConfig::default();
        assert!(config.auto_spawn);
        assert_eq!(config.connect_timeout, Duration::from_secs(2));
        assert_eq!(config.request_timeout, Duration::from_secs(30));
    }

    #[test]
    fn test_default_socket_path() {
        let config = DaemonClientConfig::default();
        assert_eq!(
            config.socket_path.parent(),
            Some(std::env::temp_dir().as_path())
        );
        let file_name = config
            .socket_path
            .file_name()
            .expect("default socket path has a filename")
            .to_string_lossy();
        assert!(file_name.starts_with("cass-semantic-daemon-"));
        assert!(file_name.ends_with(".sock"));
    }

    #[test]
    fn test_client_not_available_initially() {
        let config = DaemonClientConfig {
            auto_spawn: false,
            socket_path: PathBuf::from("/tmp/nonexistent-test-socket.sock"),
            ..Default::default()
        };

        let client = UdsDaemonClient::new(config);
        assert!(!client.is_available());
    }

    #[test]
    fn issue_347_embedding_response_model_must_match_the_callers_vector_index() {
        let client = UdsDaemonClient::new(DaemonClientConfig {
            expected_embedder_id: Some("minilm-384".to_string()),
            ..Default::default()
        });

        assert!(client.validate_embedder_id("minilm-384").is_ok());
        let error = client
            .validate_embedder_id("hash-384")
            .expect_err("a hash vector must never enter the MiniLM index");
        assert!(matches!(error, DaemonError::InvalidInput(_)));
        assert!(
            error
                .to_string()
                .contains("does not match the selected embedding profile")
        );
        assert!(!error.to_string().contains("hash-384"));
    }

    #[test]
    fn selected_native_attestation_channel_checks_complete_profile_on_the_wire() -> TestResult {
        use crate::search::fastembed_embedder::FastEmbedder;

        // These are real registered identity contracts over real sockets. No
        // model inference or claim of native output quality is made here.
        for (selected, served, accepted) in [
            ("minilm-384", "minilm", true),
            ("multilingual-minilm-384", "multilingual-minilm", true),
            ("minilm-384", "multilingual-minilm", false),
            ("multilingual-minilm-384", "minilm", false),
        ] {
            let data = tempfile::tempdir()?;
            let socket = data.path().join("identity.sock");
            let (authority, generation) =
                crate::daemon::initialize_daemon_attestation_authority(data.path())?;
            let connection = DaemonConnectionIdentityV1 {
                schema_version: DAEMON_CONNECTION_IDENTITY_SCHEMA_V1,
                endpoint_fingerprint: daemon_socket_endpoint_fingerprint(&socket),
                executable_fingerprint: "22".repeat(32),
                protocol_revision: DAEMON_ATTESTATION_PROTOCOL_REVISION.to_owned(),
                key_id: authority.key_id().to_owned(),
                generation,
                embedding_identity: FastEmbedder::declared_identity_for(served)?,
                model_category: ModelCategory::TransformerEmbedder,
            };
            connection.validate()?;
            let expected = connection.clone();
            let (stream, mut peer) = UnixStream::pair()?;
            let client = UdsDaemonClient::new(DaemonClientConfig {
                socket_path: socket,
                auto_spawn: false,
                expected_embedder_id: Some(selected.to_owned()),
                ..Default::default()
            });
            *client.connection.lock() = Some(stream.into());
            client.available.store(true, Ordering::SeqCst);
            let server = std::thread::spawn(move || -> std::io::Result<()> {
                let mut prefix = [0; 4];
                peer.read_exact(&mut prefix)?;
                let mut body = vec![0; u32::from_be_bytes(prefix) as usize];
                peer.read_exact(&mut body)?;
                let request = decode_message::<Request>(&body).map_err(std::io::Error::other)?;
                assert!(matches!(request.payload, Request::ConnectionIdentity));
                let response = FramedMessage::new(
                    request.request_id,
                    Response::ConnectionIdentity(connection),
                );
                peer.write_all(&encode_message(&response).map_err(std::io::Error::other)?)
            });
            let result = client.attestation_channel(data.path());
            server
                .join()
                .map_err(|_| test_error("identity responder panicked"))??;
            if accepted {
                assert_eq!(result?.0, expected);
            } else {
                assert!(matches!(result, Err(DaemonError::UnverifiableRemoteSpace)));
                assert!(client.connection.lock().is_none());
                assert!(!client.available.load(Ordering::SeqCst));
            }
        }
        Ok(())
    }

    #[test]
    fn selected_native_attestation_rejects_same_model_with_a_different_numeric_producer()
    -> TestResult {
        use crate::search::fastembed_embedder::FastEmbedder;
        use frankensearch::core::generation::QuantizationFormat;
        use frankensearch::embed::model_manifest::ModelArtifactManifestV1;

        let expected = FastEmbedder::declared_identity_for("minilm")?;
        let f32 = ModelArtifactManifestV1::minilm_native_frankentorch_f32()?
            .declared_identity_bundle(QuantizationFormat::F32, "in-memory-f32-v1")?;
        assert_eq!(expected.space.logical_model_id, f32.space.logical_model_id);
        assert_eq!(expected.space.dimension, f32.space.dimension);
        let client = UdsDaemonClient::new(DaemonClientConfig {
            expected_embedder_id: Some("minilm-384".into()),
            ..Default::default()
        });
        let mut connection = DaemonConnectionIdentityV1 {
            schema_version: DAEMON_CONNECTION_IDENTITY_SCHEMA_V1,
            endpoint_fingerprint: daemon_socket_endpoint_fingerprint(&client.config.socket_path),
            executable_fingerprint: "22".repeat(32),
            protocol_revision: DAEMON_ATTESTATION_PROTOCOL_REVISION.to_owned(),
            key_id: "native-profile-test".into(),
            generation: 1,
            embedding_identity: f32,
            model_category: ModelCategory::TransformerEmbedder,
        };
        connection.validate()?;
        assert!(matches!(
            client.validate_attested_identity(&connection),
            Err(DaemonError::UnverifiableRemoteSpace)
        ));
        connection.embedding_identity = expected;
        client.validate_attested_identity(&connection)?;
        let unsupported = UdsDaemonClient::new(DaemonClientConfig {
            expected_embedder_id: Some("unregistered-profile".into()),
            ..Default::default()
        });
        assert!(matches!(
            unsupported.validate_attested_identity(&connection),
            Err(DaemonError::UnverifiableRemoteSpace)
        ));
        Ok(())
    }

    #[test]
    fn validly_signed_wrong_profile_control_response_invalidates_selected_connection() -> TestResult
    {
        let data = tempfile::tempdir()?;
        let client = UdsDaemonClient::new(DaemonClientConfig {
            socket_path: data.path().join("profile.sock"),
            auto_spawn: false,
            expected_embedder_id: Some("minilm-384".into()),
            ..Default::default()
        });
        let (authority, generation) =
            crate::daemon::initialize_daemon_attestation_authority(data.path())?;
        let connection = DaemonConnectionIdentityV1 {
            schema_version: DAEMON_CONNECTION_IDENTITY_SCHEMA_V1,
            endpoint_fingerprint: daemon_socket_endpoint_fingerprint(&client.config.socket_path),
            executable_fingerprint: "22".repeat(32),
            protocol_revision: DAEMON_ATTESTATION_PROTOCOL_REVISION.to_owned(),
            key_id: authority.key_id().to_owned(),
            generation,
            embedding_identity:
                crate::search::fastembed_embedder::FastEmbedder::declared_identity_for(
                    "multilingual-minilm",
                )?,
            model_category: ModelCategory::TransformerEmbedder,
        };
        let mut selected = connection.clone();
        selected.embedding_identity =
            crate::search::fastembed_embedder::FastEmbedder::declared_identity_for("minilm")?;
        client.validate_attested_identity(&selected)?;
        let challenge = DaemonChallengeV1::for_inputs(
            "33".repeat(32),
            DaemonOperationV1::Handshake,
            &[],
            &selected,
        )?;
        let key = load_daemon_attestation_key(data.path())?;
        assert!(client.attestation.set((selected, key)).is_ok());
        let (stream, mut peer) = UnixStream::pair()?;
        peer.set_read_timeout(Some(Duration::from_secs(2)))?;
        *client.connection.lock() = Some(stream.into());
        client.available.store(true, Ordering::SeqCst);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let mut prefix = [0; 4];
            peer.read_exact(&mut prefix)?;
            let mut body = vec![0; u32::from_be_bytes(prefix) as usize];
            peer.read_exact(&mut body)?;
            let request = decode_message::<Request>(&body).map_err(std::io::Error::other)?;
            let Request::HandshakeAttested { challenge } = request.payload else {
                return Err(std::io::Error::other("expected attested handshake"));
            };
            let challenge = DaemonChallengeV1::for_inputs(
                challenge.request_nonce,
                DaemonOperationV1::Handshake,
                &[],
                &connection,
            )
            .map_err(std::io::Error::other)?;
            let mut proof = DaemonEmbeddingAttestationV1::unsigned(challenge, connection, &[])
                .map_err(std::io::Error::other)?;
            proof
                .sign_hmac_sha256(authority.secret())
                .map_err(std::io::Error::other)?;
            let response = FramedMessage::new(request.request_id, Response::Attestation(proof));
            peer.write_all(&encode_message(&response).map_err(std::io::Error::other)?)?;
            assert_eq!(peer.read(&mut [0])?, 0, "refused connection must close");
            Ok(())
        });
        assert!(matches!(
            client.handshake_attested(&challenge),
            Err(DaemonError::UnverifiableRemoteSpace)
        ));
        server
            .join()
            .map_err(|_| test_error("signed responder panicked"))??;
        assert!(client.connection.lock().is_none());
        assert!(!client.available.load(Ordering::SeqCst));
        Ok(())
    }

    #[test]
    fn response_request_id_mismatch_closes_the_untrusted_connection() -> TestResult {
        let (client_stream, mut server_stream) = UnixStream::pair()?;
        let client = UdsDaemonClient::new(DaemonClientConfig {
            auto_spawn: false,
            ..Default::default()
        });
        *client.connection.lock() = Some(client_stream.into());
        client.available.store(true, Ordering::SeqCst);
        *client.last_health_check.lock() = Some(Instant::now());

        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let mut len = [0_u8; 4];
            server_stream.read_exact(&mut len)?;
            let mut payload = vec![0_u8; u32::from_be_bytes(len) as usize];
            server_stream.read_exact(&mut payload)?;
            decode_message::<Request>(&payload).map_err(std::io::Error::other)?;

            let response = FramedMessage::new(
                "private-peer-request-id\u{1b}[31m\n",
                Response::Health(HealthStatus {
                    uptime_secs: 1,
                    version: PROTOCOL_VERSION,
                    ready: true,
                    memory_bytes: 0,
                }),
            );
            let encoded = encode_message(&response).map_err(std::io::Error::other)?;
            server_stream.write_all(&encoded)
        });

        let error = match client.health() {
            Ok(_) => return Err(test_error("mismatched response request ID was accepted")),
            Err(error) => error,
        };
        server
            .join()
            .map_err(|_| test_error("server thread panicked"))??;

        let message = error.to_string();
        ensure(
            matches!(error, DaemonError::Failed(_)),
            "request ID mismatch should be a daemon failure",
        )?;
        ensure(message.contains("expected cass-0"), "missing expected ID")?;
        ensure(
            !message.contains("private-peer-request-id") && !message.contains('\u{1b}'),
            "request ID mismatch echoed peer-controlled text",
        )?;
        ensure(
            client.connection.lock().is_none(),
            "untrusted connection was retained",
        )?;
        ensure(
            !client.available.load(Ordering::SeqCst),
            "untrusted connection remained available",
        )?;
        ensure(
            client.last_health_check.lock().is_none(),
            "cached health survived connection invalidation",
        )
    }

    #[test]
    fn oversized_response_clears_connection_and_cached_availability() -> TestResult {
        const OVERSIZED_RESPONSE_LEN: u32 = 10 * 1024 * 1024 + 1;

        let (client_stream, mut server_stream) = UnixStream::pair()?;
        let client = UdsDaemonClient::new(DaemonClientConfig {
            auto_spawn: false,
            ..Default::default()
        });
        *client.connection.lock() = Some(client_stream.into());
        client.available.store(true, Ordering::SeqCst);
        *client.last_health_check.lock() = Some(Instant::now());

        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let mut len = [0_u8; 4];
            server_stream.read_exact(&mut len)?;
            let mut payload = vec![0_u8; u32::from_be_bytes(len) as usize];
            server_stream.read_exact(&mut payload)?;
            server_stream.write_all(&OVERSIZED_RESPONSE_LEN.to_be_bytes())
        });

        let error = match client.health() {
            Ok(_) => return Err(test_error("oversized response was accepted")),
            Err(error) => error,
        };
        server
            .join()
            .map_err(|_| test_error("server thread panicked"))??;

        ensure(
            matches!(error, DaemonError::Failed(_)),
            "oversized response should be a daemon failure",
        )?;
        ensure(
            error.to_string().contains("response too large"),
            "oversized response error lacked context",
        )?;
        ensure(
            client.connection.lock().is_none(),
            "oversized response connection was retained",
        )?;
        ensure(
            !client.available.load(Ordering::SeqCst),
            "oversized response connection remained available",
        )?;
        ensure(
            client.last_health_check.lock().is_none(),
            "cached health survived an oversized response",
        )
    }

    #[test]
    fn not_ready_health_is_never_cached_as_available() -> TestResult {
        let (client_stream, mut server_stream) = UnixStream::pair()?;
        let client = UdsDaemonClient::new(DaemonClientConfig {
            auto_spawn: false,
            ..Default::default()
        });
        *client.connection.lock() = Some(client_stream.into());
        client.available.store(true, Ordering::SeqCst);

        let server = std::thread::spawn(move || -> std::io::Result<()> {
            for _ in 0..2 {
                let mut len = [0_u8; 4];
                server_stream.read_exact(&mut len)?;
                let mut payload = vec![0_u8; u32::from_be_bytes(len) as usize];
                server_stream.read_exact(&mut payload)?;
                let request = decode_message::<Request>(&payload).map_err(std::io::Error::other)?;
                let response = FramedMessage::new(
                    request.request_id,
                    Response::Health(HealthStatus {
                        uptime_secs: 1,
                        version: PROTOCOL_VERSION,
                        ready: false,
                        memory_bytes: 0,
                    }),
                );
                let encoded = encode_message(&response).map_err(std::io::Error::other)?;
                server_stream.write_all(&encoded)?;
            }
            Ok(())
        });

        ensure(
            !client.is_available(),
            "not-ready daemon reported available",
        )?;
        ensure(
            client.last_health_check.lock().is_none(),
            "not-ready health result was cached",
        )?;
        ensure(
            !client.is_available(),
            "second not-ready health check reported available",
        )?;
        ensure_eq(
            client.request_counter.load(Ordering::SeqCst),
            1,
            "not-ready probes must observe the cooldown",
        )?;
        *client.failed_availability_probe.lock() = Some(
            Instant::now()
                .checked_sub(AVAILABILITY_PROBE_INTERVAL)
                .ok_or_else(|| test_error("clock cannot represent an expired probe"))?,
        );
        ensure(
            !client.is_available(),
            "expired negative cache must recheck the still-not-ready peer",
        )?;
        server
            .join()
            .map_err(|_| test_error("server thread panicked"))??;
        ensure(
            client.last_health_check.lock().is_none(),
            "not-ready health result was cached after repeated probes",
        )
    }

    #[test]
    fn test_request_counter_increments() {
        let client = UdsDaemonClient::with_defaults();
        let first = client.request_counter.fetch_add(1, Ordering::Relaxed);
        let second = client.request_counter.fetch_add(1, Ordering::Relaxed);
        assert_eq!(second, first + 1);
    }

    #[test]
    fn connection_not_established_error_text_is_stable() {
        assert_eq!(
            connection_not_established().to_string(),
            "daemon unavailable: connection not established"
        );
    }

    #[test]
    fn unexpected_response_error_omits_the_peer_payload() {
        assert_eq!(
            unexpected_response(Response::Shutdown {
                message: "private-peer-payload\u{1b}[31m\n".to_string()
            })
            .to_string(),
            "daemon failed: unexpected daemon response type"
        );
    }

    #[test]
    fn test_spawn_guard_lock_path_is_distinct_from_run_lock() {
        let socket = PathBuf::from("/tmp/cass-semantic.sock");
        assert_ne!(
            crate::daemon::daemon_spawn_guard_lock_path(&socket),
            crate::daemon::daemon_run_lock_path(&socket)
        );
        assert_eq!(
            crate::daemon::daemon_spawn_guard_lock_path(&socket),
            PathBuf::from("/tmp/cass-semantic.spawn-guard.lock")
        );
    }

    #[test]
    fn stale_socket_cleanup_refuses_to_remove_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("cass-daemon.sock");
        std::fs::write(&socket_path, b"not a socket").expect("write regular file");

        let err = remove_stale_daemon_socket(&socket_path)
            .expect_err("regular files must not be removed as stale sockets");

        assert!(
            socket_path.exists(),
            "regular file at daemon socket path must be preserved"
        );
        let message = err.to_string();
        assert!(
            message.contains("refusing to remove non-socket daemon path"),
            "error should explain the protected path type; got {message:?}"
        );
    }

    #[test]
    fn stale_socket_cleanup_removes_public_socket_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("cass-daemon.sock");
        let stale_private_socket = dir.path().join(".cass-daemon.sock.runtime/daemon.sock");
        std::os::unix::fs::symlink(&stale_private_socket, &socket_path)
            .expect("create stale daemon public symlink");

        remove_stale_daemon_socket(&socket_path).expect("stale public symlink is removable");

        assert!(
            !socket_path.exists(),
            "stale daemon public symlink should be removed before auto-spawn"
        );
    }
}
