//! Regression coverage for missing metadata, stale snapshots and clock steps.
use super::*;

const SPAWN: i64 = 1_000_000;
const DETECTED: i64 = 2_000_000;

fn failed_state(failures: u32) -> AutoRefreshState {
    AutoRefreshState {
        last_spawn_ms: SPAWN,
        last_pid: 4242,
        last_reason: "index-stale".into(),
        consecutive_failures: failures,
        failure_counted_for_spawn_ms: SPAWN,
        last_failure_detected_ms: DETECTED,
        last_failure: Some("recorded failure evidence".into()),
        rebuild_only_spawn_ms: 0,
    }
}

fn judge(state: &mut AutoRefreshState, watermark: Option<i64>, now: i64) -> BreakerVerdict {
    judge_previous_spawn(state, watermark, now, Path::new("auto-refresh.log"))
}

#[test]
fn missing_watermark_preserves_a_tripped_breaker_and_its_evidence() {
    let mut state = failed_state(FAILURE_TRIP_THRESHOLD);
    let before = state.clone();
    for now in [DETECTED, DETECTED + 86_400_000, i64::MIN, i64::MAX] {
        assert_eq!(judge(&mut state, None, now), BreakerVerdict::Tripped);
        assert_eq!(state, before);
    }
}

#[test]
fn missing_watermark_preserves_backoff_without_counting_another_failure() {
    let mut state = failed_state(1);
    let before = state.clone();
    assert_eq!(
        judge(&mut state, None, DETECTED + 1),
        BreakerVerdict::BackedOff {
            remaining_secs: 3_600
        }
    );
    assert_eq!(state, before);
    assert_eq!(
        judge(&mut state, None, DETECTED + 3_600_000),
        BreakerVerdict::Closed
    );
    assert_eq!(state, before);
}

#[test]
fn sentinel_watermarks_neither_clear_nor_invent_failure_evidence() {
    for watermark in [None, Some(0), Some(-1), Some(i64::MIN)] {
        let mut tripped = failed_state(FAILURE_TRIP_THRESHOLD);
        let before = tripped.clone();
        assert_eq!(
            judge(&mut tripped, watermark, DETECTED),
            BreakerVerdict::Tripped
        );
        assert_eq!(tripped, before);
        let mut unjudged = AutoRefreshState {
            last_spawn_ms: SPAWN,
            ..AutoRefreshState::default()
        };
        let before = unjudged.clone();
        assert_eq!(
            judge(&mut unjudged, watermark, DETECTED),
            BreakerVerdict::Closed
        );
        assert_eq!(unjudged, before);
    }
}

#[test]
fn unknown_outcome_does_not_count_a_new_attempt_against_the_old_streak() {
    let mut state = failed_state(1);
    state.last_spawn_ms += 1;
    let before = state.clone();
    assert!(matches!(
        judge(&mut state, None, DETECTED),
        BreakerVerdict::BackedOff { .. }
    ));
    assert_eq!(state, before);
}

#[test]
fn successful_watermark_resets_and_acknowledges_a_tripped_attempt() {
    let mut state = failed_state(FAILURE_TRIP_THRESHOLD);
    assert_eq!(
        judge(&mut state, Some(SPAWN), DETECTED),
        BreakerVerdict::Closed
    );
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(state.failure_counted_for_spawn_ms, SPAWN);
    assert_eq!(state.last_failure_detected_ms, 0);
    assert!(state.last_failure.is_none());
}

#[test]
fn success_before_first_failure_cannot_be_undone_by_an_older_snapshot() {
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    assert_eq!(
        judge(&mut state, Some(SPAWN + 1), DETECTED),
        BreakerVerdict::Closed
    );
    let acknowledged = state.clone();
    for watermark in [Some(SPAWN - 1), None, Some(1), Some(0)] {
        assert_eq!(
            judge(&mut state, watermark, DETECTED + 1),
            BreakerVerdict::Closed
        );
        assert_eq!(state, acknowledged);
    }
}

#[test]
fn an_acknowledged_success_does_not_immunize_a_different_attempt() {
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    assert_eq!(
        judge(&mut state, Some(SPAWN), DETECTED),
        BreakerVerdict::Closed
    );
    state.last_spawn_ms = SPAWN + 1;
    assert_eq!(
        judge(&mut state, Some(SPAWN), DETECTED),
        BreakerVerdict::BackedOff {
            remaining_secs: 3_600
        }
    );
    assert_eq!(state.consecutive_failures, 1);
    assert_eq!(state.failure_counted_for_spawn_ms, SPAWN + 1);
}

