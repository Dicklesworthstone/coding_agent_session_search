/**
 * cass Archive Authentication Module
 *
 * Handles password and QR code authentication for encrypted archives.
 * CSP-safe: No inline event handlers, no eval.
 */

import {
  COI_STATE,
  getCOIState,
  initCOIDetection,
  onServiceWorkerActivated,
} from "./coi-detector.js";
import { closeDatabase } from "./database.js";
import { createStrengthMeter } from "./password-strength.js";
import { SESSION_CONFIG } from "./session.js";
import { getArchiveScopeId, getStorageMode, getStoredMode, initStorage, StorageMode } from "./storage.js";
import { registerServiceWorker } from "./sw-register.js";

// State
let config = null;
let plaintextIntegrity = null;
let plaintextTransfer = null;
let worker = null;
let qrScanner = null;
let strengthMeter = null;
let isUnencryptedArchive = false;
let tofuStatus = { valid: true, isFirstVisit: true };
let unlockInFlight = false;
let decryptInFlight = false;
let lockInFlight = false;
let pendingStorageCleanup = null;
let activeQrScannerSession = 0;
let activeUnlockRequestId = null;
let activeDecryptRequestId = null;
let nextWorkerRequestId = 1;
let activeAppInitToken = 0;
let qrLibraryLoadPromise = null;
let qrScannerTeardownPromise = null;
let activeSessionExpiryTs = 0;
let activeSessionExpiryTimerId = null;
// Retain only key names, never their values. An observed or attempted write
// stays owned by this tab until a read verifies that the key is absent.
const unclearedSessionKeys = new Map([
  [StorageMode.SESSION, new Set()],
  [StorageMode.LOCAL, new Set()],
]);
const MAX_SESSION_TIMER_DELAY_MS = 2_147_483_647;
const MAX_BROWSER_DATABASE_SIZE = 512 * 1024 * 1024;
const ARCHIVE_SCOPE_URL = new URL("./", import.meta.url);
const CRYPTO_WORKER_URL = new URL("crypto_worker.js", ARCHIVE_SCOPE_URL).href;
const QR_SCANNER_LIBRARY_URL = new URL("vendor/html5-qrcode.min.js", ARCHIVE_SCOPE_URL).href;
const LEGACY_SESSION_KEYS = {
  DEK: "cass_session_dek",
  EXPIRY: "cass_session_expiry",
  UNLOCKED: "cass_unlocked",
};
const SESSION_STORAGE_CLEANUP_MESSAGE =
  "This tab is locked, but the browser could not clear every saved session key. " +
  "Clear this site's browser data before reopening the archive.";

// DOM Elements
const elements = {
  authScreen: null,
  appScreen: null,
  passwordInput: null,
  unlockBtn: null,
  togglePassword: null,
  qrBtn: null,
  recoveryKeyBtn: null,
  recoveryKeyForm: null,
  recoveryKeyInput: null,
  recoveryKeySubmit: null,
  qrScanner: null,
  qrReader: null,
  qrCancelBtn: null,
  fingerprintValue: null,
  fingerprintHelp: null,
  fingerprintTooltip: null,
  authError: null,
  authProgress: null,
  progressFill: null,
  progressText: null,
  lockBtn: null,
};

/**
 * Initialize the authentication module
 */
async function init() {
  // Cache DOM elements
  cacheElements();

  // Set up event listeners
  setupEventListeners();

  // The storage module starts in memory mode. Load its saved preference before
  // authentication tries to restore a session; viewer initialization is later.
  try {
    await initStorage();
  } catch (error) {
    showError("Could not load your archive settings. Reload this page to try again.");
    console.error("Storage settings initialization failed:", error);
    disableForm();
    return;
  }

  // Load configuration
  try {
    const metadata = await loadArchiveMetadata();
    config = metadata.config;
    plaintextIntegrity = metadata.plaintextIntegrity;
    tofuStatus = await displayFingerprint(metadata.manifest, config);
  } catch (error) {
    config = null;
    plaintextIntegrity = null;
    clearStoredSession();
    disableForm();
    showError("Archive verification failed. Reload the page or obtain a fresh copy of the archive.");
    console.error("Config load error:", error);
    return;
  }

  if (config?.encrypted === false) {
    clearStoredSession();
    window.cassSession = null;
    setupUnencryptedMode();
    enableForm();
    return;
  }

  // Initialize crypto worker
  // Note: Using classic worker (not module) because crypto_worker.js uses importScripts()
  try {
    initializeCryptoWorker();
  } catch (error) {
    showError("Failed to initialize decryption worker. Your browser may not support Web Workers.");
    console.error("Worker init error:", error);
    disableForm();
    return;
  }

  // Check for existing session
  checkExistingSession();

  // Initialize password strength meter
  if (elements.passwordInput && elements.strengthMeter) {
    strengthMeter = createStrengthMeter(elements.passwordInput, {
      meterContainer: elements.strengthMeter,
      labelElement: elements.strengthLabel,
      suggestionsList: elements.strengthSuggestions,
    });
  }

  // Enable form
  elements.unlockBtn.disabled = false;
  elements.passwordInput.disabled = false;
}

/**
 * Cache DOM element references
 */
function cacheElements() {
  elements.authScreen = document.getElementById("auth-screen");
  elements.appScreen = document.getElementById("app-screen");
  elements.passwordInput = document.getElementById("password");
  elements.unlockBtn = document.getElementById("unlock-btn");
  elements.togglePassword = document.getElementById("toggle-password");
  elements.qrBtn = document.getElementById("qr-btn");
  elements.recoveryKeyBtn = document.getElementById("recovery-key-btn");
  elements.recoveryKeyForm = document.getElementById("recovery-key-form");
  elements.recoveryKeyInput = document.getElementById("recovery-key-input");
  elements.recoveryKeySubmit = document.getElementById("recovery-key-submit");
  elements.qrScanner = document.getElementById("qr-scanner");
  elements.qrReader = document.getElementById("qr-reader");
  elements.qrCancelBtn = document.getElementById("qr-cancel-btn");
  elements.fingerprintValue = document.getElementById("fingerprint-value");
  elements.fingerprintHelp = document.getElementById("fingerprint-help");
  elements.fingerprintTooltip = document.getElementById("fingerprint-tooltip");
  elements.authError = document.getElementById("auth-error");
  elements.authProgress = document.getElementById("auth-progress");
  elements.progressFill = elements.authProgress?.querySelector(".progress-fill");
  elements.progressText = elements.authProgress?.querySelector(".progress-text");
  elements.lockBtn = document.getElementById("lock-btn");
  elements.strengthMeter = document.getElementById("strength-meter");
  elements.strengthLabel = document.getElementById("strength-label");
  elements.strengthSuggestions = document.getElementById("strength-suggestions");
}

/**
 * Set up event listeners (CSP-safe, no inline handlers)
 */
function setupEventListeners() {
  // Password unlock: use form submit as the single entry point.
  // Separate click/keypress handlers can fire duplicate unlock requests.
  document.getElementById("auth-form")?.addEventListener("submit", handleUnlockClick);

  // Toggle password visibility
  elements.togglePassword?.addEventListener("click", togglePasswordVisibility);

  // QR scanner
  elements.qrBtn?.addEventListener("click", openQrScanner);
  elements.qrCancelBtn?.addEventListener("click", closeQrScanner);

  // Typed recovery key (the text `cass pages key add-recovery` prints)
  elements.recoveryKeyBtn?.addEventListener("click", toggleRecoveryKeyForm);
  elements.recoveryKeyForm?.addEventListener("submit", handleRecoveryKeySubmit);

  // Fingerprint help tooltip
  elements.fingerprintHelp?.addEventListener("click", toggleFingerprintTooltip);

  // Lock button (re-lock archive)
  elements.lockBtn?.addEventListener("click", handleLockButtonClick);
  window.addEventListener("cass:lock", handleExternalLockEvent);
  window.addEventListener("cass:session-mode-change", (event) => {
    const mode = event?.detail?.mode;
    if (mode === StorageMode.MEMORY) {
      if (!clearStoredSession().cleared) {
        void recoverFromAppInitFailure(
          SESSION_STORAGE_CLEANUP_MESSAGE,
          new Error("Session storage cleanup failed"),
        );
      }
      return;
    }

    if (window.cassSession?.dek) {
      persistSession(window.cassSession.dek, activeSessionExpiryTs);
    }
  });

  // Escape key to close QR scanner
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !elements.qrScanner?.classList.contains("hidden")) {
      void closeQrScanner();
    }
  });

  document.addEventListener("visibilitychange", handleSessionVisibilityChange);
}

