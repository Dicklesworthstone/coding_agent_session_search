//! Redaction-first replay-fixture generator for swarm coordination tests.
//!
//! Converts a raw swarm timeline (Beads, Agent Mail, git, rch, proof-artifact
//! events) into a *scrubbed* replay fixture that captures event shape, timing,
//! ownership, dependency, and proof relationships — without any raw private
//! session text. The generated fixture can drive work-packet, lint, proof-debt,
//! context-pack, and outcome-analytics tests together.
//!
//! Guarantees:
//! * Read-only and deterministic: the fixture hash is a blake3 over a *canonical*
//!   (recursively key-sorted) JSON encoding of the scrubbed events, so replay is
//!   stable across machines. No system clock or randomness is used.
//! * Privacy-first: every event payload is passed through the strict
//!   swarm-evidence redactor, and any free-text field that could carry prompt or
//!   session content is dropped to an omission marker before hashing. No raw
//!   prompt/session payload can leak.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Map, Value, json};

/// Schema identifier for the replay fixture payload.
pub const SCHEMA_VERSION: &str = "cass.swarm.replay_fixture.v1";

/// Default upper bound on captured events during opt-in read-only capture.
pub const DEFAULT_CAPTURE_MAX_EVENTS: usize = 256;

/// Hard upper bound on captured events during opt-in read-only capture.
pub const HARD_CAPTURE_MAX_EVENTS: usize = 4096;

/// Hard upper bound on bytes read from opt-in incident/event inputs (16 MiB).
pub const MAX_CAPTURE_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum files read when scanning an opt-in capture directory.
const MAX_CAPTURE_FILES: usize = 64;

/// Marker substituted for any dropped free-text field.
const OMITTED: &str = "[OMITTED_SESSION_TEXT]";

/// Recognized event kinds, in stable reporting order. Unknown kinds are kept
/// verbatim but prefixed so histograms stay explicit.
const KNOWN_KINDS: &[&str] = &[
    "bead_close",
    "bead_open",
    "mail_send",
    "git_commit",
    "rch_build",
    "proof_artifact",
    "reservation",
    "lint_finding",
    "check_failed",
    "check_retry",
    "check_passed",
    "incident_recorded",
];

/// Field names that may carry raw prompt/session/body text and must be dropped
/// (not merely redacted) before the payload leaves this module.
const DROP_TEXT_FIELDS: &[&str] = &[
    "text",
    "body",
    "prompt",
    "session_text",
    "raw",
    "raw_text",
    "content",
    "message_body",
    "transcript",
];

/// Outcome of an opt-in read-only capture or replay of a captured incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOutcome {
    Complete,
    Incomplete,
    Empty,
}

impl CaptureOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Empty => "empty",
        }
    }

    fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "complete" => Some(Self::Complete),
            "incomplete" => Some(Self::Incomplete),
            "empty" => Some(Self::Empty),
            _ => None,
        }
    }
}

/// Opt-in read-only capture request for `cass swarm replay-fixture`.
#[derive(Debug, Clone)]
pub struct ReplayCaptureRequest {
    pub events_path: Option<PathBuf>,
    pub incident_path: Option<PathBuf>,
    pub incident_id: Option<String>,
    pub from_ts_ms: Option<i64>,
    pub to_ts_ms: Option<i64>,
    pub max_events: usize,
}

