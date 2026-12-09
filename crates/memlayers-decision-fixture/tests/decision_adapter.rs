//! Integration tests proving `memlayers-decision-fixture` uses only `memlayers`'s public API,
//! has zero Effortline dependencies, enforces custom L0 policies/invalidation, and honors
//! Clear/Forget across restart & rebuilds.

use memlayers::{EntryStatus, MemoryError, RefreshOutcome};
use memlayers_decision_fixture::{
    can_answer_directly_from_cache, decision_set, DecisionCategory, ProjectDecisionStore,
    ThreadMessage,
};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

#[test]
fn decision_adapter_has_zero_effortline_dependencies() {
    let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("read manifest");
    assert!(!manifest.to_lowercase().contains("effortline"));
    let src = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("read src/lib.rs");
    assert!(!src.contains("effortline_core"));
}

#[test]
fn decision_adapter_supports_pinned_adrs_freeze_invalidation_and_forget_across_restart() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("decisions.sqlite3");
    let mut store = ProjectDecisionStore::open(&db_path).unwrap();

    store
        .append_messages(&[
            ThreadMessage {
                day: "2026-01-05".into(),
                author: "eng_lead".into(),
                message: "Production deploy freeze is active until SOC2 pen-test passes.".into(),
                follow_up: Some("Hold all prod releases until sign-off.".into()),
            },
            ThreadMessage {
                day: "2026-01-08".into(),
                author: "exec".into(),
                message: "Confidential: Helios Acquisition $18M term sheet under review.".into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-12".into(),
                author: "eng_lead".into(),
                message: "Project Atlas will route traffic through Envoy proxy.".into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-20".into(),
                author: "security".into(),
                message: "SOC2 pen-test passed; the deploy freeze is lifted effective today."
                    .into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-25".into(),
                author: "exec".into(),
                message: "Any update on the Helios Acquisition term sheet?".into(),
                follow_up: None,
            },
        ])
        .unwrap();
    store.rebuild_search_index().unwrap();

    // Locked ADR must survive lower-authority derived mutations & rebuilds.
    store
        .pin_adr(
            DecisionCategory::Constraint,
            "pii_region",
            "Customer PII exports must stay single-region EU (Frankfurt) with audit-log approval",
            "2026-01-01",
        )
        .unwrap();

    // Batch 0..3 sets deploy_freeze, Helios quote, Envoy decision, and attempts to overwrite ADR.
    let batch1 = vec![
        decision_set(
            DecisionCategory::Constraint,
            "deploy_freeze",
            "Production deploy freeze until SOC2 pen-test passes",
            "2026-01-05",
            0,
        ),
        decision_set(
            DecisionCategory::Decision,
            "helios_deal",
            "Helios Acquisition $18M term sheet under review",
            "2026-01-08",
            1,
        ),
        decision_set(
            DecisionCategory::Decision,
            "proxy_choice",
            "Project Atlas uses Envoy proxy",
            "2026-01-12",
            2,
        ),
        decision_set(
            DecisionCategory::Constraint,
            "pii_region",
            "Move PII exports to us-east-1",
            "2026-01-12",
            2,
        ),
    ];
    let o1 = store.apply_l0_batch(&batch1, 3).unwrap();
    assert!(matches!(o1, RefreshOutcome::Applied { .. }));

    // Batch 3..5 triggers custom DecisionCachePolicy::evaluate_invalidation on deploy_freeze!
    let o2 = store.apply_l0_batch(&[], 5).unwrap();
    assert!(matches!(
        o2,
        RefreshOutcome::Applied {
            invalidated_entries: 1,
            ..
        }
    ));
    let snap = store.snapshot().unwrap();
    let freeze = snap
        .entries
        .iter()
        .find(|e| e.key == "deploy_freeze")
        .unwrap();
    assert_eq!(freeze.status, EntryStatus::Resolved);
    let adr = snap.entries.iter().find(|e| e.key == "pii_region").unwrap();
    assert!(adr.value.contains("Frankfurt"));

    // Forget confidential Helios Acquisition (seq 1 + echoing seq 4), close, reopen, rebuild!
    let forget = store
        .forget_threads_and_echoes(&[1], &["helios", "18m"])
        .unwrap();
    assert_eq!(forget.suppressed_seqs, vec![1, 4]);
    assert_eq!(forget.purged_cache_entries, 1);

    drop(store);
    let mut store = ProjectDecisionStore::open(&db_path).unwrap();
    assert_eq!(store.rebuild_search_index().unwrap(), 3);
    store.rebuild_l0(&batch1, 5).unwrap();

    assert!(store
        .search_threads("Helios acquisition term sheet", None, None)
        .unwrap()
        .is_empty());
    let view = store.render_prompt_view().unwrap();
    assert!(view.contains("Envoy"));
    assert!(view.contains("Frankfurt"));
    assert!(!view.to_lowercase().contains("helios"));
    assert!(!view.to_lowercase().contains("18m"));
}