function allocateWorkerRequestId() {
  const requestId = nextWorkerRequestId;
  nextWorkerRequestId += 1;
  return requestId;
}

function initializeCryptoWorker() {
  const nextWorker = new Worker(CRYPTO_WORKER_URL);
  nextWorker.onmessage = handleWorkerMessage;
  nextWorker.onerror = handleWorkerError;
  worker = nextWorker;
}

function terminateCryptoWorker() {
  const previousWorker = worker;
  worker = null;
  if (previousWorker) {
    previousWorker.onmessage = null;
    previousWorker.onerror = null;
    previousWorker.terminate();
  }
}

/**
 * Terminate the current worker before creating its replacement. Worker
 * termination is the hard cancellation boundary for in-flight KDF and
 * decryption work; a queued CLEAR_KEYS message cannot provide that guarantee.
 */
function resetCryptoWorker() {
  terminateCryptoWorker();

  if (isUnencryptedArchive) {
    return true;
  }

  try {
    initializeCryptoWorker();
    return true;
  } catch (error) {
    console.error("Crypto worker reinitialization failed:", error);
    return false;
  }
}

function cancelPlaintextTransfer() {
  const transfer = plaintextTransfer;
  plaintextTransfer = null;
  transfer?.abort();
}

function beginAppInitAttempt() {
  cancelPlaintextTransfer();
  activeAppInitToken += 1;
  return activeAppInitToken;
}

function isCurrentAppInitToken(token) {
  return token === activeAppInitToken;
}

function invalidateAppInitAttempt() {
  cancelPlaintextTransfer();
  activeAppInitToken += 1;
}

function beginQrScannerSession() {
  activeQrScannerSession += 1;
  return activeQrScannerSession;
}

function invalidateQrScannerSession() {
  activeQrScannerSession += 1;
}

function isCurrentQrScannerSession(sessionToken) {
  return sessionToken === activeQrScannerSession;
}

function clearActiveSessionExpiryTimer() {
  if (activeSessionExpiryTimerId !== null) {
    clearTimeout(activeSessionExpiryTimerId);
    activeSessionExpiryTimerId = null;
  }
}

function clearActiveSessionExpiry() {
  clearActiveSessionExpiryTimer();
  activeSessionExpiryTs = 0;
}

async function expireActiveSession() {
  if (!window.cassSession?.dek) {
    clearActiveSessionExpiry();
    return;
  }

  await lockArchive({
    broadcast: true,
    action: "expired",
    errorMessage: "Your session expired. Please unlock the archive again.",
  });
}

function scheduleActiveSessionExpiry(expiryTs) {
  clearActiveSessionExpiryTimer();

  const remainingMs = expiryTs - Date.now();
  if (
    !Number.isSafeInteger(expiryTs) ||
    remainingMs <= 0 ||
    remainingMs > MAX_SESSION_TIMER_DELAY_MS
  ) {
    activeSessionExpiryTs = 0;
    throw new RangeError("Session expiry is outside the safe browser timer range");
  }

  activeSessionExpiryTs = expiryTs;
  try {
    activeSessionExpiryTimerId = window.setTimeout(() => {
      activeSessionExpiryTimerId = null;
      void expireActiveSession();
    }, remainingMs);
  } catch (error) {
    activeSessionExpiryTs = 0;
    throw error;
  }
}

function handleSessionVisibilityChange() {
  if (document.hidden || activeSessionExpiryTs <= 0) {
    return;
  }

  if (Date.now() >= activeSessionExpiryTs) {
    void expireActiveSession();
    return;
  }

  scheduleActiveSessionExpiry(activeSessionExpiryTs);
}

function broadcastAuthLock(action = "lock") {
  window.dispatchEvent(
    new CustomEvent("cass:lock", {
      detail: {
        action,
        source: "auth",
      },
    }),
  );
}

function isCurrentWorkerMessage(type, requestId) {
  const hasRequestId = requestId !== null && requestId !== undefined;

  switch (type) {
    case "UNLOCK_SUCCESS":
    case "UNLOCK_FAILED":
      return hasRequestId && requestId === activeUnlockRequestId;
    case "DECRYPT_SUCCESS":
    case "DECRYPT_FAILED":
    case "DB_READY":
      return hasRequestId && requestId === activeDecryptRequestId;
    case "PROGRESS":
      return (
        hasRequestId &&
        (requestId === activeUnlockRequestId || requestId === activeDecryptRequestId)
      );
    default:
      return true;
  }
}

// Bound decoded JSON before parsing, including responses without Content-Length.
async function readMetadata(response, limit, filename) {
  if (response.status !== 200 || !response.body?.getReader) {
    throw new Error(`Could not read ${filename} (HTTP ${response.status})`);
  }
  const reader = response.body.getReader();
  let bytes = new Uint8Array(0);
  let used = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      const required = used + value.byteLength;
      if (required > limit) throw new Error(`${filename} exceeds the browser metadata limit`);
      if (required > bytes.length) {
        const grown = new Uint8Array(Math.min(limit, Math.max(required, 4096, bytes.length * 2)));
        grown.set(bytes.subarray(0, used));
        bytes = grown;
      }
      bytes.set(value, used);
      used = required;
    }
  } catch (error) {
    void reader.cancel().catch(() => {});
    throw error;
  } finally {
    reader.releaseLock();
  }
  const content = bytes.subarray(0, used);
  return { content, value: JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(content)) };
}

function integrityEntry(manifest, path) {
  const entry = manifest?.files?.[path];
  if (manifest?.version !== 1 || !Object.hasOwn(manifest.files ?? {}, path) ||
      !Number.isSafeInteger(entry?.size) || entry.size < 0 ||
      typeof entry.sha256 !== "string" || !/^[0-9a-f]{64}$/.test(entry.sha256)) {
    throw new Error(`Missing or invalid integrity record for ${path}`);
  }
  return entry;
}

async function verifyArchiveBytes(bytes, entry, path) {
  if (bytes.byteLength !== entry.size) throw new Error(`Size mismatch for ${path}`);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  if (Array.from(digest, byte => byte.toString(16).padStart(2, "0")).join("") !== entry.sha256) {
    throw new Error(`SHA-256 mismatch for ${path}`);
  }
}

async function loadArchiveMetadata() {
  const raw = await readMetadata(await fetch(new URL("config.json", ARCHIVE_SCOPE_URL)),
    8 * 1024 * 1024, "config.json");
  const response = await fetch(new URL("integrity.json", ARCHIVE_SCOPE_URL));
  // Older standalone archives can lack a manifest. Only an explicit absence
  // selects their existing config-based fingerprint.
  if (response.status === 404) {
    return { config: raw.value, plaintextIntegrity: null, manifest: null };
  }
  const { value: manifest } = await readMetadata(response, 32 * 1024 * 1024, "integrity.json");
  await verifyArchiveBytes(raw.content, integrityEntry(manifest, "config.json"), "config.json");
  let plaintextIntegrity = null;
  if (raw.value?.encrypted === false) {
    const relative = unencryptedPayloadPath(raw.value).slice(2);
    plaintextIntegrity = integrityEntry(manifest, relative);
    if (plaintextIntegrity.size !== raw.value.payload?.size_bytes) {
      throw new Error(`Conflicting payload size for ${relative}`);
    }
  }
  return { config: raw.value, plaintextIntegrity, manifest };
}

