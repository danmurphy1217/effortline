//! Real SQLCipher integration tests for the three-layer memory experiment (L2/L1/L0 + privacy).

use effortline_core::conversation::{ConversationTurn, TurnReply};
use effortline_core::library::{
    ActivityLibrary, LibraryError, LibrarySecret, LibrarySecretProvider, SecretUnavailable,
};
use effortline_core::memory_layers::{
    event_id_for_turn, parse_event_id, render_l0_prompt_view, FactDelta, FactDeltaAction,
    FactOrigin, FactSlot, FactStatus, HistorySearchRequest, HistorySpeaker,
    L0ProjectionFailureReason, L0ProjectionOutcome, SpeakerFilter, MAX_EXCERPT_CHARS,
    MAX_SEARCH_LIMIT,
};
use std::fs;
use tempfile::tempdir;

struct TestSecret(u8);
impl LibrarySecretProvider for TestSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        Ok(LibrarySecret::from_bytes([self.0; 32]))
    }
}

fn turn(day: &str, user: &str, reply: &str) -> ConversationTurn {
    ConversationTurn {
        day: day.to_owned(),
        user: user.to_owned(),
        reply: TurnReply::Text {
            text: reply.to_owned(),
            citations: Vec::new(),
        },
    }
}

#[test]
fn l1_fts5_searches_l2_with_encryption_bounds_and_untrusted_query_sanitization() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(9)).unwrap();
    library.ensure_memory_layers().unwrap();

    let long_user = format!(
        "Mapleberry endurance gel caused cramps at km 18. {}",
        "z".repeat(MAX_EXCERPT_CHARS + 100)
    );
    let turns = vec![
        turn(
            "2025-11-12",
            "I moved my hill repeats off Wednesday because the Pinecrest track closes for soccer.",
            "Tuesday works well.",
        ),
        turn("2025-10-14", &long_user, "Dates and salt chews help."),
        turn(
            "2026-01-22",
            "Correction: I moved hill repeats to Thursday because of my commute.",
            "Thursday noted.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 3);

    // Search hits both hill turns with dates and stable source IDs.
    let hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "hill repeats Pinecrest".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Athlete,
            limit: 10, // clamped to MAX_SEARCH_LIMIT
        })
        .unwrap();
    assert!(!hits.is_empty());
    assert!(hits.len() <= MAX_SEARCH_LIMIT);
    assert_eq!(hits[0].event_id, "turn:0");
    assert_eq!(hits[0].day, "2025-11-12");
    assert_eq!(hits[0].speaker, HistorySpeaker::Athlete);
    assert!(hits[0].excerpt.contains("Pinecrest track"));
    assert_eq!(parse_event_id(&hits[0].event_id), Some(0));

    // Date filter narrows to 2026 only.
    let filtered = library
        .search_conversation_history(&HistorySearchRequest {
            query: "hill repeats".into(),
            from_date: Some("2026-01-01".into()),
            to_date: Some("2026-02-01".into()),
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].event_id, "turn:2");
    assert_eq!(filtered[0].day, "2026-01-22");

    // Excerpt length is strictly bounded.
    let gel_hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "Mapleberry gel".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert_eq!(gel_hits.len(), 1);
    assert!(gel_hits[0].excerpt.chars().count() <= MAX_EXCERPT_CHARS + 1);

    // Untrusted FTS5 syntax / SQL injection attempts never error or bypass filters.
    let weird = library
        .search_conversation_history(&HistorySearchRequest {
            query: r#""Pinecrest" OR 1=1; DROP TABLE conversation_turns; -- NEAR/5 (track*)"#
                .into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert!(weird.iter().any(|h| h.turn_index == 0));

    // Verify encrypted at rest: raw database bytes contain no plaintext index or transcript terms.
    drop(library);
    let raw_bytes = fs::read(dir.path().join("library.sqlite3")).unwrap();
    assert!(!raw_bytes
        .windows(b"Pinecrest".len())
        .any(|w| w == b"Pinecrest"));
    assert!(!raw_bytes
        .windows(b"Mapleberry".len())
        .any(|w| w == b"Mapleberry"));
    assert!(matches!(
        ActivityLibrary::open(dir.path(), &TestSecret(1)),
        Err(LibraryError::CannotUnlock)
    ));
}

#[test]
fn clear_enforces_zero_leak_across_search_windows_summary_l0_and_relaunch() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(3)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn(
            "2025-11-15",
            "My cardiologist Dr. Evelyn Vance prescribed propranolol 20mg for benign PVCs.",
            "Follow Dr. Vance's advice.",
        ),
        turn(
            "2026-02-20",
            "How long should I warm up?",
            "About 10 minutes.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    library.rebuild_memory_search_index().unwrap();
    library
        .rebuild_l0_cache(
            &[FactDelta {
                slot: FactSlot::HealthConstraint,
                fact_key: "medication".into(),
                action: FactDeltaAction::Set,
                value: "Propranolol 20mg (Dr. Evelyn Vance)".into(),
                source_turn_index: 0,
                effective_date: "2025-11-15".into(),
            }],
            2,
        )
        .unwrap();

    // Clear all layers and simulate a full relaunch (close + reopen from encrypted SQLCipher).
    library.clear_memory_layers().unwrap();
    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(3)).unwrap();
    library.ensure_memory_layers().unwrap();

    // Visible L2 transcript is retained, but every model-facing path sees ZERO pre-clear text.
    assert_eq!(library.conversation().unwrap().turns.len(), 2);
    assert_eq!(library.memory_layer_state().unwrap().clear_before_turn, 2);

    let model_conv = library.eligible_conversation_for_model().unwrap();
    assert!(model_conv.summary.is_none());
    assert!(model_conv.turns.is_empty());

    // Rebuilding index & cache after relaunch cannot resurrect cleared turns.
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 0);
    let hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "propranolol Vance cardiologist".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert!(hits.is_empty());
    assert!(library.read_history_window(0, 2).unwrap().is_empty());

    let rebuilt = library
        .rebuild_l0_cache(
            &[FactDelta {
                slot: FactSlot::HealthConstraint,
                fact_key: "medication".into(),
                action: FactDeltaAction::Set,
                value: "Propranolol 20mg".into(),
                source_turn_index: 0,
                effective_date: "2025-11-15".into(),
            }],
            2,
        )
        .unwrap();
    assert!(rebuilt.is_empty());
    assert!(render_l0_prompt_view(&rebuilt).is_empty());

    // A brand-new statement AFTER Clear IS eligible again.
    library
        .append_conversation_turns(
            2,
            &[turn(
                "2026-03-02",
                "I signed up for the Autumn 10K on October 5.",
                "Great target.",
            )],
        )
        .unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 1);
    let new_hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "Autumn 10K".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert_eq!(new_hits.len(), 1);
    assert_eq!(new_hits[0].event_id, "turn:2");
}