#[test]
fn duplicate_failure_observations_and_metadata_outages_do_not_inflate_streak() {
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    for watermark in [Some(SPAWN - 1), None, Some(1), Some(0), Some(SPAWN - 1)] {
        assert!(matches!(
            judge(&mut state, watermark, DETECTED),
            BreakerVerdict::BackedOff { .. }
        ));
        assert_eq!(state.consecutive_failures, 1);
        assert_eq!(state.last_failure_detected_ms, DETECTED);
    }
}

#[test]
fn failure_streak_escalates_across_distinct_attempts() {
    let mut state = AutoRefreshState::default();
    for attempt in 1..=FAILURE_TRIP_THRESHOLD {
        state.last_spawn_ms = SPAWN + i64::from(attempt);
        let verdict = judge(&mut state, Some(1), DETECTED);
        assert_eq!(state.consecutive_failures, attempt);
        if attempt < FAILURE_TRIP_THRESHOLD {
            let remaining_secs = FAILURE_BACKOFF_SECS[usize::try_from(attempt - 1).unwrap()];
            assert_eq!(verdict, BreakerVerdict::BackedOff { remaining_secs });
        } else {
            assert_eq!(verdict, BreakerVerdict::Tripped);
        }
    }
}

#[test]
fn backoff_rounds_up_and_expires_at_the_exact_millisecond() {
    for (failures, seconds) in [(1, 3_600_u64), (2, 21_600)] {
        let state = failed_state(failures);
        let interval = i64::try_from(seconds).unwrap() * 1000;
        for (elapsed, expected) in [
            (
                -1,
                BreakerVerdict::BackedOff {
                    remaining_secs: seconds + 1,
                },
            ),
            (
                0,
                BreakerVerdict::BackedOff {
                    remaining_secs: seconds,
                },
            ),
            (
                1,
                BreakerVerdict::BackedOff {
                    remaining_secs: seconds,
                },
            ),
            (
                interval - 1,
                BreakerVerdict::BackedOff { remaining_secs: 1 },
            ),
            (interval, BreakerVerdict::Closed),
            (interval + 1, BreakerVerdict::Closed),
        ] {
            assert_eq!(
                recorded_breaker_verdict(&state, DETECTED + elapsed),
                expected
            );
        }
    }
}

#[test]
fn backwards_clock_steps_do_not_overflow_or_open_the_breaker() {
    let mut state = failed_state(2);
    state.last_failure_detected_ms = i64::MAX;
    let expected_ms = 21_600_000_i128 + i128::from(i64::MAX) - i128::from(i64::MIN);
    let expected_seconds = u64::try_from((expected_ms + 999) / 1000).unwrap();
    assert_eq!(
        recorded_breaker_verdict(&state, i64::MIN),
        BreakerVerdict::BackedOff {
            remaining_secs: expected_seconds
        }
    );
}

#[test]
fn arithmetic_matches_widened_reference_across_timestamp_extremes() {
    let times = [i64::MIN, -1, 0, 1, DETECTED, i64::MAX];
    for failures in [0, 1, 2, 3, u32::MAX] {
        for detected in times {
            for now in times {
                let mut state = failed_state(failures);
                state.last_failure_detected_ms = detected;
                let expected = if failures >= FAILURE_TRIP_THRESHOLD {
                    BreakerVerdict::Tripped
                } else if failures == 0 {
                    BreakerVerdict::Closed
                } else {
                    let backoff = if failures == 1 { 3_600_000 } else { 21_600_000 };
                    let remaining = i128::from(detected) + backoff - i128::from(now);
                    if remaining <= 0 {
                        BreakerVerdict::Closed
                    } else {
                        BreakerVerdict::BackedOff {
                            remaining_secs: u64::try_from((remaining + 999) / 1000).unwrap(),
                        }
                    }
                };
                assert_eq!(recorded_breaker_verdict(&state, now), expected);
            }
        }
    }
}