function getSessionKeys() {
  const scopeId = getArchiveScopeId();
  return {
    DEK: `cass_session_dek_${scopeId}`,
    EXPIRY: `cass_session_expiry_${scopeId}`,
    UNLOCKED: `cass_unlocked_${scopeId}`,
  };
}

function getTofuKey() {
  // Scope TOFU to the archive location, not the archive's self-declared export_id.
  // Otherwise a full archive swap at the same URL looks like a first visit.
  return `cass_fingerprint_v2_${getArchiveScopeId()}`;
}

/**
 * Display integrity fingerprint with TOFU verification
 */
async function displayFingerprint(manifest, config) {
  // Older viewers pinned JSON.stringify(manifest) and displayed colon-separated
  // bytes. Honor a matching stored pin once when upgrading the same bundle.
  const legacyFingerprint = await computeFingerprint(JSON.stringify(manifest ?? config));
  const fingerprint = manifest ? await ownerFingerprint(manifest) : legacyFingerprint;
  elements.fingerprintValue.textContent = fingerprint;
  const result = await verifyTofu(fingerprint, getTofuKey(), legacyFingerprint);
  displayTofuStatus(result);
  return result;
}

// Match the CLI's compute_fingerprint exactly: UTF-8 path order, path bytes
// followed by the ASCII hex digest, and the first eight digest bytes in hex.
// UTF-16 sorting would disagree with Rust for some non-ASCII filenames.
async function ownerFingerprint(manifest) {
  const encoder = new TextEncoder();
  let length = 0;
  const entries = Object.keys(manifest.files).map(path => {
    const { sha256 } = integrityEntry(manifest, path);
    const name = encoder.encode(path);
    length += name.length + sha256.length;
    return { name, sha256 };
  });
  entries.sort((a, b) => {
    const end = Math.min(a.name.length, b.name.length);
    for (let i = 0; i < end; i++) {
      if (a.name[i] !== b.name[i]) return a.name[i] - b.name[i];
    }
    return a.name.length - b.name.length;
  });
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const { name, sha256 } of entries) {
    bytes.set(name, offset);
    offset += name.length;
    encoder.encodeInto(sha256, bytes.subarray(offset));
    offset += sha256.length;
  }
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  return Array.from(digest.subarray(0, 8), byte => byte.toString(16).padStart(2, "0")).join("");
}

function setupUnencryptedMode() {
  isUnencryptedArchive = true;

  const subtitle = document.querySelector(".auth-header .subtitle");
  if (subtitle) {
    subtitle.textContent = "This archive is NOT encrypted. Anyone with access can read it.";
  }

  if (elements.passwordInput) {
    elements.passwordInput.required = false;
  }

  const passwordGroup = elements.passwordInput?.closest(".form-group");
  passwordGroup?.classList.add("hidden");

  const divider = document.querySelector(".auth-form .divider");
  divider?.classList.add("hidden");

  elements.qrBtn?.classList.add("hidden");
  elements.recoveryKeyBtn?.classList.add("hidden");
  elements.recoveryKeyForm?.classList.add("hidden");
  elements.togglePassword?.classList.add("hidden");

  if (elements.unlockBtn) {
    const label = elements.unlockBtn.querySelector(".btn-text");
    if (label) {
      label.textContent = "Open Archive";
    }
  }

  const warning = document.createElement("div");
  warning.className = "tofu-warning-banner";

  const warningContent = document.createElement("div");
  warningContent.className = "tofu-warning-content";

  const warningTitle = document.createElement("strong");
  warningTitle.textContent = "Unencrypted archive";
  warningContent.appendChild(warningTitle);

  const warningBody = document.createElement("p");
  warningBody.textContent =
    "This export was generated WITHOUT encryption. Treat it as public data.";
  warningContent.appendChild(warningBody);

  warning.appendChild(warningContent);

  const authForm = document.querySelector(".auth-form");
  if (authForm) {
    authForm.parentNode.insertBefore(warning, authForm);
  } else {
    elements.authScreen?.appendChild(warning);
  }
}

/**
 * Verify fingerprint using TOFU (Trust On First Use)
 * Returns: { valid: true, isFirstVisit: boolean } or { valid: false, reason: string, previousFingerprint: string }
 */
async function verifyTofu(currentFingerprint, storageKey, legacyFingerprint = null) {
  try {
    const storedFingerprint = localStorage.getItem(storageKey);

    if (!storedFingerprint) {
      // First visit - store fingerprint
      localStorage.setItem(storageKey, currentFingerprint);
      return { valid: true, isFirstVisit: true };
    }

    if (storedFingerprint !== currentFingerprint && storedFingerprint === legacyFingerprint) {
      localStorage.setItem(storageKey, currentFingerprint);
      if (localStorage.getItem(storageKey) !== currentFingerprint) {
        return { valid: false, reason: "TOFU_UNAVAILABLE" };
      }
      return { valid: true, isFirstVisit: false };
    }

    if (storedFingerprint === currentFingerprint) {
      // Fingerprint matches - all good
      return { valid: true, isFirstVisit: false };
    }

    // Fingerprint changed - TOFU violation!
    return {
      valid: false,
      reason: "TOFU_VIOLATION",
      previousFingerprint: storedFingerprint,
      currentFingerprint: currentFingerprint,
    };
  } catch (e) {
    // Manual unlock remains available when persistent identity cannot be checked.
    console.warn("TOFU check unavailable:", e);
    return { valid: false, reason: "TOFU_UNAVAILABLE" };
  }
}

/**
 * Display TOFU verification status
 */
function displayTofuStatus(result) {
  const helpElement = elements.fingerprintHelp;
  if (!helpElement) return;

  if (!result.valid && result.reason === "TOFU_VIOLATION") {
    // Show warning for fingerprint change
    helpElement.classList.add("tofu-warning");
    helpElement.textContent = "⚠️";
    helpElement.title =
      "SECURITY WARNING: Archive fingerprint has changed since your last visit!\n" +
      `Previous: ${result.previousFingerprint}\n` +
      `Current: ${result.currentFingerprint}\n\n` +
      "If you did not expect this change, DO NOT enter your password.";

    // Also show a visible warning
    showTofuWarning(result);
  } else if (!result.valid) {
    helpElement.title = "Fingerprint history is unavailable in this browser";
  } else if (result.isFirstVisit) {
    helpElement.title = "First visit - fingerprint stored for future verification";
  } else {
    helpElement.classList.add("tofu-verified");
    helpElement.title = "Fingerprint verified - matches previous visit";
  }
}

/**
 * Show TOFU violation warning banner
 */