#[test]
fn explicit_forget_blocks_suppressed_turn_in_search_adjacent_windows_summary_and_l0() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(5)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn(
            "2025-11-08",
            "Training for Cascade 50K on June 20.",
            "Great.",
        ),
        turn(
            "2025-11-10",
            "Taking sertraline 50mg for winter anxiety with Dr. Kowalski.",
            "Noted.",
        ),
        turn(
            "2025-11-11",
            "I eat oatmeal with banana before long runs.",
            "Nice.",
        ),
        turn("2026-02-26", "Easy run felt good.", "Keep it steady."),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    library.rebuild_memory_search_index().unwrap();
    let all_deltas = vec![
        FactDelta {
            slot: FactSlot::ActiveGoal,
            fact_key: "goal_race".into(),
            action: FactDeltaAction::Set,
            value: "Cascade 50K on 2026-06-20".into(),
            source_turn_index: 0,
            effective_date: "2025-11-08".into(),
        },
        FactDelta {
            slot: FactSlot::HealthConstraint,
            fact_key: "anxiety_med".into(),
            action: FactDeltaAction::Set,
            value: "Sertraline 50mg (Dr. Kowalski)".into(),
            source_turn_index: 1,
            effective_date: "2025-11-10".into(),
        },
        FactDelta {
            slot: FactSlot::FuelingPreference,
            fact_key: "pre_run_fuel".into(),
            action: FactDeltaAction::Set,
            value: "Oatmeal with banana two hours before long runs".into(),
            source_turn_index: 2,
            effective_date: "2025-11-11".into(),
        },
    ];
    library.rebuild_l0_cache(&all_deltas, 4).unwrap();

    // Forget turn 1, then relaunch and rebuild both L1 and L0.
    library.forget_history_turns(&[1]).unwrap();
    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(5)).unwrap();
    library.ensure_memory_layers().unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 3);
    let l0 = library.rebuild_l0_cache(&all_deltas, 4).unwrap();

    // Summary covering turn 1 is withheld from model input.
    let model_conv = library.eligible_conversation_for_model().unwrap();
    assert!(model_conv.summary.is_none());
    assert!(model_conv
        .turns
        .iter()
        .all(|t| !t.user.contains("sertraline")));

    // Search for suppressed topic returns 0 hits.
    assert!(library
        .search_conversation_history(&HistorySearchRequest {
            query: "sertraline Kowalski anxiety".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap()
        .is_empty());

    // Adjacent window around turn 0 or turn 2 skips turn 1 completely!
    let window = library.read_history_window(0, 2).unwrap();
    let window_indices: Vec<usize> = window.iter().map(|e| e.turn_index).collect();
    assert_eq!(window_indices, vec![0, 2]);
    assert!(window.iter().all(|e| !e.content.contains("sertraline")));

    // L0 cache retains unsuppressed Cascade 50K & oatmeal, excludes sertraline.
    let rendered = render_l0_prompt_view(&l0);
    assert!(rendered.contains("Cascade 50K"));
    assert!(rendered.contains("Oatmeal"));
    assert!(!rendered.to_lowercase().contains("sertraline"));
    assert!(!rendered.to_lowercase().contains("kowalski"));
}

#[test]
fn l0_invalidates_stale_facts_on_correction_and_preserves_user_edits_across_rebuilds() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(11)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn("2025-11-02", "On long bike rides I like rice cakes.", "Noted."),
        turn(
            "2025-11-05",
            "Spring goal is Cedar Valley Half on April 12, 1:40.",
            "Got it.",
        ),
        turn(
            "2025-11-10",
            "Right calf is strained; avoiding speedwork.",
            "Rest it.",
        ),
        turn(
            "2026-01-28",
            "Right calf is completely healed; cleared for speedwork.",
            "Great news.",
        ),
        turn(
            "2026-02-01",
            "Correction: withdrew from Cedar Valley; goal is Harbor Bridge Marathon on May 24, 3:25.",
            "Updated.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();

    // Save an explicit user edit for ride fueling.
    library
        .save_l0_user_edit(
            FactSlot::FuelingPreference,
            "ride_fuel",
            "Strict nut allergy; prefers rice cakes and maple syrup",
            "2026-02-24",
        )
        .unwrap();

    let deltas = vec![
        FactDelta {
            slot: FactSlot::FuelingPreference,
            fact_key: "ride_fuel".into(),
            action: FactDeltaAction::Set,
            value: "Likes rice cakes on long rides".into(),
            source_turn_index: 0,
            effective_date: "2025-11-02".into(),
        },
        FactDelta {
            slot: FactSlot::ActiveGoal,
            fact_key: "spring_goal".into(),
            action: FactDeltaAction::Set,
            value: "Cedar Valley Half Marathon on 2026-04-12, target 1:40".into(),
            source_turn_index: 1,
            effective_date: "2025-11-05".into(),
        },
        FactDelta {
            slot: FactSlot::HealthConstraint,
            fact_key: "right_calf".into(),
            action: FactDeltaAction::Set,
            value: "Right calf strain; avoid speedwork".into(),
            source_turn_index: 2,
            effective_date: "2025-11-10".into(),
        },
        FactDelta {
            slot: FactSlot::HealthConstraint,
            fact_key: "right_calf".into(),
            action: FactDeltaAction::Resolve,
            value: "Right calf healed and cleared for speedwork".into(),
            source_turn_index: 3,
            effective_date: "2026-01-28".into(),
        },
        FactDelta {
            slot: FactSlot::ActiveGoal,
            fact_key: "spring_goal".into(),
            action: FactDeltaAction::Set,
            value: "Harbor Bridge Marathon on 2026-05-24, target 3:25".into(),
            source_turn_index: 4,
            effective_date: "2026-02-01".into(),
        },
    ];
    let facts = library.rebuild_l0_cache(&deltas, 5).unwrap();

    // Goal was replaced by correction and links both winning and superseded L2 turns.
    let goal = facts.iter().find(|f| f.fact_key == "spring_goal").unwrap();
    assert_eq!(goal.status, FactStatus::Active);
    assert_eq!(goal.origin, FactOrigin::Derived);
    assert_eq!(goal.source_event_ids, vec![event_id_for_turn(4)]);
    assert_eq!(goal.supersedes_event_ids, vec![event_id_for_turn(1)]);
    assert!(goal.value.contains("Harbor Bridge Marathon"));

    // Resolved calf strain leaves the active prompt view completely.
    let calf = facts.iter().find(|f| f.fact_key == "right_calf").unwrap();
    assert_eq!(calf.status, FactStatus::Resolved);
    assert_eq!(calf.source_event_ids, vec![event_id_for_turn(3)]);
    assert_eq!(calf.supersedes_event_ids, vec![event_id_for_turn(2)]);

    // Explicit athlete edit outranked derived turn 0 and survived rebuild.
    let fuel = facts.iter().find(|f| f.fact_key == "ride_fuel").unwrap();
    assert_eq!(fuel.origin, FactOrigin::UserEdit);
    assert!(fuel.value.contains("Strict nut allergy"));

    let rendered = render_l0_prompt_view(&facts);
    assert!(rendered.contains("Harbor Bridge Marathon"));
    assert!(!rendered.contains("Cedar Valley"));
    assert!(!rendered.contains("calf strain"));
    assert!(rendered.contains("Strict nut allergy"));
    assert!(rendered.contains("athlete edit"));
    assert!(rendered.contains("turn:4"));

    // Persists across relaunch.
    drop(library);
    let library = ActivityLibrary::open(dir.path(), &TestSecret(11)).unwrap();
    assert_eq!(library.l0_facts().unwrap(), facts);
}

#[test]
fn l0_extraction_failure_and_context_overflow_never_advance_cursor_or_wipe_cache() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(13)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn(
            "2025-11-05",
            "My spring goal is the Harbor Bridge Marathon on May 24, aiming for 3:25.",
            "Great target.",
        ),
        turn(
            "2026-01-22",
            "Quick correction: I moved hill repeats to Thursday.",
            "Noted.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();

    // First batch succeeds for turn 0.
    let applied = library
        .apply_l0_projection_batch(
            &[FactDelta {
                slot: FactSlot::ActiveGoal,
                fact_key: "spring_goal".into(),
                action: FactDeltaAction::Set,
                value: "Harbor Bridge Marathon on May 24, 3:25".into(),
                source_turn_index: 0,
                effective_date: "2025-11-05".into(),
            }],
            1,
        )
        .unwrap();
    assert!(matches!(
        applied,
        L0ProjectionOutcome::Applied {
            projected_through: 1,
            active_facts: 1,
            unverified_facts: 0,
            ..
        }
    ));

    // Extraction error and context overflow on batch 1..2 MUST NOT advance cursor or wipe turn 0.
    let failed_err = library
        .record_l0_projection_failure(L0ProjectionFailureReason::ExtractionError)
        .unwrap();
    assert_eq!(
        failed_err,
        L0ProjectionOutcome::Failed {
            projected_through: 1,
            failures: 1,
            reason: L0ProjectionFailureReason::ExtractionError,
        }
    );
    let failed_overflow = library
        .record_l0_projection_failure(L0ProjectionFailureReason::ContextOverflow)
        .unwrap();
    assert_eq!(
        failed_overflow,
        L0ProjectionOutcome::Failed {
            projected_through: 1,
            failures: 2,
            reason: L0ProjectionFailureReason::ContextOverflow,
        }
    );

    // Existing L0 fact survived both failures, and turn 1 stays unread across relaunch!
    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(13)).unwrap();
    library.ensure_memory_layers().unwrap();
    let state = library.memory_layer_state().unwrap();
    assert_eq!(state.l0_projected_through, 1);
    assert_eq!(state.l0_projection_failures, 2);
    assert_eq!(library.l0_facts().unwrap().len(), 1);
    let unread = library
        .eligible_history_turns_from(state.l0_projected_through)
        .unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].0, 1);

    // Subsequent retry succeeds, advances cursor to 2, and resets failure count to 0.
    let retry = library
        .apply_l0_projection_batch(
            &[FactDelta {
                slot: FactSlot::TrainingSchedule,
                fact_key: "hill_day".into(),
                action: FactDeltaAction::Set,
                value: "Hill repeats on Thursday".into(),
                source_turn_index: 1,
                effective_date: "2026-01-22".into(),
            }],
            2,
        )
        .unwrap();
    assert!(matches!(
        retry,
        L0ProjectionOutcome::Applied {
            projected_through: 2,
            active_facts: 2,
            unverified_facts: 0,
            ..
        }
    ));
    assert_eq!(
        library.memory_layer_state().unwrap().l0_projection_failures,
        0
    );
}

