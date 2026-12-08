//! Real SQLCipher integration tests for the three-layer memory experiment (L2/L1/L0 + privacy).

use effortline_core::conversation::{ConversationSummary, ConversationTurn, TurnReply};
use effortline_core::library::{
    ActivityLibrary, LibraryError, LibrarySecret, LibrarySecretProvider, SecretUnavailable,
};
use effortline_core::memory_layers::{
    event_id_for_turn, parse_event_id, render_l0_prompt_view, FactDelta, FactDeltaAction,
    FactOrigin, FactSlot, FactStatus, HistorySearchRequest, HistorySpeaker, SpeakerFilter,
    MAX_EXCERPT_CHARS, MAX_SEARCH_LIMIT,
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
    library
        .save_conversation_summary(&ConversationSummary {
            text: "Sees Dr. Evelyn Vance for propranolol 20mg.".into(),
            turns_covered: 1,
        })
        .unwrap();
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
    library
        .save_conversation_summary(&ConversationSummary {
            text: "Cascade 50K, sertraline 50mg with Dr. Kowalski, oatmeal.".into(),
            turns_covered: 3,
        })
        .unwrap();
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