function showTofuWarning(result) {
  // Create warning element if it doesn't exist
  let warning = document.getElementById("tofu-warning");
  if (!warning) {
    warning = document.createElement("div");
    warning.id = "tofu-warning";
    warning.className = "tofu-warning-banner";

    // Build DOM structure (without fingerprints to avoid XSS)
    warning.innerHTML = `
            <div class="tofu-warning-content">
                <strong>⚠️ Security Warning</strong>
                <p>The archive fingerprint has changed since your last visit.</p>
                <p class="tofu-fingerprints">
                    <span>Previous: <code id="tofu-prev-fp"></code></span>
                    <span>Current: <code id="tofu-curr-fp"></code></span>
                </p>
                <p>If you did not expect this change, <strong>DO NOT enter your password</strong>.</p>
                <div class="tofu-actions">
                    <button type="button" id="tofu-accept-btn" class="tofu-accept">I trust this change</button>
                    <button type="button" id="tofu-dismiss-btn" class="tofu-dismiss">Dismiss warning</button>
                </div>
            </div>
        `;

    // Set fingerprints safely using textContent (defense-in-depth)
    warning.querySelector("#tofu-prev-fp").textContent = result.previousFingerprint;
    warning.querySelector("#tofu-curr-fp").textContent = result.currentFingerprint;

    // Insert before auth form
    const authForm = document.querySelector(".auth-form");
    if (authForm) {
      authForm.parentNode.insertBefore(warning, authForm);
    } else {
      elements.authScreen?.appendChild(warning);
    }

    // Add event listeners
    document.getElementById("tofu-accept-btn")?.addEventListener("click", () => {
      if (acceptNewFingerprint(result.currentFingerprint)) warning.remove();
    });

    document.getElementById("tofu-dismiss-btn")?.addEventListener("click", () => {
      warning.remove();
    });
  }
}

/**
 * Accept new fingerprint (user acknowledges the change)
 */
function acceptNewFingerprint(newFingerprint) {
  if (tofuStatus?.currentFingerprint !== newFingerprint) return false;
  const tofuKey = getTofuKey();
  try {
    localStorage.setItem(tofuKey, newFingerprint);
    if (localStorage.getItem(tofuKey) !== newFingerprint) throw new Error("Fingerprint was not saved");
    tofuStatus = { valid: true, isFirstVisit: false };
    hideError();

    // Update UI
    const helpElement = elements.fingerprintHelp;
    if (helpElement) {
      helpElement.classList.remove("tofu-warning");
      helpElement.classList.add("tofu-verified");
      helpElement.title = "Fingerprint updated - new fingerprint stored";
    }
    return true;
  } catch (e) {
    console.warn("Failed to store new fingerprint:", e);
    showError("Could not save the accepted fingerprint.");
    return false;
  }
}

function canOpenArchive() {
  if (!config) return false;
  if (tofuStatus?.reason === "TOFU_VIOLATION") {
    showTofuWarning(tofuStatus);
    showError("The archive fingerprint changed. Verify it and accept the change before opening.");
    return false;
  }
  return true;
}

/**
 * Compute SHA-256 fingerprint of data
 */
async function computeFingerprint(data) {
  const encoder = new TextEncoder();
  const dataBytes = encoder.encode(data);
  const hashBuffer = await crypto.subtle.digest("SHA-256", dataBytes);
  const hashArray = new Uint8Array(hashBuffer);
  return formatFingerprint(hashArray.slice(0, 8));
}

/**
 * Format bytes as colon-separated hex fingerprint
 */
function formatFingerprint(bytes) {
  return Array.from(bytes)
    .map((b) => b.toString(16).padStart(2, "0"))
    .join(":");
}

/**
 * Handle unlock button click
 */
async function handleUnlockClick(event) {
  if (event) {
    event.preventDefault();
  }

  if (!canOpenArchive() || lockInFlight || unlockInFlight || decryptInFlight) {
    return;
  }

  if (isUnencryptedArchive) {
    await transitionToAppUnencrypted();
    return;
  }

  const password = elements.passwordInput.value;

  if (password.length === 0) {
    showError("Please enter a password");
    elements.passwordInput.focus();
    return;
  }

  if (!worker) {
    showError("Decryption worker not initialized");
    return;
  }

  hideError();
  showProgress("Deriving key...");
  disableForm();
  unlockInFlight = true;
  activeUnlockRequestId = allocateWorkerRequestId();

  // Send unlock request to worker
  worker.postMessage({
    type: "UNLOCK_PASSWORD",
    password: password,
    config: config,
    requestId: activeUnlockRequestId,
  });
}

/**
 * Toggle password visibility
 */
function togglePasswordVisibility() {
  const input = elements.passwordInput;
  const icon = elements.togglePassword.querySelector(".eye-icon");

  if (input.type === "password") {
    input.type = "text";
    icon.textContent = "🙈";
  } else {
    input.type = "password";
    icon.textContent = "👁";
  }
}

/**
 * Toggle fingerprint tooltip
 */
function toggleFingerprintTooltip() {
  elements.fingerprintTooltip?.classList.toggle("hidden");
}

/**
 * Open QR code scanner
 */
async function openQrScanner() {
  if (!canOpenArchive() || lockInFlight) {
    return;
  }
  const initToken = activeAppInitToken;
  await waitForQrScannerTeardown();
  if (lockInFlight || !isCurrentAppInitToken(initToken)) {
    return;
  }
  if (qrScanner && !elements.qrScanner?.classList.contains("hidden")) {
    return;
  }
  const sessionToken = beginQrScannerSession();
  elements.qrScanner.classList.remove("hidden");

  try {
    await loadQrScannerLibrary();
  } catch (error) {
    showError("Failed to load QR scanner library");
    await closeQrScanner();
    return;
  }

  if (
    !isCurrentQrScannerSession(sessionToken) ||
    elements.qrScanner?.classList.contains("hidden")
  ) {
    return;
  }

  try {
    const scanner = new window.Html5Qrcode("qr-reader");
    qrScanner = scanner;
    await scanner.start(
      { facingMode: "environment" },
      { fps: 10, qrbox: { width: 250, height: 250 } },
      (decodedText) => {
        if (isCurrentQrScannerSession(sessionToken) && qrScanner === scanner) {
          handleQrSuccess(decodedText);
        }
      },
      handleQrError,
    );
    if (
      !isCurrentQrScannerSession(sessionToken) ||
      elements.qrScanner?.classList.contains("hidden")
    ) {
      await finalizeQrScannerClose(scanner);
      return;
    }
  } catch (error) {
    console.error("QR scanner error:", error);
    if (error.name === "NotAllowedError") {
      showError("Camera permission denied. Please allow camera access to scan QR codes.");
    } else {
      showError("Failed to start camera. Please enter password manually.");
    }
    await closeQrScanner();
  }
}

/**
 * Close QR code scanner
 */
async function closeQrScanner() {
  invalidateQrScannerSession();
  const scanner = qrScanner;
  qrScanner = null;
  elements.qrScanner.classList.add("hidden");
  let teardown = finalizeQrScannerClose(scanner);
  teardown = teardown.finally(() => {
    if (qrScannerTeardownPromise === teardown) {
      qrScannerTeardownPromise = null;
    }
  });
  qrScannerTeardownPromise = teardown;
  await teardown;
}

/**
 * Handle successful QR code scan
 */
function handleQrSuccess(decodedText) {
  if (lockInFlight || unlockInFlight || decryptInFlight) {
    return;
  }

  void closeQrScanner();
  unlockWithRecoveryText(decodedText, "Deriving key from QR...");
}

/**
 * Unlock with recovery text from a QR scan or typed by the user: the JSON
 * payload the QR carries, or the bare secret `cass pages key add-recovery`
 * prints. Both reach the worker's UNLOCK_RECOVERY path unchanged.
 */
function unlockWithRecoveryText(text, progressText) {
  if (!worker || !canOpenArchive() || lockInFlight || unlockInFlight || decryptInFlight) {
    return;
  }
  hideError();
  showProgress(progressText);
  disableForm();
  unlockInFlight = true;
  activeUnlockRequestId = allocateWorkerRequestId();

  // Try to parse as JSON recovery data, or use raw text as recovery secret
  let recoverySecret;
  try {
    const data = JSON.parse(text);
    recoverySecret = data.recovery_secret || data.secret || text;
  } catch {
    recoverySecret = text;
  }

  // Send unlock request to worker
  worker.postMessage({
    type: "UNLOCK_RECOVERY",
    recoverySecret: recoverySecret,
    config: config,
    requestId: activeUnlockRequestId,
  });
}

/**
 * Show or hide the typed recovery-key form
 */