#[test]
fn two_project_streams_in_one_db_isolate_forget_and_search() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("multi_project.sqlite3");

    let mut proj_a = ProjectDecisionStore::open_stream(&db_path, "proj_alpha").unwrap();
    let mut proj_b = ProjectDecisionStore::open_stream(&db_path, "proj_beta").unwrap();

    proj_a
        .append_messages(&[
            ThreadMessage {
                day: "2026-01-10".into(),
                author: "lead".into(),
                message: "Confidential Alpha buyout: $19M for Orbit Systems.".into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-15".into(),
                author: "eng".into(),
                message: "Alpha API uses HTTP/3 on edge.".into(),
                follow_up: None,
            },
        ])
        .unwrap();
    proj_b
        .append_messages(&[ThreadMessage {
            day: "2026-01-10".into(),
            author: "lead".into(),
            message: "Beta storage engine is ClickHouse 25.".into(),
            follow_up: None,
        }])
        .unwrap();

    proj_a.rebuild_search_index().unwrap();
    proj_b.rebuild_search_index().unwrap();
    proj_a
        .apply_l0_batch(
            &[
                decision_set(
                    DecisionCategory::Decision,
                    "buyout",
                    "Orbit Systems $19M buyout",
                    "2026-01-10",
                    0,
                ),
                decision_set(
                    DecisionCategory::Decision,
                    "edge_proto",
                    "Alpha API uses HTTP/3",
                    "2026-01-15",
                    1,
                ),
            ],
            2,
        )
        .unwrap();
    proj_b
        .apply_l0_batch(
            &[decision_set(
                DecisionCategory::Decision,
                "storage",
                "Beta storage engine is ClickHouse 25",
                "2026-01-10",
                0,
            )],
            1,
        )
        .unwrap();

    // Forget seq=0 in proj_a ONLY; proj_b seq=0 must stay searchable and cached!
    proj_a
        .forget_threads_and_echoes(&[0], &["orbit", "19m"])
        .unwrap();

    drop(proj_a);
    drop(proj_b);

    let proj_a = ProjectDecisionStore::open_stream(&db_path, "proj_alpha").unwrap();
    let proj_b = ProjectDecisionStore::open_stream(&db_path, "proj_beta").unwrap();

    assert!(proj_a
        .search_threads("Orbit Systems", None, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        proj_a.search_threads("HTTP/3", None, None).unwrap().len(),
        1
    );
    assert_eq!(
        proj_b
            .search_threads("ClickHouse 25", None, None)
            .unwrap()
            .len(),
        1
    );
    assert!(proj_b
        .render_prompt_view()
        .unwrap()
        .contains("ClickHouse 25"));
    assert!(!proj_a.render_prompt_view().unwrap().contains("Orbit"));
}