#[test]
fn scheduler_full_pass_exemption_is_explicit_and_does_not_erase_evidence() {
    let mut state = failed_state(FAILURE_TRIP_THRESHOLD);
    let before = state.clone();
    let log = Path::new("auto-refresh.log");
    assert_eq!(
        spawn_breaker_verdict(&mut state, true, None, DETECTED, log),
        BreakerVerdict::Closed
    );
    assert_eq!(state, before);
    assert_eq!(
        spawn_breaker_verdict(&mut state, false, None, DETECTED, log),
        BreakerVerdict::Tripped
    );
    assert_eq!(
        spawn_breaker_verdict(&mut state, true, Some(1), DETECTED, log),
        BreakerVerdict::Tripped
    );
    assert_eq!(state, before);
}

#[test]
fn acknowledged_success_survives_state_serialization() {
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    assert_eq!(
        judge(&mut state, Some(SPAWN), DETECTED),
        BreakerVerdict::Closed
    );
    let json = serde_json::to_vec(&state).unwrap();
    let mut reloaded: AutoRefreshState = serde_json::from_slice(&json).unwrap();
    assert_eq!(
        judge(&mut reloaded, Some(SPAWN - 1), DETECTED),
        BreakerVerdict::Closed
    );
    assert_eq!(reloaded.consecutive_failures, 0);
}

#[test]
fn incremental_spawn_path_cannot_bypass_trip_when_metadata_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let state = failed_state(FAILURE_TRIP_THRESHOLD);
    save_state(dir.path(), &state).unwrap();
    let outcome = maybe_spawn_with_policy(
        dir.path(),
        &dir.path().join("agent_search.db"),
        "index-stale",
        false,
        None,
        AutoRefreshPolicy {
            enabled: true,
            cooldown: Duration::ZERO,
        },
    );
    assert!(matches!(outcome, AutoRefreshOutcome::Tripped { .. }));
    assert_eq!(load_state(dir.path()).unwrap(), state);
    assert!(!log_path(dir.path()).exists(), "must not spawn a child");
    assert!(!dir.path().join("agent_search.db").exists());
}

/// Judge a spawn the way the spawn path does, with the checkpoint evidence.
fn judge_with_rebuild(
    state: &mut AutoRefreshState,
    watermark: Option<i64>,
    rebuilt: Option<i64>,
) -> BreakerVerdict {
    excuse_rebuild_only_spawn(state, watermark, rebuilt);
    judge(state, watermark, DETECTED)
}

#[test]
fn a_rebuild_only_run_is_not_a_failure_but_a_second_one_is() {
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    let first = judge_with_rebuild(&mut state, Some(SPAWN - 1), Some(SPAWN));
    assert_eq!(first, BreakerVerdict::Closed);
    assert_eq!(state.consecutive_failures, 0);
    assert!(state.last_failure.is_none());

    // The next run made the index incomplete again. Without the evidence the
    // excused spawn must stay excused.
    let excused = state.clone();
    assert_eq!(
        judge_with_rebuild(&mut state, Some(SPAWN - 1), None),
        BreakerVerdict::Closed
    );
    assert_eq!(state, excused);

    // An archive that only ever rebuilds must still trip.
    for (spawn, failures) in [(SPAWN + 1, 1), (SPAWN + 2, 2), (SPAWN + 3, 3)] {
        state.last_spawn_ms = spawn;
        judge_with_rebuild(&mut state, Some(SPAWN - 1), Some(spawn));
        assert_eq!(state.consecutive_failures, failures);
    }
    assert_eq!(judge(&mut state, None, DETECTED), BreakerVerdict::Tripped);
}

#[test]
fn a_rebuild_only_run_keeps_the_streak_until_sessions_are_read() {
    let mut state = failed_state(2);
    state.last_spawn_ms = SPAWN + 1;
    judge_with_rebuild(&mut state, Some(SPAWN - 1), Some(SPAWN + 1));
    assert_eq!(state.consecutive_failures, 2);
    assert_eq!(
        state.last_failure.as_deref(),
        Some("recorded failure evidence")
    );

    state.last_spawn_ms = SPAWN + 2;
    assert_eq!(
        judge_with_rebuild(&mut state, Some(SPAWN - 1), Some(SPAWN + 1)),
        BreakerVerdict::Tripped,
        "a rebuild from before the spawn does not excuse it"
    );

    // Reading the sessions resets the streak and allows the next excuse.
    assert_eq!(
        judge_with_rebuild(&mut state, Some(SPAWN + 2), None),
        BreakerVerdict::Closed
    );
    assert_eq!(state.rebuild_only_spawn_ms, 0);
    state.last_spawn_ms = SPAWN + 3;
    assert_eq!(
        judge_with_rebuild(&mut state, Some(SPAWN + 2), Some(SPAWN + 3)),
        BreakerVerdict::Closed
    );
    assert_eq!(state.consecutive_failures, 0);
}