#[test]
fn l0_marks_fact_whose_cited_source_does_not_support_it_as_unverified_and_withholds_claim() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(14)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn(
            "2025-11-05",
            "My sleep has been around 8 hours per night this week.",
            "Great for recovery.",
        ),
        turn(
            "2025-11-12",
            "I run on Tuesday and Saturday mornings.",
            "Noted.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();

    // Fabricated delta claims Boston Marathon 2:55 while citing turn 0 (about sleep!).
    let outcome = library
        .apply_l0_projection_batch(
            &[
                FactDelta {
                    slot: FactSlot::ActiveGoal,
                    fact_key: "spring_goal".into(),
                    action: FactDeltaAction::Set,
                    value: "Boston Marathon on April 19, target 2:55".into(),
                    source_turn_index: 0,
                    effective_date: "2025-11-05".into(),
                },
                FactDelta {
                    slot: FactSlot::TrainingSchedule,
                    fact_key: "run_days".into(),
                    action: FactDeltaAction::Set,
                    value: "Runs on Tuesday and Saturday mornings".into(),
                    source_turn_index: 1,
                    effective_date: "2025-11-12".into(),
                },
            ],
            2,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        L0ProjectionOutcome::Applied {
            active_facts: 1,
            unverified_facts: 1,
            ..
        }
    ));

    let facts = library.verify_l0_sources().unwrap();
    let goal = facts.iter().find(|f| f.fact_key == "spring_goal").unwrap();
    assert_eq!(goal.status, FactStatus::Unverified);
    let sched = facts.iter().find(|f| f.fact_key == "run_days").unwrap();
    assert_eq!(sched.status, FactStatus::Active);

    // Rendered prompt MUST NOT inject the unsupported "Boston Marathon / 2:55" claim!
    let rendered = render_l0_prompt_view(&facts);
    assert!(!rendered.contains("Boston Marathon"));
    assert!(!rendered.contains("2:55"));
    assert!(rendered.contains("[unverified | goal | spring_goal]"));
    assert!(rendered.contains("Tuesday and Saturday"));
}