impl ReplayCaptureRequest {
    #[must_use]
    pub fn has_source(&self) -> bool {
        self.events_path.is_some() || self.incident_path.is_some()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CapturedMismatch {
    pub kind: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CaptureMetadata {
    pub outcome: CaptureOutcome,
    pub selected_incident_ref: Option<String>,
    pub from_ts_ms: Option<i64>,
    pub to_ts_ms: Option<i64>,
    pub max_events: usize,
    pub raw_events_scanned: usize,
    pub events_in_window: usize,
    pub duplicate_events_dropped: usize,
    pub truncated_by_limit: bool,
    pub missing_predecessors: Vec<Value>,
    pub omissions: Vec<Value>,
    pub stable_evidence_refs: Vec<String>,
    pub mismatch: Option<CapturedMismatch>,
    pub omitted_payload_fields: usize,
    pub omitted_env_entries: usize,
    pub private_text_dropped: bool,
}

impl CaptureMetadata {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "mode": "opt-in-read-only",
            "outcome": self.outcome.as_str(),
            "selected_incident_ref": self.selected_incident_ref,
            "window": {
                "from_ts_ms": self.from_ts_ms,
                "to_ts_ms": self.to_ts_ms,
                "max_events": self.max_events
            },
            "raw_events_scanned": self.raw_events_scanned,
            "events_in_window": self.events_in_window,
            "duplicate_events_dropped": self.duplicate_events_dropped,
            "truncated_by_limit": self.truncated_by_limit,
            "missing_predecessors": self.missing_predecessors,
            "omissions": self.omissions,
            "stable_evidence_refs": self.stable_evidence_refs,
            "mismatch": self.mismatch.as_ref().map(|mismatch| json!({
                "kind": mismatch.kind,
                "expected": mismatch.expected,
                "actual": mismatch.actual,
            })),
            "omitted_payload_fields": self.omitted_payload_fields,
            "omitted_env_entries": self.omitted_env_entries,
            "private_text_dropped": self.private_text_dropped,
            "ambient_env_captured": false,
            "live_archive_read": false
        })
    }

    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        let outcome = value
            .get("outcome")
            .and_then(Value::as_str)
            .and_then(CaptureOutcome::from_str_opt)?;
        let window = value.get("window");
        let mismatch = value.get("mismatch").and_then(|item| {
            if item.is_null() {
                return None;
            }
            Some(CapturedMismatch {
                kind: item
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unspecified")
                    .to_string(),
                expected: item
                    .get("expected")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                actual: item
                    .get("actual")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
        });
        Some(Self {
            outcome,
            selected_incident_ref: value
                .get("selected_incident_ref")
                .and_then(Value::as_str)
                .map(str::to_string),
            from_ts_ms: window
                .and_then(|w| w.get("from_ts_ms"))
                .and_then(Value::as_i64),
            to_ts_ms: window
                .and_then(|w| w.get("to_ts_ms"))
                .and_then(Value::as_i64),
            max_events: window
                .and_then(|w| w.get("max_events"))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_CAPTURE_MAX_EVENTS),
            raw_events_scanned: value
                .get("raw_events_scanned")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            events_in_window: value
                .get("events_in_window")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            duplicate_events_dropped: value
                .get("duplicate_events_dropped")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            truncated_by_limit: value
                .get("truncated_by_limit")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            missing_predecessors: value
                .get("missing_predecessors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            omissions: value
                .get("omissions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            stable_evidence_refs: value
                .get("stable_evidence_refs")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            mismatch,
            omitted_payload_fields: value
                .get("omitted_payload_fields")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            omitted_env_entries: value
                .get("omitted_env_entries")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            private_text_dropped: value
                .get("private_text_dropped")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CapturedIncidentData {
    pub replay_id: String,
    pub incident_kind: String,
    pub cass_version: String,
    pub command: String,
    pub env: Value,
    pub expected: String,
    pub actual: String,
    pub evidence_refs: Vec<String>,
    pub events: Vec<Event>,
    pub causal_sequence: Vec<Value>,
    pub capture: CaptureMetadata,
}

#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub(crate) seq: u64,
    pub(crate) ts_ms: Option<i64>,
    pub(crate) kind: String,
    pub(crate) actor: Option<String>,
    pub(crate) bead: Option<String>,
    pub(crate) payload: Value,
}

#[derive(Debug, Clone, Default)]
struct RedactionTally {
    fields_scrubbed: usize,
    text_fields_dropped: usize,
    string_values_seen: usize,
}

#[derive(Debug, Clone)]
struct ReplayFacts {
    fixture_problem: Option<String>,
    replay_id: String,
    events: Vec<Event>,
    capture: Option<CaptureMetadata>,
}

/// Render the live payload. With no caller-supplied timeline it reports an empty,
/// fully-documented envelope; live capture is the caller's responsibility.
#[must_use]
pub fn render_replay_fixture_live() -> Value {
    render_payload("live", "live", live_facts())
}

/// Render the scrubbed replay fixture from a raw-timeline swarm fixture source.
#[must_use]
pub fn render_replay_fixture_fixture(fixture_id: &str, source: Option<&Value>) -> Value {
    render_payload(fixture_id, "fixture", fixture_facts(source))
}

/// Capture a bounded, read-only, scrubbed replay fixture from an explicitly
/// supplied incident record or event range (never ambient env or live archive).
pub fn capture_replay_fixture(request: &ReplayCaptureRequest) -> Result<Value, String> {
    let captured = load_captured_incident(request)?;
    let replay_id = captured.replay_id.clone();
    let facts = ReplayFacts {
        fixture_problem: None,
        replay_id: replay_id.clone(),
        events: captured.events,
        capture: Some(captured.capture),
    };
    Ok(render_payload(&replay_id, "captured", facts))
}

fn render_payload(fixture_id: &str, source_kind: &str, facts: ReplayFacts) -> Value {
    let mut tally = RedactionTally::default();
    if let Some(capture) = &facts.capture {
        tally.text_fields_dropped = tally
            .text_fields_dropped
            .saturating_add(capture.omitted_payload_fields)
            .saturating_add(capture.omitted_env_entries);
    }
    let mut scrubbed_events: Vec<Value> = facts
        .events
        .iter()
        .map(|event| scrub_event(event, &mut tally))
        .collect();
    // Deterministic order: by seq, then by the canonical encoding as a tiebreak.
    scrubbed_events.sort_by(|a, b| {
        let sa = a.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let sb = b.get("seq").and_then(Value::as_u64).unwrap_or(0);
        sa.cmp(&sb)
            .then_with(|| canonical_string(a).cmp(&canonical_string(b)))
    });

    let kind_histogram = histogram(&facts.events, |event| event.kind.clone());
    let actor_histogram = histogram(&facts.events, |event| {
        event
            .actor
            .clone()
            .unwrap_or_else(|| "unspecified".to_string())
    });
    let (first_ts, last_ts) = time_span(&facts.events);
    let events_value = Value::Array(scrubbed_events.clone());
    let deterministic_hash = canonical_hash(&events_value);
    let assertions = replay_assertions(&facts.events, &scrubbed_events, &tally);
    let summary = summarize(&facts, &tally, &assertions);
    let status = summary
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("partial")
        .to_string();
    let next_step = summary
        .get("recommended_action")
        .cloned()
        .unwrap_or_else(|| json!("review-scrubbed-fixture"));

    let share_safe_fixture_id = if facts.capture.is_some() {
        sanitize_token(fixture_id, "replay")
    } else {
        fixture_id.to_string()
    };
    let share_safe_replay_id = if facts.capture.is_some() {
        sanitize_token(&facts.replay_id, "replay")
    } else {
        facts.replay_id.clone()
    };

    let mut payload = json!({
        "schema_version": SCHEMA_VERSION,
        "status": status,
        "_meta": {
            "generated_at": Utc::now().to_rfc3339(),
            "source": source_kind,
            "fixture_id": share_safe_fixture_id,
            "contract": "deterministic redaction-first swarm replay fixture"
        },
        "summary": summary,
        "manifest": {
            "replay_id": share_safe_replay_id,
            "schema_version": SCHEMA_VERSION,
            "event_count": facts.events.len(),
            "deterministic_hash": deterministic_hash,
            "kind_histogram": kind_histogram,
            "actor_histogram": actor_histogram,
            "timeline": {
                "first_ts_ms": first_ts,
                "last_ts_ms": last_ts,
                "span_ms": match (first_ts, last_ts) {
                    (Some(first), Some(last)) => json!(last.saturating_sub(first)),
                    _ => Value::Null
                }
            }
        },
        "redaction_report": {
            "policy": "strict-swarm-evidence + drop-free-text",
            "events": facts.events.len(),
            "string_values_seen": tally.string_values_seen,
            "fields_scrubbed": tally.fields_scrubbed,
            "text_fields_dropped": tally.text_fields_dropped,
            "raw_payload_text_retained": false
        },
        "before_after": {
            "before": {
                "raw_payload_present": facts.events.iter().any(|event| has_text_field(&event.payload))
                    || facts.capture.as_ref().is_some_and(|c| c.omitted_payload_fields > 0 || c.private_text_dropped),
                "event_count": facts.events.len()
            },
            "after": {
                "raw_payload_present": false,
                "event_count": scrubbed_events.len()
            }
        },
        "events": events_value,
        "replay_assertions": assertions,
        "mutation_contract": {
            "read_only": true,
            "schedules_work": false,
            "mutates_files": false,
            "mutates_db": false,
            "touches_network": false
        },
        "privacy": {
            "contains_session_text": false,
            "contains_raw_secrets": false,
            "redaction_applied": true
        },
        "guided_workflow": {
            "surface": "cass swarm replay-fixture --json",
            "bead_id": "coding_agent_session_search-swarm-coordination-intelligence-gnrxb.9",
            "apply_mode_available": false,
            "next_step": next_step
        }
    });

    if let Some(capture) = &facts.capture {
        let capture_json = capture.to_json();
        let replay_source = json!({
            "replay_id": share_safe_replay_id,
            "events": scrubbed_events,
            "capture_metadata": capture_json,
        });
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("fixture_id".to_string(), json!(share_safe_fixture_id));
            obj.insert(
                "description".to_string(),
                json!("Self-contained scrubbed input for cass swarm replay-fixture"),
            );
            obj.insert(
                "sources".to_string(),
                json!({ "replay_fixture": replay_source }),
            );
            obj.insert("capture".to_string(), capture_json);
            obj.insert(
                "rerun".to_string(),
                json!({
                    "targets_live_data": false,
                    "no_live_data_guard": true,
                    "executes_recorded_command": false,
                    "replay_id": share_safe_replay_id,
                    "command_template": "cass swarm replay-fixture --json --fixture replay-fixture.fixture.json",
                    "note": "Save this replay fixture as replay-fixture.fixture.json, then run the command from that directory; the operator's original path is intentionally omitted."
                }),
            );
        }
    }

    payload
}

fn scrub_event(event: &Event, tally: &mut RedactionTally) -> Value {
    let scrubbed_payload = scrub_payload(&event.payload, tally);
    json!({
        "seq": event.seq,
        "ts_ms": event.ts_ms,
        "kind": normalize_kind(&event.kind),
        "actor": event.actor.as_ref().map(|actor| redact_text(actor)),
        "bead": event.bead,
        "payload": scrubbed_payload
    })
}

/// Recursively scrub a payload: drop free-text fields entirely, redact every
/// remaining string value.
fn scrub_payload(value: &Value, tally: &mut RedactionTally) -> Value {
    match value {
        Value::String(text) => {
            tally.string_values_seen += 1;
            let redacted = redact_text(text);
            if redacted != *text {
                tally.fields_scrubbed += 1;
            }
            Value::String(redacted)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_payload(item, tally))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                if DROP_TEXT_FIELDS.contains(&key.as_str()) {
                    tally.text_fields_dropped += 1;
                    out.insert(key.clone(), json!(OMITTED));
                } else {
                    out.insert(key.clone(), scrub_payload(val, tally));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn has_text_field(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, val)| DROP_TEXT_FIELDS.contains(&key.as_str()) || has_text_field(val)),
        Value::Array(items) => items.iter().any(has_text_field),
        _ => false,
    }
}

fn redact_text(text: &str) -> String {
    crate::pages::redact::redact_swarm_text(text)
}

fn normalize_kind(kind: &str) -> String {
    if KNOWN_KINDS.contains(&kind) || kind.starts_with("other:") {
        kind.to_string()
    } else {
        format!("other:{kind}")
    }
}

fn histogram<F>(events: &[Event], key_fn: F) -> Value
where
    F: Fn(&Event) -> String,
{
    let mut keys: Vec<String> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    for event in events {
        let key = key_fn(event);
        match keys.iter().position(|existing| existing == &key) {
            Some(idx) => counts[idx] += 1,
            None => {
                keys.push(key);
                counts.push(1);
            }
        }
    }
    // Deterministic order: count desc, then key asc.
    let mut pairs: Vec<(String, usize)> = keys.into_iter().zip(counts).collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut map = Map::new();
    for (key, count) in pairs {
        map.insert(normalize_kind_for_key(&key), json!(count));
    }
    Value::Object(map)
}

/// Histogram keys are not secret, but redact defensively (an actor label could
/// be a mislabelled path).
fn normalize_kind_for_key(key: &str) -> String {
    redact_text(key)
}

fn time_span(events: &[Event]) -> (Option<i64>, Option<i64>) {
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    for event in events {
        if let Some(ts) = event.ts_ms {
            first = Some(first.map_or(ts, |cur| cur.min(ts)));
            last = Some(last.map_or(ts, |cur| cur.max(ts)));
        }
    }
    (first, last)
}

fn replay_assertions(raw: &[Event], scrubbed: &[Value], tally: &RedactionTally) -> Value {
    let ts: Vec<i64> = scrubbed
        .iter()
        .filter_map(|event| event.get("ts_ms").and_then(Value::as_i64))
        .collect();
    let ts_monotonic = ts.windows(2).all(|pair| pair[0] <= pair[1]);
    let no_raw_payload = !scrubbed
        .iter()
        .any(|event| event.get("payload").is_some_and(retains_droppable_text));
    json!([
        {"assertion": "event_count_preserved", "ok": raw.len() == scrubbed.len()},
        {"assertion": "events_sorted_by_seq", "ok": seqs_sorted(scrubbed)},
        {"assertion": "timestamps_monotonic", "ok": ts_monotonic},
        {"assertion": "session_payload_omitted", "ok": no_raw_payload && tally.string_values_seen >= tally.fields_scrubbed},
        {"assertion": "ownership_preserved", "ok": ownership_preserved(raw, scrubbed)}
    ])
}

fn retains_droppable_text(payload: &Value) -> bool {
    match payload {
        Value::Object(map) => map.iter().any(|(key, val)| {
            // ubs:ignore — marker-string comparison against the omission sentinel, not a secret/token check.
            (DROP_TEXT_FIELDS.contains(&key.as_str()) && val.as_str() != Some(OMITTED))
                || retains_droppable_text(val)
        }),
        Value::Array(items) => items.iter().any(retains_droppable_text),
        _ => false,
    }
}

fn seqs_sorted(scrubbed: &[Value]) -> bool {
    let seqs: Vec<u64> = scrubbed
        .iter()
        .filter_map(|event| event.get("seq").and_then(Value::as_u64))
        .collect();
    seqs.windows(2).all(|pair| pair[0] <= pair[1])
}

fn ownership_preserved(raw: &[Event], scrubbed: &[Value]) -> bool {
    let raw_beads: Vec<&str> = raw
        .iter()
        .filter_map(|event| event.bead.as_deref())
        .collect();
    let scrubbed_beads: Vec<&str> = scrubbed
        .iter()
        .filter_map(|event| event.get("bead").and_then(Value::as_str))
        .collect();
    let mut a = raw_beads;
    let mut b = scrubbed_beads;
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

fn summarize(facts: &ReplayFacts, tally: &RedactionTally, assertions: &Value) -> Value {
    let all_ok = assertions
        .as_array()
        .map(|items| {
            items
                .iter()
                .all(|item| item.get("ok").and_then(Value::as_bool).unwrap_or(false))
        })
        .unwrap_or(false);

    if let Some(capture) = &facts.capture {
        let (status, recommended_action) = match capture.outcome {
            CaptureOutcome::Empty => ("empty", "empty-capture-window"),
            CaptureOutcome::Incomplete => ("partial", "inspect-incomplete-capture"),
            CaptureOutcome::Complete => {
                if !all_ok {
                    ("warning", "investigate-failed-replay-assertions")
                } else {
                    ("ok", "review-scrubbed-fixture")
                }
            }
        };
        return json!({
            "status": status,
            "capture_outcome": capture.outcome.as_str(),
            "event_count": facts.events.len(),
            "duplicate_events_dropped": capture.duplicate_events_dropped,
            "missing_predecessor_count": capture.missing_predecessors.len(),
            "omission_count": capture.omissions.len(),
            "fields_scrubbed": tally.fields_scrubbed,
            "text_fields_dropped": tally.text_fields_dropped,
            "all_assertions_pass": all_ok,
            "recommended_action": recommended_action
        });
    }

    let status = if facts.fixture_problem.is_some() {
        "partial"
    } else if facts.events.is_empty() || !all_ok {
        "warning"
    } else {
        "ok"
    };
    let recommended_action = if facts.fixture_problem.is_some() {
        "supply-replay-timeline-fixture"
    } else if facts.events.is_empty() {
        "no-events-to-replay"
    } else if !all_ok {
        "investigate-failed-replay-assertions"
    } else {
        "review-scrubbed-fixture"
    };
    json!({
        "status": status,
        "event_count": facts.events.len(),
        "fields_scrubbed": tally.fields_scrubbed,
        "text_fields_dropped": tally.text_fields_dropped,
        "all_assertions_pass": all_ok,
        "recommended_action": recommended_action
    })
}

// ---- canonical JSON + hashing (cross-machine stable) ----

fn canonical_hash(value: &Value) -> String {
    let canonical = canonical_string(value);
    format!("blake3:{}", blake3::hash(canonical.as_bytes()).to_hex())
}

/// Serialize `value` with object keys recursively sorted, so the encoding (and
/// thus its hash) is identical regardless of map iteration order or the
/// `preserve_order` serde feature.
fn canonical_string(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn live_facts() -> ReplayFacts {
    ReplayFacts {
        fixture_problem: None,
        replay_id: "live".to_string(),
        events: Vec::new(),
        capture: None,
    }
}

fn fixture_facts(source: Option<&Value>) -> ReplayFacts {
    let Some(source) = source else {
        return ReplayFacts {
            fixture_problem: Some("replay_fixture source is missing".to_string()),
            replay_id: "unknown".to_string(),
            events: Vec::new(),
            capture: None,
        };
    };

    let events = source
        .get("events")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(idx, item)| parse_event(item, idx))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let capture = source
        .get("capture_metadata")
        .and_then(CaptureMetadata::from_json);

    ReplayFacts {
        fixture_problem: None,
        replay_id: source
            .get("replay_id")
            .and_then(Value::as_str)
            .unwrap_or("unspecified")
            .to_string(),
        events,
        capture,
    }
}

fn parse_event(value: &Value, idx: usize) -> Event {
    Event {
        seq: value
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or(idx as u64 + 1),
        ts_ms: value.get("ts_ms").and_then(Value::as_i64),
        kind: value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unspecified")
            .to_string(),
        actor: value
            .get("actor")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        bead: value
            .get("bead")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        payload: value.get("payload").cloned().unwrap_or(Value::Null),
    }
}

// ---- opt-in read-only incident/event capture (shared with repro_capsule) ----

const ALLOWLISTED_TYPED_STRING_KEYS: &[&str] = &[
    "event_id",
    "parent_event_id",
    "retry_of",
    "check",
    "check_name",
    "check_status",
    "status",
    "outcome",
    "phase",
    "expected_status",
    "actual_status",
    "mismatch_kind",
    "mismatch_code",
    "evidence_status",
    "operation",
    "result",
];

const ALLOWLISTED_TYPED_NUMERIC_KEYS: &[&str] = &[
    "attempt",
    "exit_code",
    "duration_ms",
    "expected_exit_code",
    "actual_exit_code",
    "count",
    "prev_seq",
];

const ALLOWLISTED_TYPED_BOOL_KEYS: &[&str] = &["partial_evidence", "retry", "passed"];

const SAFE_ENV_OS: &[&str] = &["linux", "macos", "darwin", "windows", "freebsd", "unknown"];
const SAFE_ENV_ARCH: &[&str] = &["x86_64", "aarch64", "arm64", "x86", "riscv64", "unknown"];

fn blake3_short(input: &str) -> String {
    blake3::hash(input.as_bytes()).to_hex()[..16].to_string()
}

pub(crate) fn opaque_evidence_ref(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("evidence:blake3:") {
        return trimmed.to_string();
    }
    if let Some((path_part, suffix)) = trimmed.rsplit_once(':')
        && !suffix.is_empty()
        && suffix.chars().all(|c| c.is_ascii_digit())
    {
        return format!("evidence:blake3:{}:L{suffix}", blake3_short(path_part));
    }
    format!("evidence:blake3:{}", blake3_short(trimmed))
}

pub(crate) fn sanitize_token(raw: &str, prefix: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!("{prefix}:unspecified");
    }
    if trimmed.starts_with(&format!("{prefix}:blake3:"))
        || trimmed.starts_with("replay-blake3:")
        || trimmed.starts_with("capsule-blake3:")
        || trimmed.starts_with("evidence:blake3:")
    {
        return trimmed.to_string();
    }
    let redacted = redact_text(trimmed);
    let safe_chars = trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if safe_chars && redacted == trimmed {
        trimmed.to_string()
    } else {
        format!("{prefix}:blake3:{}", blake3_short(trimmed))
    }
}

/// Scrub any path-like token (absolute or relative) and secret pattern from a
/// short structured command or expected/actual mismatch string.
pub(crate) fn scrub_structured_summary(raw: &str) -> String {
    let pre_redacted = redact_text(raw.trim());
    let mut out_tokens = Vec::new();
    for token in pre_redacted.split_whitespace() {
        if token.contains('/') || token.contains('\\') {
            out_tokens.push("[REDACTED_PATH]".to_string());
        } else if let Some((lhs, _)) = token.split_once('=') {
            let lhs_upper = lhs.to_ascii_uppercase();
            let is_structured_metric = matches!(
                lhs.to_ascii_lowercase().as_str(),
                "status" | "outcome" | "exit_code" | "code" | "attempt" | "check" | "count"
            );
            if is_structured_metric
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'_' | b'-' | b'.'))
            {
                out_tokens.push(token.to_string());
            } else if lhs_upper.contains("KEY")
                || lhs_upper.contains("TOKEN")
                || lhs_upper.contains("SECRET")
                || lhs_upper.contains("PASS")
                || lhs_upper.contains("AUTH")
                || lhs_upper.contains("HOME")
                || lhs_upper.contains("PATH")
                || lhs_upper.contains("DIR")
            {
                out_tokens.push("[REDACTED]".to_string());
            } else {
                out_tokens.push(format!("{lhs}=[REDACTED]"));
            }
        } else {
            out_tokens.push(token.to_string());
        }
    }
    let joined = out_tokens.join(" ");
    if joined.len() > 240 {
        let mut cut = 240;
        while !joined.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &joined[..cut])
    } else {
        joined
    }
}

fn sanitize_env_allowlist(raw_env: Option<&Value>) -> (Value, usize) {
    let mut out = Map::new();
    let mut omitted = 0usize;
    let Some(map) = raw_env.and_then(Value::as_object) else {
        return (Value::Object(out), 0);
    };
    for (key, val) in map {
        match key.as_str() {
            "os" => {
                if let Some(s) = val.as_str() {
                    let lower = s.trim().to_ascii_lowercase();
                    if SAFE_ENV_OS.contains(&lower.as_str()) {
                        out.insert("os".to_string(), json!(lower));
                        continue;
                    }
                }
                omitted += 1;
            }
            "arch" => {
                if let Some(s) = val.as_str() {
                    let lower = s.trim().to_ascii_lowercase();
                    if SAFE_ENV_ARCH.contains(&lower.as_str()) {
                        out.insert("arch".to_string(), json!(lower));
                        continue;
                    }
                }
                omitted += 1;
            }
            "ci" => {
                if let Some(b) = val.as_bool() {
                    out.insert("ci".to_string(), json!(b));
                    continue;
                }
                omitted += 1;
            }
            "cass_version" => {
                if let Some(s) = val.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty()
                        && trimmed.len() <= 32
                        && trimmed
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
                    {
                        out.insert("cass_version".to_string(), json!(trimmed));
                        continue;
                    }
                }
                omitted += 1;
            }
            _ => {
                omitted += 1;
            }
        }
    }
    (Value::Object(out), omitted)
}