function toggleRecoveryKeyForm() {
  const form = elements.recoveryKeyForm;
  if (!form) {
    return;
  }
  const opening = form.classList.contains("hidden");
  form.classList.toggle("hidden", !opening);
  elements.recoveryKeyBtn?.setAttribute("aria-expanded", String(opening));
  if (opening) {
    elements.recoveryKeyInput?.focus();
  }
}

/**
 * Unlock with a typed recovery key
 */
function handleRecoveryKeySubmit(event) {
  event.preventDefault();
  if (lockInFlight || unlockInFlight || decryptInFlight) {
    return;
  }
  const input = elements.recoveryKeyInput;
  const recoveryText = input?.value.trim() ?? "";
  if (!recoveryText) {
    showError("Enter the recovery key");
    return;
  }
  // The secret leaves the DOM as soon as it is handed to the worker.
  input.value = "";
  unlockWithRecoveryText(recoveryText, "Deriving key from recovery key...");
}

/**
 * Handle QR code scan error (called continuously during scanning)
 */
function handleQrError(error) {
  // Ignore "QR code not found" errors during scanning
  if (!error?.includes?.("QR code parse")) {
    console.debug("QR scan:", error);
  }
}

/**
 * Handle messages from crypto worker
 */
function handleWorkerMessage(event) {
  const payload = event?.data && typeof event.data === "object" ? event.data : null;
  if (!payload || typeof payload.type !== "string" || payload.type.length === 0) {
    console.warn("Ignoring malformed worker message payload");
    void handleWorkerError(new Error("Malformed worker response"));
    return;
  }

  const { type, ...data } = payload;

  if (!isCurrentWorkerMessage(type, data.requestId)) {
    console.debug("Ignoring stale worker message:", type, data.requestId);
    return;
  }

  switch (type) {
    case "UNLOCK_SUCCESS":
      handleUnlockSuccess(data);
      break;

    case "UNLOCK_FAILED":
      handleUnlockFailed(data);
      break;

    case "PROGRESS":
      updateProgress(data.phase, data.percent);
      break;

    case "DECRYPT_SUCCESS":
      void handleDecryptSuccess(data).catch((error) => {
        void handleWorkerError(error);
      });
      break;

    case "DECRYPT_FAILED":
      handleDecryptFailed(data);
      break;

    case "DB_READY":
      handleDatabaseReady(data);
      break;

    case "WORKER_ERROR":
      void handleWorkerError(new Error(data.error || "Worker error"));
      break;

    default:
      console.warn("Unknown worker message type:", type);
      void handleWorkerError(new Error(`Unknown worker message type: ${type}`));
  }
}

/**
 * Handle worker errors
 */
async function handleWorkerError(error) {
  console.error("Worker error:", error);
  const hadActiveSession = decryptInFlight || unlockInFlight || !!window.cassSession?.dek;
  invalidateAppInitAttempt();
  const failureToken = activeAppInitToken;
  lockInFlight = true;
  // Do not automatically recreate a worker which has crashed: a missing or
  // invalid script would otherwise create an unbounded crash/restart loop.
  terminateCryptoWorker();
  unlockInFlight = false;
  decryptInFlight = false;
  activeUnlockRequestId = null;
  activeDecryptRequestId = null;
  clearActiveSessionExpiry();
  const sessionStorageCleared = clearStoredSession().cleared;
  window.cassSession = null;
  if (elements.passwordInput) {
    elements.passwordInput.value = "";
  }
  if (elements.recoveryKeyInput) {
    elements.recoveryKeyInput.value = "";
  }
  hideProgress();
  disableForm();
  elements.appScreen.classList.add("hidden");
  elements.authScreen.classList.remove("hidden");
  closeLiveDatabase(failureToken);
  if (hadActiveSession) {
    broadcastAuthLock("lock");
  }
  showError(sessionStorageCleared
    ? "The decryption worker stopped unexpectedly. Reload this page to try again."
    : SESSION_STORAGE_CLEANUP_MESSAGE);
  void closeQrScanner();
}

/**
 * Handle successful unlock
 */
function handleUnlockSuccess(data) {
  unlockInFlight = false;
  activeUnlockRequestId = null;
  hideProgress();
  if (elements.passwordInput) {
    elements.passwordInput.value = "";
  }

  // Store session key in memory
  window.cassSession = {
    dek: data.dek,
    config: config,
  };

  // Persist session based on selected storage mode
  if (!persistSession(data.dek)) {
    return;
  }

  // Transition to app
  transitionToApp();
}

/**
 * Handle failed unlock
 */
function handleUnlockFailed(data) {
  unlockInFlight = false;
  activeUnlockRequestId = null;
  hideProgress();
  enableForm();

  const message = data.error || "Incorrect password or invalid recovery code";
  showError(message);

  // Clear password field
  elements.passwordInput.value = "";
  elements.passwordInput.focus();
}

/**
 * Handle successful decryption
 */
async function handleDecryptSuccess(data) {
  const initToken = activeAppInitToken;
  let dbBytes = null;
  updateProgress("Database decrypted", 100);

  if (!data?.dbBytes) {
    await recoverFromAppInitFailure(
      "Decryption did not return a database payload",
      new Error("Missing database payload"),
      initToken,
    );
    return;
  }

  try {
    if (data.dbBytes instanceof ArrayBuffer) {
      dbBytes = new Uint8Array(data.dbBytes);
    } else if (ArrayBuffer.isView(data.dbBytes)) {
      dbBytes = new Uint8Array(
        data.dbBytes.buffer,
        data.dbBytes.byteOffset,
        data.dbBytes.byteLength,
      );
    } else {
      throw new Error("Invalid database payload");
    }
    const dbModule = await import("./database.js");
    if (!isCurrentAppInitToken(initToken)) {
      return;
    }
    await dbModule.initDatabase(dbBytes);
    if (!isCurrentAppInitToken(initToken)) {
      return;
    }
    const stats = dbModule.getStatistics();
    if (!isCurrentAppInitToken(initToken)) {
      return;
    }
    window.dispatchEvent(
      new CustomEvent("cass:db-ready", {
        detail: {
          conversationCount: stats.conversations || 0,
          messageCount: stats.messages || 0,
        },
      }),
    );
    if (!isCurrentAppInitToken(initToken)) {
      return;
    }
    decryptInFlight = false;
    activeDecryptRequestId = null;
  } catch (error) {
    if (!isCurrentAppInitToken(initToken)) {
      return;
    }
    await recoverFromAppInitFailure("Failed to initialize database", error, initToken);
  } finally {
    // database.js consumes and wipes accepted views; retain an auth-side
    // defense for failures before that module takes ownership.
    dbBytes?.fill(0);
  }
}

/**
 * Handle failed decryption
 */
function handleDecryptFailed(data) {
  void lockArchive({ broadcast: true, errorMessage: `Decryption failed: ${data.error}` });
}

/**
 * Handle database ready
 */
function handleDatabaseReady(data) {
  decryptInFlight = false;
  activeDecryptRequestId = null;
  hideProgress();
  // The viewer.js module will handle database queries
  window.dispatchEvent(new CustomEvent("cass:db-ready", { detail: data }));
}

async function recoverFromAppInitFailure(message, error, initToken = activeAppInitToken) {
  if (!isCurrentAppInitToken(initToken)) {
    return;
  }
  console.error(message, error);
  await lockArchive({ broadcast: true, errorMessage: message });
}

/**
 * Transition from auth screen to app screen
 */