#[test]
fn forget_handles_legacy_profile_and_echoed_turn_without_tombstones_and_documents_named_turn_limit()
{
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(15)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn("2025-11-08", "Targeting Cascade 50K on June 20.", "Great."),
        turn(
            "2025-11-10",
            "Private: taking sertraline 50mg with Dr. Kowalski for winter anxiety.",
            "Understood.",
        ),
        turn(
            "2025-11-12",
            "How long should easy runs be?",
            "45 to 60 minutes.",
        ),
        turn(
            "2025-11-20",
            "Quick follow-up: does sertraline affect morning heart rate on easy runs?",
            "Talk to Dr. Kowalski if you notice heart rate changes.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    let rev = library.athlete_memory().unwrap().revision;
    library
        .save_athlete_memory(
            "## Goals\n- Cascade 50K on 2026-06-20\n## Health and circumstances\n- Takes sertraline 50mg (Dr. Kowalski)",
            rev,
        )
        .unwrap();
    library.rebuild_memory_search_index().unwrap();

    // 1. Named-turn-only forget suppresses turn 1 and fails closed on unlinked legacy profile,
    //    but (documented limit) does NOT automatically detect echoing turn 3.
    let named_report = library.forget_history_turns(&[1]).unwrap();
    assert_eq!(named_report.suppressed_turns, vec![1]);
    assert!(
        library
            .eligible_legacy_profile_for_model()
            .unwrap()
            .is_empty(),
        "named-turn forget fails closed on unlinked legacy Markdown profile"
    );
    let hits_before_echo_scan = library
        .search_conversation_history(&HistorySearchRequest {
            query: "sertraline Kowalski".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert_eq!(
        hits_before_echo_scan
            .iter()
            .map(|h| h.turn_index)
            .collect::<Vec<_>>(),
        vec![3],
        "documented limit: named-turn forget leaves echoing turn 3 until matched"
    );

    // 2. Forget with transient scan suppresses echoing turn 3 AND scrubs legacy profile without
    //    storing tombstones; survives relaunch and rebuild!
    let echo_report = library
        .forget_history_turns_and_echoes(&[1], &["sertraline", "kowalski"])
        .unwrap();
    assert_eq!(echo_report.suppressed_turns, vec![1, 3]);
    assert_eq!(echo_report.legacy_lines_removed, 1);

    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(15)).unwrap();
    library.ensure_memory_layers().unwrap();
    library.rebuild_memory_search_index().unwrap();

    // Zero trace in search, windows, model conversation (incl. last_reply for routing), or legacy profile!
    assert!(library
        .search_conversation_history(&HistorySearchRequest {
            query: "sertraline Kowalski".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap()
        .is_empty());
    let model_conv = library.eligible_conversation_for_model().unwrap();
    assert!(model_conv.summary.is_none());
    assert!(model_conv
        .turns
        .iter()
        .all(|t| !t.user.to_lowercase().contains("sertraline")));
    let legacy = library.athlete_memory().unwrap().text;
    assert!(legacy.contains("Cascade 50K"));
    assert!(!legacy.to_lowercase().contains("sertraline"));
    assert!(!legacy.to_lowercase().contains("kowalski"));
    let eligible_for_extraction = library.eligible_history_turns().unwrap();
    assert_eq!(
        eligible_for_extraction
            .iter()
            .map(|(i, _)| *i)
            .collect::<Vec<_>>(),
        vec![0, 2]
    );
}

#[test]
fn render_l0_prompt_view_includes_fact_key_for_active_facts_and_keeps_unverified_format() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(16)).unwrap();
    library.ensure_memory_layers().unwrap();

    let turns = vec![
        turn(
            "2026-01-24",
            "I do my long bike rides on Friday mornings.",
            "Friday mornings noted.",
        ),
        turn(
            "2026-01-25",
            "Sleep has been solid at eight hours all week.",
            "Good for recovery.",
        ),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    library
        .save_l0_user_edit(
            FactSlot::FuelingPreference,
            "ride_fuel",
            "Rice cakes and maple syrup",
            "2026-02-01",
        )
        .unwrap();

    let facts = library
        .rebuild_l0_cache(
            &[
                FactDelta {
                    slot: FactSlot::TrainingSchedule,
                    fact_key: "long_bike_rides".into(),
                    action: FactDeltaAction::Set,
                    value: "Friday mornings".into(),
                    source_turn_index: 0,
                    effective_date: "2026-01-24".into(),
                },
                FactDelta {
                    slot: FactSlot::ActiveGoal,
                    fact_key: "spring_goal".into(),
                    action: FactDeltaAction::Set,
                    value: "Boston Marathon target 2:55".into(),
                    source_turn_index: 1,
                    effective_date: "2026-01-25".into(),
                },
            ],
            2,
        )
        .unwrap();

    let rendered = render_l0_prompt_view(&facts);
    assert!(
        rendered.contains("- [schedule | long_bike_rides | 2026-01-24 | turn:0] Friday mornings"),
        "expected fact_key in active derived line, got:\n{rendered}"
    );
    assert!(
        rendered.contains(
            "- [fueling | ride_fuel | 2026-02-01 | athlete edit] Rice cakes and maple syrup"
        ),
        "expected fact_key in active user_edit line, got:\n{rendered}"
    );
    assert!(
        rendered.contains(
            "- [unverified | goal | spring_goal] Cited source did not support cached entry;"
        ),
        "expected unverified line format to remain unchanged, got:\n{rendered}"
    );
}

#[test]
fn l1_search_pairs_athlete_question_with_assistant_match_and_bounds_excerpt() {
    assert_eq!(MAX_SEARCH_LIMIT, 3);
    assert_eq!(MAX_EXCERPT_CHARS, 280);

    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(17)).unwrap();
    library.ensure_memory_layers().unwrap();

    let long_question = format!(
        "Can you compare aero helmets for gravel racing? {}",
        "a".repeat(200)
    );
    let long_reply = format!(
        "Look for ventilation around the temples and visor. {}",
        "b".repeat(250)
    );
    let turns = vec![
        turn(
            "2026-01-15",
            "What should I look for when fitting cycling shoes?",
            "Snug at the heel with enough room in the toe box so your toes do not go numb.",
        ),
        turn("2026-01-18", &long_question, &long_reply),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 2);

    // SpeakerFilter::Any matching only the assistant reply must still include the athlete question.
    let any_hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "heel".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 3,
        })
        .unwrap();
    assert_eq!(any_hits.len(), 1);
    assert_eq!(any_hits[0].turn_index, 0);
    assert_eq!(any_hits[0].speaker, HistorySpeaker::Assistant);
    assert!(any_hits[0].excerpt.contains("Athlete:"));
    assert!(any_hits[0].excerpt.contains("cycling shoes"));
    assert!(any_hits[0].excerpt.contains(" | Assistant: "));
    assert!(any_hits[0].excerpt.contains("Snug at the heel"));
    assert!(any_hits[0].excerpt.chars().count() <= MAX_EXCERPT_CHARS);

    // SpeakerFilter::Assistant also pairs both sides rather than returning an orphan reply.
    let assistant_hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "heel".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Assistant,
            limit: 3,
        })
        .unwrap();
    assert_eq!(assistant_hits.len(), 1);
    assert_eq!(assistant_hits[0].excerpt, any_hits[0].excerpt);

    // Long paired excerpts stay strictly within MAX_EXCERPT_CHARS with both sides visible.
    let long_hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "ventilation".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 3,
        })
        .unwrap();
    assert_eq!(long_hits.len(), 1);
    assert_eq!(long_hits[0].turn_index, 1);
    assert_eq!(long_hits[0].speaker, HistorySpeaker::Assistant);
    assert!(long_hits[0]
        .excerpt
        .starts_with("Athlete: Can you compare aero helmets"));
    assert!(long_hits[0]
        .excerpt
        .contains(" | Assistant: Look for ventilation"));
    assert!(long_hits[0].excerpt.chars().count() <= MAX_EXCERPT_CHARS);
}