fn collect_capture_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    let meta = fs::metadata(path)
        .map_err(|_| "selected incident/event source could not be read".to_string())?;
    if meta.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if meta.is_dir() {
        let mut files = Vec::new();
        let entries = fs::read_dir(path)
            .map_err(|_| "selected incident/event directory could not be read".to_string())?;
        for entry in entries {
            let entry = entry.map_err(|_| {
                "selected incident/event directory entry could not be read".to_string()
            })?;
            let child = entry.path();
            let Ok(child_meta) = fs::metadata(&child) else {
                continue;
            };
            if !child_meta.is_file() {
                continue;
            }
            let ext = child
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("json" | "jsonl" | "ndjson")) {
                files.push(child);
            }
        }
        files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        if files.len() > MAX_CAPTURE_FILES {
            files.truncate(MAX_CAPTURE_FILES);
        }
        return Ok(files);
    }
    Err("selected incident/event source must be a regular file or directory".to_string())
}

fn parse_json_or_jsonl(text: &str) -> Result<Vec<Value>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Ok(match value {
            Value::Array(items) => items,
            other => vec![other],
        });
    }
    let mut records = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(line)
            .map_err(|_| "selected incident/event input contains invalid JSONL".to_string())?;
        records.push(parsed);
    }
    Ok(records)
}