#[test]
fn a_rebuild_is_no_evidence_without_a_real_older_watermark() {
    for watermark in [None, Some(0), Some(-1)] {
        let mut state = failed_state(FAILURE_TRIP_THRESHOLD);
        let before = state.clone();
        assert_eq!(
            judge_with_rebuild(&mut state, watermark, Some(SPAWN)),
            BreakerVerdict::Tripped
        );
        assert_eq!(state, before);
    }
    // An acknowledged success is not reopened by an older snapshot.
    let mut state = AutoRefreshState {
        last_spawn_ms: SPAWN,
        ..AutoRefreshState::default()
    };
    judge(&mut state, Some(SPAWN), DETECTED);
    let acknowledged = state.clone();
    judge_with_rebuild(&mut state, Some(SPAWN - 1), Some(SPAWN));
    assert_eq!(state, acknowledged);
}

/// A breaker that an earlier build tripped on a successful rebuild reopens;
/// one whose index was not finished after the spawn stays tripped.
#[test]
fn a_breaker_tripped_by_a_finished_rebuild_reopens_from_its_checkpoint() {
    let hour = 3_600_000;
    let spawn = now_ms() - 8 * hour;
    for (completed, updated_at_ms, archive, reopens) in [
        (true, spawn + 1, "agent_search.db", true),
        (false, spawn + 1, "agent_search.db", false),
        (true, spawn - 1, "agent_search.db", false),
        (true, spawn + 1, "another.db", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agent_search.db");
        let index_path = crate::search::tantivy::expected_index_dir(dir.path());
        std::fs::create_dir_all(&index_path).unwrap();
        let mut checkpoint = crate::indexer::LexicalRebuildState::new(
            crate::indexer::LexicalRebuildDbState {
                db_path: dir.path().join(archive).to_string_lossy().into_owned(),
                total_conversations: 1,
                total_messages: 1,
                storage_fingerprint: "content-v1:1:1:1:1".into(),
            },
            1024,
        );
        checkpoint.completed = completed;
        checkpoint.updated_at_ms = updated_at_ms;
        std::fs::write(
            index_path.join(".lexical-rebuild-state.json"),
            serde_json::to_vec(&checkpoint).unwrap(),
        )
        .unwrap();
        let tripped = AutoRefreshState {
            last_spawn_ms: spawn,
            failure_counted_for_spawn_ms: spawn,
            last_failure_detected_ms: spawn + hour,
            ..failed_state(FAILURE_TRIP_THRESHOLD)
        };
        save_state(dir.path(), &tripped).unwrap();

        let outcome = maybe_spawn_with_policy(
            dir.path(),
            &db_path,
            "source-scan-overdue",
            false,
            Some(spawn - hour),
            // Longer than the age of the spawn, so that a reopened breaker
            // reports the cooldown and never launches the test executable.
            AutoRefreshPolicy {
                enabled: true,
                cooldown: Duration::from_secs(86_400),
            },
        );
        let saved = load_state(dir.path()).unwrap();
        if reopens {
            assert!(
                matches!(outcome, AutoRefreshOutcome::Cooldown { .. }),
                "{outcome:?}"
            );
            assert_eq!(saved.consecutive_failures, FAILURE_TRIP_THRESHOLD - 1);
            assert_eq!(saved.rebuild_only_spawn_ms, spawn);
            let detail = saved.last_failure.expect("detail");
            assert!(detail.contains("read no session files"), "{detail}");
        } else {
            assert!(
                matches!(outcome, AutoRefreshOutcome::Tripped { .. }),
                "{outcome:?}"
            );
            assert_eq!(saved, tripped);
        }
        assert!(!log_path(dir.path()).exists(), "must not spawn a child");
    }
}