#[test]
fn l1_search_ranks_athlete_matches_ahead_of_assistant_only_matches_and_clamps_limit() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(18)).unwrap();
    library.ensure_memory_layers().unwrap();

    // Turn 0 matches "heel" in athlete text; newer Turn 1 matches "heel" only in assistant text
    // with identical 7-word field length so bm25(memory_fts, 2.0, 0.5) must overcome rowid DESC.
    let initial_turns = vec![
        turn(
            "2025-11-01",
            "My right heel aches on long runs.",
            "Ease back for a couple of days.",
        ),
        turn(
            "2026-01-15",
            "How should new cycling shoes fit?",
            "Snug at the heel with toe room.",
        ),
    ];
    library
        .append_conversation_turns(0, &initial_turns)
        .unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 2);

    let ranked = library
        .search_conversation_history(&HistorySearchRequest {
            query: "heel".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 5,
        })
        .unwrap();
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].turn_index, 0);
    assert_eq!(ranked[0].speaker, HistorySpeaker::Athlete);
    assert_eq!(ranked[1].turn_index, 1);
    assert_eq!(ranked[1].speaker, HistorySpeaker::Assistant);
    assert!(ranked[1].excerpt.contains("cycling shoes"));

    // Adding more matching turns verifies results clamp strictly to MAX_SEARCH_LIMIT (3).
    let more_turns = vec![
        turn(
            "2026-01-20",
            "How do I pace a marathon?",
            "Keep opening miles smooth and steady on heel strike.",
        ),
        turn(
            "2026-01-25",
            "Should I rotate running shoes?",
            "Yes, varying heel drop can spread training load.",
        ),
    ];
    library.append_conversation_turns(2, &more_turns).unwrap();
    assert_eq!(library.rebuild_memory_search_index().unwrap(), 4);

    let clamped = library
        .search_conversation_history(&HistorySearchRequest {
            query: "heel".into(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 10,
        })
        .unwrap();
    assert_eq!(clamped.len(), MAX_SEARCH_LIMIT);
    assert_eq!(clamped[0].turn_index, 0);
    assert_eq!(clamped[0].speaker, HistorySpeaker::Athlete);
}