function transitionToApp() {
  if (lockInFlight || decryptInFlight) {
    return;
  }

  const appInitToken = beginAppInitAttempt();
  decryptInFlight = true;
  activeDecryptRequestId = allocateWorkerRequestId();
  elements.authScreen.classList.add("hidden");
  elements.appScreen.classList.remove("hidden");

  // Start decryption and database loading
  try {
    worker.postMessage({
      type: "DECRYPT_DATABASE",
      dek: window.cassSession.dek,
      config: config,
      requestId: activeDecryptRequestId,
    });
  } catch (error) {
    void recoverFromAppInitFailure("Failed to start archive decryption", error, appInitToken);
    return;
  }

  // Load viewer module
  void loadViewerModule(appInitToken).catch((error) => {
    void recoverFromAppInitFailure("Failed to load archive viewer", error, appInitToken);
  });
}

async function transitionToAppUnencrypted() {
  if (lockInFlight || decryptInFlight) {
    return;
  }

  const appInitToken = beginAppInitAttempt();
  decryptInFlight = true;
  hideError();
  disableForm();

  elements.authScreen.classList.add("hidden");
  elements.appScreen.classList.remove("hidden");

  try {
    await loadViewerModule(appInitToken);
  } catch (error) {
    await recoverFromAppInitFailure("Failed to load archive viewer", error, appInitToken);
    return;
  }

  try {
    const didLoad = await loadUnencryptedDatabase(appInitToken);
    if (!didLoad || !isCurrentAppInitToken(appInitToken)) {
      return;
    }
    decryptInFlight = false;
  } catch (error) {
    await recoverFromAppInitFailure("Failed to load unencrypted database", error, appInitToken);
  }
}

async function loadUnencryptedDatabase(initToken = activeAppInitToken) {
  const payloadPath = getUnencryptedPayloadPath();
  const expectedSize = getUnencryptedPayloadSize();
  if (!isCurrentAppInitToken(initToken)) return false;
  cancelPlaintextTransfer();
  const transfer = new AbortController();
  plaintextTransfer = transfer;
  const { signal } = transfer;
  let dbBytes;
  let dbModule;
  const wipe = () => dbBytes?.fill(0);
  signal.addEventListener("abort", wipe, { once: true });
  try {
    const response = await fetch(new URL(payloadPath, ARCHIVE_SCOPE_URL), { cache: "no-store", signal });
    if (response.status !== 200) throw new Error(`Failed to load database: ${response.status}`);
    dbBytes = await readResponseBytesExact(response, expectedSize, "Unencrypted database", signal);
    if (signal.aborted || !isCurrentAppInitToken(initToken)) return false;
    if (plaintextIntegrity) await verifyArchiveBytes(dbBytes, plaintextIntegrity, payloadPath);
    if (signal.aborted || !isCurrentAppInitToken(initToken)) return false;
    dbModule = await import("./database.js");
    if (signal.aborted || !isCurrentAppInitToken(initToken)) return false;
    await dbModule.initDatabase(dbBytes);
    if (signal.aborted) return false;
  } catch (error) {
    if (signal.aborted) return false;
    throw error;
  } finally {
    signal.removeEventListener("abort", wipe);
    wipe();
    if (plaintextTransfer === transfer) plaintextTransfer = null;
  }
  if (!isCurrentAppInitToken(initToken)) {
    return false;
  }

  const stats = dbModule.getStatistics();
  window.dispatchEvent(
    new CustomEvent("cass:db-ready", {
      detail: {
        conversationCount: stats.conversations || 0,
        messageCount: stats.messages || 0,
      },
    }),
  );
  return true;
}

function getUnencryptedPayloadSize() {
  const sizeBytes = config?.payload?.size_bytes;
  if (!Number.isSafeInteger(sizeBytes) || sizeBytes <= 0) {
    throw new Error("Unencrypted payload size_bytes must be a positive safe integer");
  }
  if (sizeBytes > MAX_BROWSER_DATABASE_SIZE) {
    throw new Error(
      `Unencrypted database exceeds the ${MAX_BROWSER_DATABASE_SIZE}-byte browser limit`,
    );
  }
  return sizeBytes;
}

async function readResponseBytesExact(response, expectedSize, label, signal) {
  signal?.throwIfAborted();
  if (!Number.isSafeInteger(expectedSize) || expectedSize <= 0) {
    throw new Error(`${label} has an invalid expected size`);
  }
  if (expectedSize > MAX_BROWSER_DATABASE_SIZE) {
    throw new Error(`${label} exceeds the ${MAX_BROWSER_DATABASE_SIZE}-byte browser limit`);
  }

  const contentLengthHeader = response.headers?.get?.("content-length");
  if (contentLengthHeader !== null && contentLengthHeader !== undefined) {
    if (!/^\d+$/.test(contentLengthHeader)) {
      throw new Error(`${label} returned an invalid Content-Length header`);
    }
    const contentLength = Number(contentLengthHeader);
    if (!Number.isSafeInteger(contentLength) || contentLength > MAX_BROWSER_DATABASE_SIZE) {
      throw new Error(`${label} exceeds the ${MAX_BROWSER_DATABASE_SIZE}-byte browser limit`);
    }
    // Fetch transparently decodes content-encoded responses, so compare an
    // identity response here and always compare the streamed body below.
    const contentEncoding = response.headers?.get?.("content-encoding");
    if (!contentEncoding && contentLength !== expectedSize) {
      throw new Error(
        `${label} size mismatch: received ${contentLength}, expected ${expectedSize}`,
      );
    }
  }

  if (!response.body?.getReader) {
    throw new Error(`${label} cannot be read safely without streaming response support`);
  }

  const reader = response.body.getReader();
  let bytes = null;
  let totalLength = 0;
  const cancel = () => {
    bytes?.fill(0);
    // Cancellation of a stuck transport must not delay revocation.
    void reader.cancel().catch(() => {});
  };
  signal?.addEventListener("abort", cancel, { once: true });
  try {
    bytes = new Uint8Array(expectedSize);
    while (true) {
      const { done, value } = await reader.read();
      if (signal?.aborted) {
        if (value instanceof Uint8Array) value.fill(0);
        signal.throwIfAborted();
      }
      if (done) break;
      if (!(value instanceof Uint8Array)) {
        throw new Error(`${label} returned an invalid response chunk`);
      }
      try {
        const nextLength = totalLength + value.byteLength;
        if (
          !Number.isSafeInteger(nextLength) ||
          nextLength > expectedSize ||
          nextLength > MAX_BROWSER_DATABASE_SIZE
        ) {
          throw new Error(`${label} exceeds its declared ${expectedSize}-byte size`);
        }
        bytes.set(value, totalLength);
        totalLength = nextLength;
      } finally {
        value.fill(0);
      }
    }

    if (totalLength !== expectedSize) {
      throw new Error(`${label} size mismatch: received ${totalLength}, expected ${expectedSize}`);
    }

    return bytes;
  } catch (error) {
    bytes?.fill(0);
    if (!signal?.aborted) void reader.cancel(error?.message || String(error)).catch(() => {});
    throw error;
  } finally {
    signal?.removeEventListener("abort", cancel);
    reader.releaseLock?.();
  }
}

function getUnencryptedPayloadPath() {
  return unencryptedPayloadPath(config);
}

function unencryptedPayloadPath(archive) {
  const rawPath = archive?.payload?.path;
  if (typeof rawPath === "string" && rawPath.trim().length > 0) {
    return normalizeUnencryptedPayloadPath(rawPath);
  }
  return "./payload/data.db";
}