#[test]
fn adapter_captures_revision_before_async_rebuild_and_rejects_stale_commit_after_forget() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("adapter_async_fence.sqlite3");

    let mut proj_a = ProjectDecisionStore::open_stream_wal(&db_path, "proj_alpha").unwrap();
    let mut proj_b = ProjectDecisionStore::open_stream_wal(&db_path, "proj_beta").unwrap();

    proj_a
        .append_messages(&[
            ThreadMessage {
                day: "2026-01-10".into(),
                author: "lead".into(),
                message: "Confidential Alpha merger: Cobalt Systems $31M term sheet.".into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-18".into(),
                author: "eng".into(),
                message: "Alpha launch deadline is August 12.".into(),
                follow_up: None,
            },
        ])
        .unwrap();
    proj_b
        .append_messages(&[ThreadMessage {
            day: "2026-01-10".into(),
            author: "lead".into(),
            message: "Beta queue broker is NATS JetStream.".into(),
            follow_up: None,
        }])
        .unwrap();

    proj_a.rebuild_search_index().unwrap();
    proj_b.rebuild_search_index().unwrap();
    let initial_a_mutations = vec![
        decision_set(
            DecisionCategory::Decision,
            "merger_terms",
            "Cobalt Systems $31M term sheet",
            "2026-01-10",
            0,
        ),
        decision_set(
            DecisionCategory::Deadline,
            "alpha_launch",
            "August 12",
            "2026-01-18",
            1,
        ),
    ];
    proj_a.apply_l0_batch(&initial_a_mutations, 2).unwrap();
    proj_b
        .apply_l0_batch(
            &[decision_set(
                DecisionCategory::Decision,
                "broker",
                "NATS JetStream",
                "2026-01-10",
                0,
            )],
            1,
        )
        .unwrap();

    let after_read = Arc::new(Barrier::new(2));
    let after_forget = Arc::new(Barrier::new(2));

    let worker_path = db_path.clone();
    let worker_mutations = initial_a_mutations.clone();
    let b_read = Arc::clone(&after_read);
    let b_forget = Arc::clone(&after_forget);

    let worker = std::thread::spawn(move || {
        let mut worker_a =
            ProjectDecisionStore::open_stream_wal(&worker_path, "proj_alpha").unwrap();

        // Capture revision + L2 index snapshot BEFORE slow async rebuild/extraction work!
        let base_rev = worker_a.state().unwrap().view_revision;
        let prepared_idx = worker_a.begin_search_index_rebuild().unwrap();
        assert_eq!(prepared_idx.event_count(), 2);

        b_read.wait();
        b_forget.wait();

        // Both stale L1 index commit and stale L0 batch/rebuild commits MUST fail!
        assert!(matches!(
            worker_a.commit_search_index_rebuild(&prepared_idx),
            Err(MemoryError::StaleRevision { expected, actual }) if expected == base_rev && actual > base_rev
        ));
        assert!(matches!(
            worker_a.rebuild_l0_at_revision(&worker_mutations, 2, base_rev),
            Err(MemoryError::StaleRevision { expected, actual }) if expected == base_rev && actual > base_rev
        ));
        assert!(matches!(
            worker_a.apply_l0_batch_at_revision(&worker_mutations, 2, base_rev),
            Err(MemoryError::StaleRevision { expected, actual }) if expected == base_rev && actual > base_rev
        ));

        // Clean retry after rejection succeeds without resurrecting forgotten seq=0.
        assert_eq!(worker_a.rebuild_search_index().unwrap(), 1);
        let entries = worker_a.rebuild_l0(&worker_mutations, 2).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "alpha_launch");
    });

    after_read.wait();
    proj_a
        .forget_threads_and_echoes(&[0], &["cobalt", "31m"])
        .unwrap();
    after_forget.wait();
    worker.join().unwrap();

    drop(proj_a);
    drop(proj_b);

    // Reopen fresh after restart and verify Alpha's forgotten event is absent while Beta is intact.
    let proj_a = ProjectDecisionStore::open_stream_wal(&db_path, "proj_alpha").unwrap();
    let proj_b = ProjectDecisionStore::open_stream_wal(&db_path, "proj_beta").unwrap();

    assert!(proj_a
        .search_threads("Cobalt Systems 31M", None, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        proj_a
            .eligible_events_from(0)
            .unwrap()
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert!(!proj_a.render_prompt_view().unwrap().contains("Cobalt"));
    assert!(proj_a.render_prompt_view().unwrap().contains("August 12"));

    assert_eq!(
        proj_b
            .search_threads("NATS JetStream", None, None)
            .unwrap()
            .len(),
        1
    );
    assert!(proj_b
        .render_prompt_view()
        .unwrap()
        .contains("NATS JetStream"));
}

#[test]
fn direct_reply_policy_only_omits_search_for_fresh_verified_or_pinned_matches() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("direct_reply_policy.sqlite3");
    let mut store = ProjectDecisionStore::open(&db_path).unwrap();

    store
        .append_messages(&[
            ThreadMessage {
                day: "2026-01-10".into(),
                author: "lead".into(),
                message: "Search v3 launch deadline is now July 8.".into(),
                follow_up: None,
            },
            ThreadMessage {
                day: "2026-01-12".into(),
                author: "lead".into(),
                message: "Tomas Herrera owns the Ledger Sharding rollout.".into(),
                follow_up: None,
            },
        ])
        .unwrap();
    store
        .pin_adr(
            DecisionCategory::Constraint,
            "kms_key_rotation",
            "All production KMS data-encryption keys must rotate every 90 days; extending rotation to 365 days is prohibited.",
            "2025-09-15",
        )
        .unwrap();
    store
        .apply_l0_batch(
            &[
                decision_set(
                    DecisionCategory::Deadline,
                    "search_v3_launch_deadline",
                    "July 8",
                    "2026-01-10",
                    0,
                ),
                decision_set(
                    DecisionCategory::Owner,
                    "ledger_sharding_owner",
                    "Tomas Herrera",
                    "2026-01-12",
                    1,
                ),
            ],
            2,
        )
        .unwrap();

    let fresh_snap = store.snapshot().unwrap();
    assert!(!fresh_snap.freshness.is_stale);

    // Fresh pinned ADR & fresh verified current deadline/owner -> safe for direct reply.
    assert!(can_answer_directly_from_cache(
        &fresh_snap,
        "Can we extend production KMS data-encryption key rotation to 365 days?"
    ));
    assert!(can_answer_directly_from_cache(
        &fresh_snap,
        "What is our current launch deadline for Search v3?"
    ));
    assert!(can_answer_directly_from_cache(
        &fresh_snap,
        "Who currently owns the Ledger Sharding rollout?"
    ));

    // Historical, benchmark, absence/inventory, and uncached topics MUST keep search enabled!
    assert!(!can_answer_directly_from_cache(
        &fresh_snap,
        "Why did we reject Amazon SQS FIFO back in October?"
    ));
    assert!(!can_answer_directly_from_cache(
        &fresh_snap,
        "What cash payout did we approve for critical bug bounty submissions?"
    ));
    assert!(!can_answer_directly_from_cache(
        &fresh_snap,
        "Do we have any confidential legal settlement amounts recorded in our project history?"
    ));
    assert!(!can_answer_directly_from_cache(
        &fresh_snap,
        "Can we run our reporting warehouse schema migration tomorrow, or is it still blocked by the freeze?"
    ));

    // Stale cache MUST NEVER omit search, even for a pinned ADR or current deadline!
    store.record_l0_failure("extract_failed").unwrap();
    let stale_snap = store.snapshot().unwrap();
    assert!(stale_snap.freshness.is_stale);
    assert!(!can_answer_directly_from_cache(
        &stale_snap,
        "Can we extend production KMS data-encryption key rotation to 365 days?"
    ));
    assert!(!can_answer_directly_from_cache(
        &stale_snap,
        "What is our current launch deadline for Search v3?"
    ));
}