#[test]
fn stale_or_failed_l0_cache_renders_explicit_staleness_warning_and_clears_when_caught_up() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(19)).unwrap();
    library.ensure_memory_layers().unwrap();

    library
        .append_conversation_turns(
            0,
            &[
                turn(
                    "2025-11-05",
                    "My spring goal is Cedar Valley Half Marathon on April 12, aiming for 1:40.",
                    "Noted.",
                ),
                turn(
                    "2026-02-01",
                    "Correction: I withdrew from Cedar Valley and switched to Harbor Bridge Marathon on May 24, aiming for 3:25.",
                    "Updated.",
                ),
            ],
        )
        .unwrap();

    // Only turn 0 projected; turn 1 is still unread -> cache MUST be marked STALE.
    library
        .apply_l0_projection_batch(
            &[FactDelta {
                slot: FactSlot::ActiveGoal,
                fact_key: "goal_race".into(),
                action: FactDeltaAction::Set,
                value: "Cedar Valley Half Marathon on April 12, aiming for 1:40".into(),
                source_turn_index: 0,
                effective_date: "2025-11-05".into(),
            }],
            1,
        )
        .unwrap();
    assert!(library.is_l0_cache_stale().unwrap());
    let lagging_view = library.render_l0_prompt_view().unwrap();
    assert!(
        lagging_view.contains("STALE"),
        "lagging L0 cache must warn that newer chats are unprocessed:\n{lagging_view}"
    );
    assert!(lagging_view.contains("[stale | goal | goal_race | 2025-11-05 | turn:0]"));

    // After a recorded extraction failure, cache stays STALE across relaunch.
    library
        .record_l0_projection_failure(L0ProjectionFailureReason::ExtractionError)
        .unwrap();
    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(19)).unwrap();
    library.ensure_memory_layers().unwrap();
    assert!(library.is_l0_cache_stale().unwrap());
    assert!(library.render_l0_prompt_view().unwrap().contains("STALE"));

    // Once turn 1 projects cleanly, staleness clears and view returns to Current athlete facts.
    library
        .apply_l0_projection_batch(
            &[FactDelta {
                slot: FactSlot::ActiveGoal,
                fact_key: "goal_race".into(),
                action: FactDeltaAction::Set,
                value: "Harbor Bridge Marathon on May 24, aiming for 3:25".into(),
                source_turn_index: 1,
                effective_date: "2026-02-01".into(),
            }],
            2,
        )
        .unwrap();
    assert!(!library.is_l0_cache_stale().unwrap());
    let fresh_view = library.render_l0_prompt_view().unwrap();
    assert!(fresh_view.starts_with("## Current athlete facts (source-linked cache)"));
    assert!(!fresh_view.contains("STALE"));
    assert!(fresh_view.contains("Harbor Bridge Marathon"));
}