function normalizeUnencryptedPayloadPath(rawPath) {
  const trimmed = rawPath.trim();
  if (!trimmed) {
    throw new Error("Unencrypted payload path cannot be empty");
  }
  if (trimmed.startsWith("/") || trimmed.startsWith("\\") || /^[A-Za-z]:[\\/]/.test(trimmed)) {
    throw new Error("Unencrypted payload path must be relative");
  }
  if (
    trimmed.includes("?") ||
    trimmed.includes("#") ||
    trimmed.includes("\\") ||
    trimmed.includes("%")
  ) {
    throw new Error("Unencrypted payload path contains invalid characters");
  }

  let normalized = trimmed;
  while (normalized.startsWith("./")) {
    normalized = normalized.slice(2);
  }

  const segments = normalized.split("/");
  if (segments.length < 2) {
    throw new Error("Unencrypted payload path must reference a file under payload/");
  }

  const safeSegments = [];
  for (const segment of segments) {
    if (!segment || segment === "." || segment === "..") {
      throw new Error("Unencrypted payload path contains traversal segments");
    }

    let decodedSegment;
    try {
      decodedSegment = decodeURIComponent(segment);
    } catch (error) {
      throw new Error("Unencrypted payload path contains invalid escapes");
    }

    if (
      decodedSegment === "." ||
      decodedSegment === ".." ||
      decodedSegment.includes("/") ||
      decodedSegment.includes("\\") ||
      decodedSegment.includes("\0")
    ) {
      throw new Error("Unencrypted payload path contains invalid encoded segments");
    }

    safeSegments.push(segment);
  }

  if (safeSegments[0] !== "payload") {
    throw new Error("Unencrypted payload path must reside under payload/");
  }

  return `./${safeSegments.join("/")}`;
}

/**
 * Handle lock button click from the app header.
 */
function handleLockButtonClick(event) {
  if (event) {
    event.preventDefault();
  }
  void lockArchive({ broadcast: true, action: "lock" });
}

/**
 * Handle lock requests emitted by other modules.
 */
function handleExternalLockEvent(event) {
  if (event?.detail?.source === "auth") {
    return;
  }
  if (event?.detail?.source === "viewer" && event.detail.storageCleanup) {
    pendingStorageCleanup = event.detail.storageCleanup;
  }
  void lockArchive({
    broadcast: false,
    action: event?.detail?.action || "lock",
  });
}

/**
 * Best-effort close of the decrypted browser database before re-locking.
 */
function closeLiveDatabase(initToken = activeAppInitToken) {
  try {
    // An obsolete cleanup must not close a database opened by a later unlock.
    if (isCurrentAppInitToken(initToken)) {
      closeDatabase();
    }
  } catch (error) {
    console.warn("Failed to close live database during lock:", error);
  }
}

/**
 * Lock the archive (return to auth screen)
 */
async function lockArchive(options = {}) {
  const { broadcast = false, action = "lock", errorMessage = null } = options;
  invalidateAppInitAttempt();
  const lockToken = activeAppInitToken;
  lockInFlight = true;
  const workerReady = resetCryptoWorker();
  unlockInFlight = false;
  decryptInFlight = false;
  activeUnlockRequestId = null;
  activeDecryptRequestId = null;
  clearActiveSessionExpiry();

  // Clear session
  window.cassSession = null;
  const sessionStorageCleared = clearStoredSession().cleared;
  elements.passwordInput.value = "";
  if (elements.recoveryKeyInput) {
    elements.recoveryKeyInput.value = "";
  }

  // Hide plaintext and cancel retained viewers/clipboard/attachment work before
  // yielding. Camera teardown can stall indefinitely and is not a lock fence.
  elements.appScreen.classList.add("hidden");
  elements.authScreen.classList.remove("hidden");
  disableForm();
  hideProgress();
  if (!sessionStorageCleared) {
    showError(errorMessage && errorMessage !== SESSION_STORAGE_CLEANUP_MESSAGE
      ? `${errorMessage} ${SESSION_STORAGE_CLEANUP_MESSAGE}`
      : SESSION_STORAGE_CLEANUP_MESSAGE);
  } else if (errorMessage) {
    showError(errorMessage);
  } else {
    hideError();
  }

  // database.js loads WASM lazily, so its close operation is available even
  // before viewer startup. This invalidates an in-flight initialization too.
  closeLiveDatabase(lockToken);
  if (broadcast) {
    broadcastAuthLock(action);
  }

  // A stuck camera cannot prevent the database fence or the visible lock state.
  void closeQrScanner();
  if (pendingStorageCleanup) {
    // Keys and plaintext have already been dropped. Keep the form locked
    // until this archive's settings operation finishes touching storage.
    const pending = pendingStorageCleanup;
    showProgress("Clearing stored archive data...");
    await pending;
    if (pending === pendingStorageCleanup) pendingStorageCleanup = null;
  }
  if (!isCurrentAppInitToken(lockToken)) {
    return;
  }
  hideProgress();
  lockInFlight = false;

  // Reset form
  if (workerReady) {
    enableForm();
  } else {
    disableForm();
    showError(sessionStorageCleared
      ? "The decryption worker could not be restarted. Reload this page to try again."
      : SESSION_STORAGE_CLEANUP_MESSAGE);
  }
}

async function loadQrScannerLibrary() {
  if (window.Html5Qrcode) {
    return;
  }
  if (qrLibraryLoadPromise) {
    await qrLibraryLoadPromise;
    return;
  }

  qrLibraryLoadPromise = new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = QR_SCANNER_LIBRARY_URL;
    script.onload = () => {
      qrLibraryLoadPromise = null;
      resolve();
    };
    script.onerror = (error) => {
      qrLibraryLoadPromise = null;
      script.remove();
      reject(error);
    };
    document.head.appendChild(script);
  });

  await qrLibraryLoadPromise;
}

async function waitForQrScannerTeardown() {
  if (qrScannerTeardownPromise) {
    await qrScannerTeardownPromise;
  }
}

async function finalizeQrScannerClose(scanner) {
  if (scanner) {
    try {
      await scanner.stop();
    } catch (error) {
      // Ignore stop errors
    }
    try {
      await scanner.clear();
    } catch (error) {
      // Ignore clear errors
    }
  }
  if (qrScanner === scanner) {
    qrScanner = null;
  }
  elements.qrReader?.replaceChildren();
}

/**
 * Check for existing session on page load
 */
function checkExistingSession() {
  if (!tofuStatus?.valid || tofuStatus.isFirstVisit) {
    clearStoredSession();
    return;
  }

  const restored = restoreSession();
  if (restored) {
    transitionToApp();
  }
}

function getPreferredSessionMode() {
  const currentMode = getStorageMode();
  if (
    currentMode === StorageMode.MEMORY ||
    currentMode === StorageMode.SESSION ||
    currentMode === StorageMode.LOCAL
  ) {
    return currentMode;
  }

  const savedMode = getStoredMode();
  if (
    savedMode === StorageMode.MEMORY ||
    savedMode === StorageMode.SESSION ||
    savedMode === StorageMode.LOCAL
  ) {
    return savedMode;
  }
  return StorageMode.MEMORY;
}

function getSessionStorage(mode) {
  try {
    if (mode === StorageMode.SESSION) {
      return sessionStorage;
    }
    if (mode === StorageMode.LOCAL) {
      return localStorage;
    }
  } catch (e) {
    // Ignore
  }
  return null;
}