#[derive(Debug, Clone)]
struct RawCapturedEvent {
    incident_id: Option<String>,
    explicit_seq: Option<u64>,
    prev_seq: Option<u64>,
    ts_ms: Option<i64>,
    kind: String,
    actor: Option<String>,
    bead: Option<String>,
    event_id: Option<String>,
    parent_event_id: Option<String>,
    retry_of: Option<String>,
    check_name: Option<String>,
    outcome: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
    partial_evidence: bool,
    missing_evidence_count: usize,
    evidence_refs: Vec<String>,
    scrubbed_payload: Value,
    omitted_payload_fields: usize,
    private_text_dropped: bool,
}

fn extract_typed_event(
    item: &Value,
    inherited_incident_id: Option<&str>,
    record_idx: usize,
) -> RawCapturedEvent {
    let obj = item.as_object();
    let payload_obj = item.get("payload").and_then(Value::as_object);

    let str_from_event_or_payload = |key: &str| -> Option<String> {
        obj.and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .or_else(|| payload_obj.and_then(|m| m.get(key)).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let incident_id = str_from_event_or_payload("incident_id")
        .or_else(|| inherited_incident_id.map(str::to_string));
    let explicit_seq = obj.and_then(|m| m.get("seq")).and_then(Value::as_u64);
    let prev_seq = obj
        .and_then(|m| m.get("prev_seq"))
        .and_then(Value::as_u64)
        .or_else(|| {
            payload_obj
                .and_then(|m| m.get("prev_seq"))
                .and_then(Value::as_u64)
        });
    let ts_ms = obj.and_then(|m| m.get("ts_ms")).and_then(Value::as_i64);
    let raw_kind = str_from_event_or_payload("kind").unwrap_or_else(|| "unspecified".to_string());
    let kind = if KNOWN_KINDS.contains(&raw_kind.as_str()) {
        raw_kind
    } else {
        sanitize_token(&raw_kind, "kind")
    };
    let actor = str_from_event_or_payload("actor").map(|v| sanitize_token(&v, "actor"));
    let bead = str_from_event_or_payload("bead").map(|v| sanitize_token(&v, "bead"));
    let event_id = str_from_event_or_payload("event_id")
        .or_else(|| str_from_event_or_payload("id"))
        .map(|v| sanitize_token(&v, "ev"));
    let parent_event_id = str_from_event_or_payload("parent_event_id")
        .or_else(|| str_from_event_or_payload("parent_id"))
        .map(|v| sanitize_token(&v, "ev"));
    let retry_of = str_from_event_or_payload("retry_of").map(|v| sanitize_token(&v, "ev"));
    let check_name = str_from_event_or_payload("check_name")
        .or_else(|| str_from_event_or_payload("check"))
        .map(|v| sanitize_token(&v, "chk"));
    let outcome = str_from_event_or_payload("outcome")
        .or_else(|| str_from_event_or_payload("check_status"))
        .or_else(|| str_from_event_or_payload("status"))
        .map(|v| sanitize_token(&v, "st"));

    let expected = str_from_event_or_payload("expected")
        .or_else(|| str_from_event_or_payload("expected_status"))
        .map(|v| scrub_structured_summary(&v));
    let actual = str_from_event_or_payload("actual")
        .or_else(|| str_from_event_or_payload("actual_status"))
        .map(|v| scrub_structured_summary(&v));

    let mut partial_evidence = obj
        .and_then(|m| m.get("partial_evidence"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || payload_obj
            .and_then(|m| m.get("partial_evidence"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || str_from_event_or_payload("evidence_status").is_some_and(|s| {
            s.eq_ignore_ascii_case("partial") || s.eq_ignore_ascii_case("incomplete")
        });

    let mut missing_evidence_count = 0usize;
    for container in [obj, payload_obj].into_iter().flatten() {
        if let Some(missing) = container
            .get("missing_evidence_refs")
            .and_then(Value::as_array)
            && !missing.is_empty()
        {
            partial_evidence = true;
            missing_evidence_count = missing_evidence_count.saturating_add(missing.len());
        }
    }

    let mut evidence_refs_set = BTreeSet::new();
    for container in [obj, payload_obj].into_iter().flatten() {
        if let Some(arr) = container.get("evidence_refs").and_then(Value::as_array) {
            for r in arr.iter().filter_map(Value::as_str) {
                if !r.trim().is_empty() {
                    evidence_refs_set.insert(opaque_evidence_ref(r));
                }
            }
        }
        if let Some(single) = container.get("evidence_ref").and_then(Value::as_str)
            && !single.trim().is_empty()
        {
            evidence_refs_set.insert(opaque_evidence_ref(single));
        }
    }
    let evidence_refs: Vec<String> = evidence_refs_set.into_iter().collect();

    // Structural privacy-by-construction payload extraction: allowlist ONLY typed
    // scalar/evidence fields and drop all free-text/detail/env/path keys.
    let mut scrubbed_map = Map::new();
    let mut omitted_payload_fields = 0usize;
    let mut private_text_dropped = false;

    if let Some(ref eid) = event_id {
        scrubbed_map.insert("event_id".to_string(), json!(eid));
    }
    if let Some(ref pid) = parent_event_id {
        scrubbed_map.insert("parent_event_id".to_string(), json!(pid));
    }
    if let Some(ref rid) = retry_of {
        scrubbed_map.insert("retry_of".to_string(), json!(rid));
    }
    if let Some(ref chk) = check_name {
        scrubbed_map.insert("check_name".to_string(), json!(chk));
    }
    if let Some(ref st) = outcome {
        scrubbed_map.insert("outcome".to_string(), json!(st));
    }
    if let Some(ref exp) = expected {
        scrubbed_map.insert("expected".to_string(), json!(exp));
    }
    if let Some(ref act) = actual {
        scrubbed_map.insert("actual".to_string(), json!(act));
    }
    if !evidence_refs.is_empty() {
        scrubbed_map.insert("evidence_refs".to_string(), json!(evidence_refs));
    }

    let inspect_map = |map: &Map<String, Value>,
                       is_top_level: bool,
                       scrubbed: &mut Map<String, Value>,
                       omitted: &mut usize,
                       private_dropped: &mut bool| {
        for (k, v) in map {
            if is_top_level
                && matches!(
                    k.as_str(),
                    "seq"
                        | "ts_ms"
                        | "kind"
                        | "actor"
                        | "bead"
                        | "incident_id"
                        | "payload"
                        | "id"
                        | "event_id"
                        | "parent_id"
                        | "parent_event_id"
                        | "retry_of"
                        | "check"
                        | "check_name"
                        | "check_status"
                        | "status"
                        | "outcome"
                        | "expected"
                        | "actual"
                        | "evidence_refs"
                        | "evidence_ref"
                        | "missing_evidence_refs"
                )
            {
                continue;
            }
            if ALLOWLISTED_TYPED_NUMERIC_KEYS.contains(&k.as_str()) {
                if let Some(n) = v.as_i64() {
                    scrubbed.insert(k.clone(), json!(n));
                } else if let Some(n) = v.as_u64() {
                    scrubbed.insert(k.clone(), json!(n));
                } else {
                    *omitted += 1;
                }
            } else if ALLOWLISTED_TYPED_BOOL_KEYS.contains(&k.as_str()) {
                if let Some(b) = v.as_bool() {
                    scrubbed.insert(k.clone(), json!(b));
                } else {
                    *omitted += 1;
                }
            } else if ALLOWLISTED_TYPED_STRING_KEYS.contains(&k.as_str()) {
                if let Some(s) = v.as_str() {
                    let prefix = if k.contains("event") || k == "retry_of" {
                        "ev"
                    } else if k.contains("check") {
                        "chk"
                    } else {
                        "st"
                    };
                    scrubbed.insert(k.clone(), json!(sanitize_token(s, prefix)));
                } else {
                    *omitted += 1;
                }
            } else if matches!(
                k.as_str(),
                "evidence_refs" | "evidence_ref" | "missing_evidence_refs"
            ) {
                // Already handled as opaque refs or missing counts.
            } else {
                // Any non-allowlisted field (details, message, note, env, path,
                // stdout, stderr, transcript, private_session_text, etc.) is
                // dropped without echoing its value or key name.
                *omitted += 1;
                if DROP_TEXT_FIELDS.contains(&k.as_str())
                    || matches!(
                        k.as_str(),
                        "details"
                            | "detail"
                            | "message"
                            | "note"
                            | "notes"
                            | "private_session_text"
                            | "stdout"
                            | "stderr"
                            | "output"
                            | "env"
                            | "environment"
                    )
                {
                    *private_dropped = true;
                }
            }
        }
    };

    if let Some(m) = obj {
        inspect_map(
            m,
            true,
            &mut scrubbed_map,
            &mut omitted_payload_fields,
            &mut private_text_dropped,
        );
    }
    if let Some(m) = payload_obj {
        inspect_map(
            m,
            false,
            &mut scrubbed_map,
            &mut omitted_payload_fields,
            &mut private_text_dropped,
        );
    }

    if omitted_payload_fields > 0 {
        scrubbed_map.insert(
            "omitted_detail_fields".to_string(),
            json!(omitted_payload_fields),
        );
    }

    let _ = record_idx;
    RawCapturedEvent {
        incident_id,
        explicit_seq,
        prev_seq,
        ts_ms,
        kind,
        actor,
        bead,
        event_id,
        parent_event_id,
        retry_of,
        check_name,
        outcome,
        expected,
        actual,
        partial_evidence,
        missing_evidence_count,
        evidence_refs,
        scrubbed_payload: Value::Object(scrubbed_map),
        omitted_payload_fields,
        private_text_dropped,
    }
}

/// Shared bounded, read-only incident/event loader used by both
/// `swarm_replay_fixture` and `repro_capsule`.
pub(crate) fn load_captured_incident(
    request: &ReplayCaptureRequest,
) -> Result<CapturedIncidentData, String> {
    if !request.has_source() {
        return Err("opt-in capture requires --events-path or --incident-path".to_string());
    }
    if let (Some(from), Some(to)) = (request.from_ts_ms, request.to_ts_ms)
        && from > to
    {
        return Err("--from-ts-ms must be less than or equal to --to-ts-ms".to_string());
    }
    if request.max_events == 0 {
        return Err("--max-events must be at least 1".to_string());
    }
    let max_events = request.max_events.min(HARD_CAPTURE_MAX_EVENTS);

    let mut source_files = Vec::new();
    if let Some(ref p) = request.incident_path {
        source_files.extend(collect_capture_files(p)?);
    }
    if let Some(ref p) = request.events_path {
        source_files.extend(collect_capture_files(p)?);
    }
    if source_files.is_empty() {
        return Err("selected incident/event source contains no JSON/JSONL files".to_string());
    }

    let mut total_bytes = 0u64;
    let mut raw_records = Vec::new();
    for file in &source_files {
        let meta = fs::metadata(file)
            .map_err(|_| "selected incident/event file could not be read".to_string())?;
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_CAPTURE_INPUT_BYTES {
            return Err("selected incident/event input exceeds bounded read limit".to_string());
        }
        let body = fs::read_to_string(file)
            .map_err(|_| "selected incident/event file is not valid UTF-8".to_string())?;
        raw_records.extend(parse_json_or_jsonl(&body)?);
    }

    let selected_id = request
        .incident_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut incident_kind: Option<String> = None;
    let mut cass_version: Option<String> = None;
    let mut command: Option<String> = None;
    let mut expected: Option<String> = None;
    let mut actual: Option<String> = None;
    let mut env_value = Value::Object(Map::new());
    let mut omitted_env_entries = 0usize;
    let mut private_text_dropped = false;
    let mut top_level_partial_evidence = false;
    let mut top_level_missing_evidence_count = 0usize;
    let mut all_evidence_refs = BTreeSet::new();
    let mut raw_events: Vec<RawCapturedEvent> = Vec::new();
    let mut matched_any_incident_envelope = false;

    let mut ingest_incident_envelope = |record: &Value, raw_events: &mut Vec<RawCapturedEvent>| {
        let rec_incident_id = record
            .get("incident_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(want) = selected_id
            && let Some(got) = rec_incident_id
            && got != want
        {
            return;
        }
        if selected_id.is_some() && rec_incident_id == selected_id {
            matched_any_incident_envelope = true;
        }
        if incident_kind.is_none()
            && let Some(kind) = record.get("incident_kind").and_then(Value::as_str)
        {
            incident_kind = Some(sanitize_token(kind, "incident"));
        }
        if cass_version.is_none()
            && let Some(ver) = record.get("cass_version").and_then(Value::as_str)
        {
            let trimmed = ver.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 32
                && trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
            {
                cass_version = Some(trimmed.to_string());
            }
        }
        if command.is_none()
            && let Some(cmd) = record.get("command").and_then(Value::as_str)
        {
            command = Some(scrub_structured_summary(cmd));
        }
        if expected.is_none()
            && let Some(exp) = record.get("expected").and_then(Value::as_str)
        {
            expected = Some(scrub_structured_summary(exp));
        }
        if actual.is_none()
            && let Some(act) = record.get("actual").and_then(Value::as_str)
        {
            actual = Some(scrub_structured_summary(act));
        }
        if let Some(raw_env) = record.get("env").or_else(|| record.get("environment")) {
            let (clean_env, dropped) = sanitize_env_allowlist(Some(raw_env));
            if let (Some(dst), Some(src)) = (env_value.as_object_mut(), clean_env.as_object()) {
                for (k, v) in src {
                    dst.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            omitted_env_entries = omitted_env_entries.saturating_add(dropped);
        }
        if record
            .get("private_session_text")
            .or_else(|| record.get("details"))
            .or_else(|| record.get("transcript"))
            .is_some()
        {
            private_text_dropped = true;
        }
        if record
            .get("partial_evidence")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || record
                .get("evidence_status")
                .and_then(Value::as_str)
                .is_some_and(|s| {
                    s.eq_ignore_ascii_case("partial") || s.eq_ignore_ascii_case("incomplete")
                })
        {
            top_level_partial_evidence = true;
        }
        if let Some(missing) = record
            .get("missing_evidence_refs")
            .and_then(Value::as_array)
            && !missing.is_empty()
        {
            top_level_partial_evidence = true;
            top_level_missing_evidence_count =
                top_level_missing_evidence_count.saturating_add(missing.len());
        }
        if let Some(refs) = record.get("evidence_refs").and_then(Value::as_array) {
            for r in refs.iter().filter_map(Value::as_str) {
                if !r.trim().is_empty() {
                    all_evidence_refs.insert(opaque_evidence_ref(r));
                }
            }
        }
        if let Some(events_arr) = record.get("events").and_then(Value::as_array) {
            for (idx, ev) in events_arr.iter().enumerate() {
                raw_events.push(extract_typed_event(ev, rec_incident_id, idx));
            }
        }
    };

    for (idx, record) in raw_records.iter().enumerate() {
        let is_event_record = record.get("events").and_then(Value::as_array).is_none()
            && (record.get("kind").is_some()
                || record.get("event_id").is_some()
                || record.get("seq").is_some()
                || record.get("ts_ms").is_some());
        if let Some(incidents) = record.get("incidents").and_then(Value::as_array) {
            for inc in incidents {
                ingest_incident_envelope(inc, &mut raw_events);
            }
        } else if is_event_record {
            raw_events.push(extract_typed_event(record, None, idx));
        } else if record.get("events").and_then(Value::as_array).is_some()
            || record.get("incident_kind").is_some()
            || record.get("expected").is_some()
        {
            ingest_incident_envelope(record, &mut raw_events);
        } else {
            raw_events.push(extract_typed_event(record, None, idx));
        }
    }

    // Filter by selected incident_id (if requested).
    let raw_events_scanned = raw_events.len();
    if let Some(want) = selected_id {
        raw_events.retain(|ev| ev.incident_id.as_deref() == Some(want));
    }

    // Apply bounded time window [from_ts_ms, to_ts_ms].
    let has_window = request.from_ts_ms.is_some() || request.to_ts_ms.is_some();
    let mut missing_timestamp_count = 0usize;
    let mut windowed: Vec<RawCapturedEvent> = Vec::new();
    for ev in raw_events {
        if has_window {
            let Some(ts) = ev.ts_ms else {
                missing_timestamp_count += 1;
                continue;
            };
            if let Some(from) = request.from_ts_ms
                && ts < from
            {
                continue;
            }
            if let Some(to) = request.to_ts_ms
                && ts > to
            {
                continue;
            }
        } else if ev.ts_ms.is_none() {
            missing_timestamp_count += 1;
        }
        windowed.push(ev);
    }

    // Sort deterministically preserving causal order:
    // 1. explicit seq when present, else timestamp,
    // 2. timestamp,
    // 3. canonical scrubbed event key.
    windowed.sort_by(|a, b| {
        let a_order = (
            a.explicit_seq.unwrap_or(u64::MAX),
            a.ts_ms.unwrap_or(i64::MAX),
            a.event_id.as_deref().unwrap_or(""),
            a.kind.as_str(),
            canonical_string(&a.scrubbed_payload),
        );
        let b_order = (
            b.explicit_seq.unwrap_or(u64::MAX),
            b.ts_ms.unwrap_or(i64::MAX),
            b.event_id.as_deref().unwrap_or(""),
            b.kind.as_str(),
            canonical_string(&b.scrubbed_payload),
        );
        a_order.cmp(&b_order)
    });

    // Deterministic deduplication of exact duplicate events.
    let mut seen_keys = BTreeSet::new();
    let mut deduped: Vec<RawCapturedEvent> = Vec::new();
    let mut duplicate_events_dropped = 0usize;
    for ev in windowed {
        let dedup_key = canonical_string(&json!({
            "explicit_seq": ev.explicit_seq,
            "ts_ms": ev.ts_ms,
            "kind": ev.kind,
            "actor": ev.actor,
            "bead": ev.bead,
            "event_id": ev.event_id,
            "parent_event_id": ev.parent_event_id,
            "retry_of": ev.retry_of,
            "payload": ev.scrubbed_payload,
        }));
        if seen_keys.insert(dedup_key) {
            deduped.push(ev);
        } else {
            duplicate_events_dropped += 1;
        }
    }

    let events_in_window = deduped.len();
    let truncated_by_limit = deduped.len() > max_events;
    if truncated_by_limit {
        deduped.truncate(max_events);
    }

    // Detect missing predecessors, sequence gaps, and partial evidence.
    let present_event_ids: BTreeSet<String> = deduped
        .iter()
        .filter_map(|ev| ev.event_id.clone())
        .collect();
    let present_seqs: BTreeSet<u64> = deduped.iter().filter_map(|ev| ev.explicit_seq).collect();

    let mut missing_predecessors: Vec<Value> = Vec::new();
    let mut omissions: Vec<Value> = Vec::new();
    let mut omitted_payload_fields = 0usize;
    let mut any_partial_evidence = top_level_partial_evidence;
    let mut total_missing_evidence_refs = top_level_missing_evidence_count;

    if duplicate_events_dropped > 0 {
        omissions.push(json!({
            "kind": "duplicate_events_deduplicated",
            "count": duplicate_events_dropped
        }));
    }
    if truncated_by_limit {
        omissions.push(json!({
            "kind": "truncated_by_max_events",
            "retained": deduped.len(),
            "observed_in_window": events_in_window
        }));
    }
    if missing_timestamp_count > 0 {
        omissions.push(json!({
            "kind": "missing_timestamp",
            "count": missing_timestamp_count
        }));
    }

    // Sequence gap check over explicit seq values.
    let explicit_seq_list: Vec<u64> = deduped.iter().filter_map(|ev| ev.explicit_seq).collect();
    let mut seen_gaps = BTreeSet::new();
    for pair in explicit_seq_list.windows(2) {
        if pair[1] > pair[0].saturating_add(1) && seen_gaps.insert((pair[0], pair[1])) {
            let gap = json!({
                "kind": "sequence_gap",
                "after_seq": pair[0],
                "before_seq": pair[1],
                "missing_count": pair[1] - pair[0] - 1
            });
            missing_predecessors.push(gap.clone());
            omissions.push(gap);
        }
    }

    let mut events = Vec::with_capacity(deduped.len());
    let mut causal_sequence = Vec::with_capacity(deduped.len());
    let mut mismatch_from_events: Option<CapturedMismatch> = None;

    for (idx, ev) in deduped.iter().enumerate() {
        let seq = ev.explicit_seq.unwrap_or(idx as u64 + 1);
        omitted_payload_fields = omitted_payload_fields.saturating_add(ev.omitted_payload_fields);
        private_text_dropped |= ev.private_text_dropped;
        any_partial_evidence |= ev.partial_evidence;
        total_missing_evidence_refs =
            total_missing_evidence_refs.saturating_add(ev.missing_evidence_count);
        for r in &ev.evidence_refs {
            all_evidence_refs.insert(r.clone());
        }

        if let Some(ref parent) = ev.parent_event_id
            && !present_event_ids.contains(parent)
        {
            let gap = json!({
                "kind": "missing_predecessor",
                "relation": "parent_event_id",
                "event_id": ev.event_id.as_deref().unwrap_or("unspecified"),
                "missing_predecessor": parent
            });
            missing_predecessors.push(gap.clone());
            omissions.push(gap);
        }
        if let Some(ref retry_of) = ev.retry_of
            && !present_event_ids.contains(retry_of)
        {
            let gap = json!({
                "kind": "missing_predecessor",
                "relation": "retry_of",
                "event_id": ev.event_id.as_deref().unwrap_or("unspecified"),
                "missing_predecessor": retry_of
            });
            missing_predecessors.push(gap.clone());
            omissions.push(gap);
        }
        if let Some(prev_seq) = ev.prev_seq
            && !present_seqs.contains(&prev_seq)
        {
            let gap = json!({
                "kind": "missing_predecessor",
                "relation": "prev_seq",
                "event_id": ev.event_id.as_deref().unwrap_or("unspecified"),
                "missing_seq": prev_seq
            });
            missing_predecessors.push(gap.clone());
            omissions.push(gap);
        }

        if mismatch_from_events.is_none()
            && (ev.expected.is_some() || ev.actual.is_some() || ev.kind == "check_failed")
            && (ev.expected.is_some() && ev.actual.is_some())
        {
            mismatch_from_events = Some(CapturedMismatch {
                kind: ev.check_name.clone().unwrap_or_else(|| ev.kind.clone()),
                expected: ev.expected.clone().unwrap_or_default(),
                actual: ev.actual.clone().unwrap_or_default(),
            });
        }

        causal_sequence.push(json!({
            "seq": seq,
            "ts_ms": ev.ts_ms,
            "event_id": ev.event_id,
            "parent_event_id": ev.parent_event_id,
            "retry_of": ev.retry_of,
            "kind": normalize_kind(&ev.kind),
            "check_name": ev.check_name,
            "outcome": ev.outcome,
        }));

        events.push(Event {
            seq,
            ts_ms: ev.ts_ms,
            kind: ev.kind.clone(),
            actor: ev.actor.clone(),
            bead: ev.bead.clone(),
            payload: ev.scrubbed_payload.clone(),
        });
    }

    if any_partial_evidence {
        omissions.push(json!({
            "kind": "partial_evidence",
            "missing_evidence_ref_count": total_missing_evidence_refs
        }));
    }
    if omitted_payload_fields > 0 {
        omissions.push(json!({
            "kind": "omitted_unallowlisted_payload_fields",
            "count": omitted_payload_fields
        }));
    }
    if omitted_env_entries > 0 {
        omissions.push(json!({
            "kind": "omitted_env_entries",
            "count": omitted_env_entries
        }));
    }
    if private_text_dropped {
        omissions.push(json!({
            "kind": "private_session_text_omitted"
        }));
    }

    let mismatch = match (expected.clone(), actual.clone()) {
        (Some(exp), Some(act)) if !exp.is_empty() || !act.is_empty() => Some(CapturedMismatch {
            kind: incident_kind
                .clone()
                .unwrap_or_else(|| "incident-mismatch".to_string()),
            expected: exp,
            actual: act,
        }),
        _ => mismatch_from_events,
    };

    let final_expected = expected
        .or_else(|| mismatch.as_ref().map(|m| m.expected.clone()))
        .unwrap_or_default();
    let final_actual = actual
        .or_else(|| mismatch.as_ref().map(|m| m.actual.clone()))
        .unwrap_or_default();

    let is_incomplete = !missing_predecessors.is_empty()
        || any_partial_evidence
        || truncated_by_limit
        || missing_timestamp_count > 0;

    let outcome = if is_incomplete {
        CaptureOutcome::Incomplete
    } else if events.is_empty() && !(matched_any_incident_envelope && !final_expected.is_empty()) {
        omissions.push(json!({
            "kind": "empty_capture_window"
        }));
        CaptureOutcome::Empty
    } else {
        CaptureOutcome::Complete
    };

    let stable_evidence_refs: Vec<String> = all_evidence_refs.into_iter().collect();
    let selected_incident_ref =
        selected_id.map(|id| format!("incident:blake3:{}", blake3_short(id)));

    // Derive deterministic opaque replay_id purely from scrubbed observations
    // (never from raw file paths, incident_ids, or private text).
    let identity_seed = json!({
        "outcome": outcome.as_str(),
        "selected_incident_ref": selected_incident_ref,
        "events": causal_sequence,
        "stable_evidence_refs": stable_evidence_refs,
        "missing_predecessors": missing_predecessors,
    });
    let replay_id = format!(
        "replay-blake3:{}",
        blake3_short(&canonical_string(&identity_seed))
    );

    let mut env_obj = match env_value {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if omitted_env_entries > 0 {
        env_obj.insert(
            "omitted_env_entries".to_string(),
            json!(omitted_env_entries),
        );
    }

    let mut kind_map: BTreeMap<String, usize> = BTreeMap::new();
    for ev in &events {
        *kind_map.entry(ev.kind.clone()).or_insert(0) += 1;
    }
    let resolved_incident_kind = incident_kind.unwrap_or_else(|| {
        if kind_map.contains_key("check_failed") {
            "ci-failure".to_string()
        } else {
            "unspecified".to_string()
        }
    });

    Ok(CapturedIncidentData {
        replay_id,
        incident_kind: resolved_incident_kind,
        cass_version: cass_version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
        command: command.unwrap_or_default(),
        env: Value::Object(env_obj),
        expected: final_expected,
        actual: final_actual,
        evidence_refs: stable_evidence_refs.clone(),
        events,
        causal_sequence,
        capture: CaptureMetadata {
            outcome,
            selected_incident_ref,
            from_ts_ms: request.from_ts_ms,
            to_ts_ms: request.to_ts_ms,
            max_events,
            raw_events_scanned,
            events_in_window,
            duplicate_events_dropped,
            truncated_by_limit,
            missing_predecessors,
            omissions,
            stable_evidence_refs,
            mismatch,
            omitted_payload_fields,
            omitted_env_entries,
            private_text_dropped,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Value {
        json!({
            "replay_id": "swarm-2026-06-08",
            "events": [
                {
                    "seq": 2,
                    "ts_ms": 1_749_456_000_000i64,
                    "kind": "mail_send",
                    "actor": "cc",
                    "bead": "demo-bead",
                    "payload": {
                        "to": "cod",
                        "body": "private discussion: my key is sk-ant-supersecret1234567890",
                        "path": "/home/alice/.claude/projects/x"
                    }
                },
                {
                    "seq": 1,
                    "ts_ms": 1_749_455_000_000i64,
                    "kind": "git_commit",
                    "actor": "cod",
                    "bead": "demo-bead",
                    "payload": {
                        "sha": "abc123",
                        "message": "fix things; contact alice@example.com"
                    }
                }
            ]
        })
    }

    fn assert_no_leak(value: &Value) {
        let text = serde_json::to_string(value).expect("serialize");
        for needle in [
            "/home/",
            "sk-ant-",
            "supersecret",
            "alice@example.com",
            "private discussion",
        ] {
            assert!(!text.contains(needle), "replay fixture leaked: {needle}");
        }
    }

    #[test]
    fn scrubs_all_secrets_paths_and_drops_body() {
        let out = render_replay_fixture_fixture("replay", Some(&source()));
        assert_no_leak(&out);
        // The free-text body must be dropped to the omission marker.
        let events = out["events"].as_array().unwrap();
        let mail = events
            .iter()
            .find(|e| e["kind"] == json!("mail_send"))
            .unwrap();
        assert_eq!(mail["payload"]["body"], json!(OMITTED));
        assert_eq!(
            out["redaction_report"]["raw_payload_text_retained"],
            json!(false)
        );
    }

    #[test]
    fn events_sorted_by_seq_and_assertions_pass() {
        let out = render_replay_fixture_fixture("replay", Some(&source()));
        let events = out["events"].as_array().unwrap();
        assert_eq!(events[0]["seq"], json!(1));
        assert_eq!(events[1]["seq"], json!(2));
        assert_eq!(out["summary"]["all_assertions_pass"], json!(true));
        assert_eq!(out["status"], json!("ok"));
    }

    #[test]
    fn deterministic_hash_is_stable_across_runs() {
        let a = render_replay_fixture_fixture("replay", Some(&source()));
        let b = render_replay_fixture_fixture("replay", Some(&source()));
        assert_eq!(
            a["manifest"]["deterministic_hash"],
            b["manifest"]["deterministic_hash"]
        );
        // Hash is independent of input event order (sorted by seq before hashing).
        let mut reordered = source();
        let ev = reordered["events"].as_array().unwrap().clone();
        reordered["events"] = json!([ev[1], ev[0]]);
        let c = render_replay_fixture_fixture("replay", Some(&reordered));
        assert_eq!(
            a["manifest"]["deterministic_hash"],
            c["manifest"]["deterministic_hash"]
        );
    }

    #[test]
    fn manifest_has_counts_and_timeline() {
        let out = render_replay_fixture_fixture("replay", Some(&source()));
        assert_eq!(out["manifest"]["event_count"], json!(2));
        assert_eq!(
            out["manifest"]["timeline"]["first_ts_ms"],
            json!(1_749_455_000_000i64)
        );
        assert_eq!(
            out["manifest"]["timeline"]["last_ts_ms"],
            json!(1_749_456_000_000i64)
        );
        assert!(
            out["redaction_report"]["text_fields_dropped"]
                .as_u64()
                .unwrap()
                >= 1
        );
    }

    #[test]
    fn missing_source_is_partial_not_panic() {
        let out = render_replay_fixture_fixture("empty", None);
        assert_eq!(out["status"], json!("partial"));
        assert_eq!(out["mutation_contract"]["read_only"], json!(true));
        assert_eq!(out["privacy"]["redaction_applied"], json!(true));
    }

    #[test]
    fn live_is_empty_and_read_only() {
        let out = render_replay_fixture_live();
        assert_eq!(out["manifest"]["event_count"], json!(0));
        assert_eq!(
            out["summary"]["recommended_action"],
            json!("no-events-to-replay")
        );
        assert_eq!(out["mutation_contract"]["touches_network"], json!(false));
    }
}