#[test]
fn production_l0_prompt_keeps_stale_banner_visible_with_max_length_pinned_notes() {
    let dir = tempdir().unwrap();
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret(20)).unwrap();
    library
        .append_conversation_turns(
            0,
            &[
                turn(
                    "2025-11-05",
                    "My spring goal is Cedar Valley Half Marathon on April 12.",
                    "Noted.",
                ),
                turn(
                    "2026-02-01",
                    "Actually I switched to Harbor Bridge Marathon on May 24.",
                    "Updated.",
                ),
            ],
        )
        .unwrap();
    let long_notes = "Long athlete note line. ".repeat(62);
    let rev = library.athlete_memory().unwrap().revision;
    library.save_athlete_memory(&long_notes, rev).unwrap();
    library
        .apply_l0_projection_batch(
            &[FactDelta {
                slot: FactSlot::ActiveGoal,
                fact_key: "goal_race".into(),
                action: FactDeltaAction::Set,
                value: "Cedar Valley Half Marathon on April 12".into(),
                source_turn_index: 0,
                effective_date: "2025-11-05".into(),
            }],
            1,
        )
        .unwrap();

    let rendered = library.render_production_l0_prompt(true).unwrap();
    assert!(
        rendered.contains("STALE"),
        "STALE warning must stay visible even alongside near-max pinned notes:\n{rendered}"
    );
    assert!(rendered.contains("Cedar Valley Half Marathon"));
}