function persistSession(dekBase64, expiryTs = activeSessionExpiryTs) {
  // Zero is the first-unlock sentinel. An expired/invalid existing deadline
  // must not silently turn a storage-mode change into a fresh four-hour grant.
  const expiry = expiryTs === 0 ? Date.now() + SESSION_CONFIG.DEFAULT_DURATION_MS : expiryTs;
  try {
    scheduleActiveSessionExpiry(expiry);
  } catch (error) {
    void recoverFromAppInitFailure("Failed to establish a valid archive session", error);
    return false;
  }

  const mode = getPreferredSessionMode();
  // Remove stale copies from previously selected backends before persisting.
  const cleanup = clearStoredSession();
  // A fresh memory-only session needs no browser storage. Disabled storage is
  // still unverified, not empty; it must block admission if this tab observed
  // or attempted to retain a credential there, or if persistence was selected.
  if (!cleanup.cleared && (mode !== StorageMode.MEMORY || cleanup.knownResidue)) {
    void recoverFromAppInitFailure(
      SESSION_STORAGE_CLEANUP_MESSAGE,
      new Error("Session storage cleanup failed"),
    );
    return false;
  }

  const storage = getSessionStorage(mode);
  if (!storage) {
    if (mode === StorageMode.MEMORY) return true;
    void recoverFromAppInitFailure(
      "The browser could not save the archive session. Allow browser storage and unlock again.",
      new Error("Selected session storage is unavailable"),
    );
    return false;
  }

  const sessionKeys = getSessionKeys();
  try {
    // The unlock marker is the commit point. Do not leave a reusable key
    // behind an old deadline or report persistence if a backend ignores writes.
    for (const [key, value] of [
      [sessionKeys.EXPIRY, expiry.toString()],
      [sessionKeys.DEK, dekBase64],
      [sessionKeys.UNLOCKED, "true"],
    ]) {
      unclearedSessionKeys.get(mode).add(key);
      storage.setItem(key, value);
      if (storage.getItem(key) !== value) {
        throw new Error("Session storage write could not be verified");
      }
    }
  } catch (error) {
    void recoverFromAppInitFailure(
      "The browser could not save the archive session. Free browser storage and unlock again.",
      error,
    );
    return false;
  }
  return true;
}

function restoreSession() {
  const mode = getPreferredSessionMode();
  const storage = getSessionStorage(mode);
  if (!storage || !config) {
    clearStoredSession();
    return false;
  }

  try {
    const sessionKeys = getSessionKeys();
    const unlocked = readStoredSessionValue(storage, mode, sessionKeys.UNLOCKED);
    const dekStored = readStoredSessionValue(storage, mode, sessionKeys.DEK);
    const storedExpiry = readStoredSessionValue(storage, mode, sessionKeys.EXPIRY);
    const expiry =
      typeof storedExpiry === "string" && /^[1-9][0-9]*$/.test(storedExpiry)
        ? Number(storedExpiry)
        : NaN;

    if (unlocked !== "true" || !dekStored || !Number.isSafeInteger(expiry)) {
      throw new Error("Persisted session is missing a valid expiry");
    }

    // Admit the deadline (including timer creation) before publishing its key.
    scheduleActiveSessionExpiry(expiry);
    window.cassSession = {
      dek: dekStored,
      config: config,
    };
    return true;
  } catch (e) {
    clearActiveSessionExpiry();
    window.cassSession = null;
    clearStoredSession();
    return false;
  }
}

function readStoredSessionValue(storage, mode, key) {
  const value = storage.getItem(key);
  const pendingKeys = unclearedSessionKeys.get(mode);
  if (value === null) {
    pendingKeys.delete(key);
  } else {
    pendingKeys.add(key);
  }
  return value;
}

function clearStoredSession() {
  const sessionKeys = getSessionKeys();
  let cleared = true;
  for (const mode of [StorageMode.SESSION, StorageMode.LOCAL]) {
    let storage;
    try {
      // Unlike optional persistence, cleanup cannot call an inaccessible
      // backend empty: it may still contain a key saved by an earlier visit.
      storage = mode === StorageMode.SESSION ? globalThis.sessionStorage : globalThis.localStorage;
    } catch {
      cleared = false;
      continue;
    }
    if (!storage) {
      // A missing handle gives no evidence about keys from a previous visit.
      // Keep that separate from known residue when admitting memory-only use.
      cleared = false;
      continue;
    }
    // Revoke the unlock marker first. A failure on one key must not skip
    // any of the remaining keys or the other persistent backend.
    for (const key of [
      sessionKeys.UNLOCKED,
      sessionKeys.DEK,
      sessionKeys.EXPIRY,
      LEGACY_SESSION_KEYS.UNLOCKED,
      LEGACY_SESSION_KEYS.DEK,
      LEGACY_SESSION_KEYS.EXPIRY,
    ]) {
      try {
        // Read-only or disabled storage need not accept removeItem for a key
        // whose absence can already be verified.
        if (readStoredSessionValue(storage, mode, key) === null) continue;
      } catch {
        // Still attempt removal when inspection is unavailable.
      }
      try {
        storage.removeItem(key);
      } catch {
        // Verify after a throwing removal too: it may have taken effect.
      }
      try {
        if (readStoredSessionValue(storage, mode, key) !== null) cleared = false;
      } catch {
        cleared = false;
      }
    }
  }
  return {
    cleared,
    knownResidue: [...unclearedSessionKeys.values()].some(keys => keys.size > 0),
  };
}

/**
 * Dynamically load the viewer module
 */
async function loadViewerModule(initToken = activeAppInitToken) {
  const module = await import("./viewer.js");
  if (!isCurrentAppInitToken(initToken)) {
    return;
  }
  module.init?.();
}

/**
 * Show error message
 */
function showError(message) {
  const errorMsg = elements.authError.querySelector(".error-message");
  if (errorMsg) {
    errorMsg.textContent = message;
  }
  elements.authError.classList.remove("hidden");
}

/**
 * Hide error message
 */
function hideError() {
  elements.authError.classList.add("hidden");
}

/**
 * Show progress indicator
 */
function showProgress(text) {
  elements.progressText.textContent = text;
  elements.progressFill.style.width = "0%";
  elements.authProgress.classList.remove("hidden");
}

/**
 * Update progress indicator
 */
function updateProgress(phase, percent) {
  elements.progressText.textContent = phase;
  elements.progressFill.style.width = `${percent}%`;
}

/**
 * Hide progress indicator
 */
function hideProgress() {
  elements.authProgress.classList.add("hidden");
}

/**
 * Disable form inputs during processing
 */
function disableForm() {
  elements.passwordInput.disabled = true;
  elements.unlockBtn.disabled = true;
  elements.qrBtn.disabled = true;
  setRecoveryKeyControlsDisabled(true);
}

function setRecoveryKeyControlsDisabled(disabled) {
  for (const control of [
    elements.recoveryKeyBtn,
    elements.recoveryKeyInput,
    elements.recoveryKeySubmit,
  ]) {
    if (control) {
      control.disabled = disabled;
    }
  }
}

/**
 * Enable form inputs
 */
function enableForm() {
  elements.passwordInput.disabled = false;
  elements.unlockBtn.disabled = false;
  elements.qrBtn.disabled = false;
  setRecoveryKeyControlsDisabled(false);
}

/**
 * Decode base64 to Uint8Array
 */
function base64ToBytes(base64) {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function bootstrapCrossOriginIsolation() {
  const coiStatus = document.getElementById("coi-status");
  const authScreen = document.getElementById("auth-screen");
  const appScreen = document.getElementById("app-screen");

  const revealAuthScreenIfLocked = () => {
    if (!authScreen) {
      return;
    }
    if (appScreen && !appScreen.classList.contains("hidden")) {
      return;
    }
    authScreen.classList.remove("hidden");
  };

  authScreen?.classList.add("hidden");

  registerServiceWorker().catch((error) => {
    console.warn("Service worker registration failed:", error);
  });

  initCOIDetection({
    statusContainer: coiStatus,
    authContainer: authScreen,
    onReady: revealAuthScreenIfLocked,
    maxWaitMs: 3000,
  })
    .then((state) => {
      console.log("[App] COI initialization complete, state:", state);
    })
    .catch((error) => {
      console.error("[App] COI initialization failed:", error);
      coiStatus?.classList.add("hidden");
      revealAuthScreenIfLocked();
    });

  onServiceWorkerActivated(async () => {
    const state = await getCOIState();
    if (state === COI_STATE.READY && authScreen?.classList.contains("hidden")) {
      coiStatus?.classList.add("hidden");
      revealAuthScreenIfLocked();
    }
  });
}

function startApp() {
  bootstrapCrossOriginIsolation();
  void init();
}

// Initialize when DOM is ready
if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", startApp);
} else {
  startApp();
}
