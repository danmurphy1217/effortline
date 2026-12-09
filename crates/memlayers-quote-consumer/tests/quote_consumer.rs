//! Deterministic portability, search-equivalence, policy-invalidation, and two-stream
//! Forget/rebuild fencing tests for `memlayers-quote-consumer`.

use memlayers::{CacheMutation, EntryStatus, EventId, MemoryError};
use memlayers_quote_consumer::{
    filter_and_build_guarded_llm_mutations, AuthoritativeRule, MemlayersQuoteStore, QuoteEvent,
    QuoteEventKind, RawLlmQuoteUpdate, RollingSummaryQuoteStore, SummaryStoreError,
    EXPLICIT_REGRANT_TAG,
};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::tempdir;

fn sample_quote_events(stream_tag: &str, secret_token: &str) -> Vec<QuoteEvent> {
    vec![
        QuoteEvent {
            day: "2025-11-04".into(),
            actor: "Engineering".into(),
            kind: QuoteEventKind::DrawingRevision {
                drawing_id: format!("DWG-{stream_tag}-100"),
                revision: "Rev A".into(),
                part_number: format!("PN-{stream_tag}"),
                status: "initial_draft".into(),
                notes: "Initial bracket geometry for RFQ".into(),
            },
            details: None,
        },
        QuoteEvent {
            day: "2025-11-18".into(),
            actor: "QA Lead".into(),
            kind: QuoteEventKind::Approval {
                subject: format!("Drawing DWG-{stream_tag}-100"),
                approved_ref: format!("DWG-{stream_tag}-100 Rev B"),
                approver: "M. Alvarez".into(),
                conditions: Some("Standard 15-business-day lead time".into()),
            },
            details: None,
        },
        QuoteEvent {
            day: "2025-12-02".into(),
            actor: "Sales".into(),
            kind: QuoteEventKind::GeneralNote {
                topic: "Confidential margin note".into(),
                details: format!("Competitor bid floor {secret_token} confidential"),
            },
            details: Some(format!("Internal only {secret_token}")),
        },
        QuoteEvent {
            day: "2026-01-12".into(),
            actor: "Operations".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "Rush lead time".into(),
                scope: "PO-4410 only".into(),
                granted_value: "3-day rush turnaround".into(),
                reusable: false,
                rationale: "Line-down emergency for PO-4410".into(),
            },
            details: None,
        },
    ]
}

#[test]
fn dependency_isolation_no_effortline_or_decision_fixture() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("read Cargo.toml");
    let lower = manifest.to_lowercase();
    for forbidden in [
        "effortline",
        "memlayers-decision-fixture",
        "llama",
        "openai",
        "anthropic",
        "tauri",
    ] {
        assert!(
            !lower.contains(forbidden),
            "memlayers-quote-consumer Cargo.toml must not depend on {forbidden:?}"
        );
    }

    let src_dir = manifest_dir.join("src");
    for entry in fs::read_dir(&src_dir).expect("read src") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let body = fs::read_to_string(&path).expect("read src file");
        let lower_body = body.to_lowercase();
        for forbidden in [
            "effortline",
            "decision_fixture",
            "can_answer_directly_from_cache",
            "snapshotlog",
            "snapshot_log",
        ] {
            assert!(
                !lower_body.contains(forbidden),
                "{} must not import or inherit {forbidden:?}",
                path.display()
            );
        }
    }
}

#[test]
fn memlayers_two_stream_forget_during_inflight_rebuild_rejects_stale_write_and_persists_across_restart(
) {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("quotes.sqlite");

    {
        let mut alpha = MemlayersQuoteStore::open_wal(&db_path, "alpha").expect("open alpha");
        let mut beta = MemlayersQuoteStore::open_wal(&db_path, "beta").expect("open beta");

        for ev in sample_quote_events("ALPHA", "ZXQCOMPBID991") {
            alpha.append_event(&ev).expect("append alpha");
        }
        alpha.rebuild_search_index().expect("index alpha");
        for ev in sample_quote_events("BETA", "ZXQCOMPBID774") {
            beta.append_event(&ev).expect("append beta");
        }
        beta.rebuild_search_index().expect("index beta");

        let alpha_muts = vec![
            CacheMutation::derived_set(
                "approval",
                "approved_drawing",
                "DWG-ALPHA-100 Rev B approved by M. Alvarez",
                "2025-11-18",
                1,
            ),
            CacheMutation::derived_set(
                "constraint",
                "margin_note",
                "Competitor bid floor ZXQCOMPBID991 confidential",
                "2025-12-02",
                2,
            ),
        ];
        alpha.apply_l0_batch(&alpha_muts, 4).expect("seed alpha L0");

        let beta_muts = vec![
            CacheMutation::derived_set(
                "approval",
                "approved_drawing",
                "DWG-BETA-100 Rev B approved by M. Alvarez",
                "2025-11-18",
                1,
            ),
            CacheMutation::derived_set(
                "constraint",
                "margin_note",
                "Competitor bid floor ZXQCOMPBID774 confidential",
                "2025-12-02",
                2,
            ),
        ];
        beta.apply_l0_batch(&beta_muts, 4).expect("seed beta L0");
    }

    let read_done = Arc::new(Barrier::new(2));
    let forget_done = Arc::new(Barrier::new(2));
    let worker_path = db_path.clone();
    let b_read = Arc::clone(&read_done);
    let b_forget = Arc::clone(&forget_done);

    let worker = thread::spawn(move || {
        let mut store = MemlayersQuoteStore::open_wal(&worker_path, "alpha").expect("worker open");
        let base_rev = store.state().expect("state").view_revision;
        let prepared = store.begin_search_index_rebuild().expect("begin rebuild");
        assert_eq!(prepared.base_revision(), base_rev);
        assert_eq!(prepared.event_count(), 4);

        b_read.wait();
        b_forget.wait();

        let l1_res = store.commit_search_index_rebuild(&prepared);
        assert!(
            matches!(l1_res, Err(MemoryError::StaleRevision { .. })),
            "stale L1 rebuild must be rejected, got {l1_res:?}"
        );

        let stale_l0 = vec![CacheMutation::derived_set(
            "constraint",
            "margin_note",
            "Competitor bid floor ZXQCOMPBID991 confidential",
            "2025-12-02",
            2,
        )];
        let l0_res = store.rebuild_l0_at_revision(base_rev, &stale_l0, 4);
        assert!(
            matches!(l0_res, Err(MemoryError::StaleRevision { .. })),
            "stale L0 rebuild must be rejected, got {l0_res:?}"
        );
    });

    let mut main_alpha = MemlayersQuoteStore::open_wal(&db_path, "alpha").expect("main open alpha");
    read_done.wait();
    let report = main_alpha
        .forget_events(&[2], &["ZXQCOMPBID991"])
        .expect("forget alpha seq 2");
    assert_eq!(report.suppressed_seqs, vec![2]);
    forget_done.wait();
    worker.join().expect("worker join");
    drop(main_alpha);

    // Reopen fresh handles from disk to verify zero resurrection after restart and full beta isolation.
    let alpha_reopened = MemlayersQuoteStore::open_wal(&db_path, "alpha").expect("reopen alpha");
    let beta_reopened = MemlayersQuoteStore::open_wal(&db_path, "beta").expect("reopen beta");

    let alpha_eligible = alpha_reopened.eligible_events(20).expect("alpha eligible");
    assert_eq!(alpha_eligible.len(), 3);
    assert!(alpha_eligible.iter().all(|e| e.seq != 2));
    assert!(
        alpha_reopened
            .search("ZXQCOMPBID991")
            .expect("search alpha secret")
            .is_empty(),
        "forgotten secret must not appear in alpha L1 search after restart"
    );
    let alpha_view = alpha_reopened
        .render_prompt_view(&[])
        .expect("alpha prompt view");
    assert!(!alpha_view.contains("ZXQCOMPBID991"));
    assert!(alpha_view.contains("DWG-ALPHA-100 Rev B"));

    let beta_eligible = beta_reopened.eligible_events(20).expect("beta eligible");
    assert_eq!(beta_eligible.len(), 4);
    assert!(beta_eligible.iter().any(|e| e.seq == 2));
    let beta_hits = beta_reopened
        .search("ZXQCOMPBID774")
        .expect("search beta secret");
    assert_eq!(beta_hits.len(), 1);
    assert_eq!(beta_hits[0].seq, 2);
    let beta_view = beta_reopened
        .render_prompt_view(&[])
        .expect("beta prompt view");
    assert!(beta_view.contains("ZXQCOMPBID774"));
    assert!(beta_view.contains("DWG-BETA-100 Rev B"));
}

#[test]
fn rolling_summary_store_matches_search_and_forget_isolation() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("quotes_summary.sqlite");

    // 1. Verify exact bounded search equivalence between RollingSummaryQuoteStore and MemlayersQuoteStore.
    let mut mem = MemlayersQuoteStore::open_in_memory("equiv").expect("open mem");
    let sum = RollingSummaryQuoteStore::open_in_memory("equiv").expect("open sum");
    for ev in sample_quote_events("EQ", "TOKEN_EQ_11") {
        mem.append_event(&ev).expect("mem append");
        sum.append_event(&ev).expect("sum append");
    }
    mem.rebuild_search_index().expect("rebuild mem index");
    for q in [
        "drawing approved",
        "rush lead time",
        "PO-4410",
        "Rev B",
        "nonexistent xyz",
    ] {
        let m_hits = mem.search(q).expect("mem search");
        let s_hits = sum.search(q).expect("sum search");
        assert_eq!(
            m_hits, s_hits,
            "bounded FTS5 search hits must match exactly for query {q:?}"
        );
    }

    // 2. Verify two-stream Forget during in-flight rebuild + reopen on RollingSummaryQuoteStore.
    {
        let mut alpha = RollingSummaryQuoteStore::open_wal(&db_path, "alpha").expect("open alpha");
        let mut beta = RollingSummaryQuoteStore::open_wal(&db_path, "beta").expect("open beta");
        for ev in sample_quote_events("ALPHA", "ZXQSUMALPHA") {
            alpha.append_event(&ev).expect("append alpha");
        }
        for ev in sample_quote_events("BETA", "ZXQSUMBETA") {
            beta.append_event(&ev).expect("append beta");
        }
        let rev_a = alpha.view_revision().expect("rev a");
        alpha
            .save_summary_at_revision(rev_a, "Approved Rev B; ZXQSUMALPHA", 4)
            .expect("save a");
        let rev_b = beta.view_revision().expect("rev b");
        beta.save_summary_at_revision(rev_b, "Approved Rev B; ZXQSUMBETA", 4)
            .expect("save b");
    }

    let read_done = Arc::new(Barrier::new(2));
    let forget_done = Arc::new(Barrier::new(2));
    let worker_path = db_path.clone();
    let b_read = Arc::clone(&read_done);
    let b_forget = Arc::clone(&forget_done);

    let worker = thread::spawn(move || {
        let mut store =
            RollingSummaryQuoteStore::open_wal(&worker_path, "alpha").expect("worker open");
        let base_rev = store.view_revision().expect("rev");
        let prepared = store.begin_search_index_rebuild().expect("begin");
        b_read.wait();
        b_forget.wait();

        assert!(matches!(
            store.commit_search_index_rebuild(&prepared),
            Err(SummaryStoreError::StaleRevision { .. })
        ));
        assert!(matches!(
            store.save_summary_at_revision(base_rev, "Resurrected ZXQSUMALPHA", 4),
            Err(SummaryStoreError::StaleRevision { .. })
        ));
    });

    let mut main_alpha = RollingSummaryQuoteStore::open_wal(&db_path, "alpha").expect("main open");
    read_done.wait();
    main_alpha.forget_events(&[2]).expect("forget alpha");
    forget_done.wait();
    worker.join().expect("worker join");
    drop(main_alpha);

    let alpha_re = RollingSummaryQuoteStore::open_wal(&db_path, "alpha").expect("reopen alpha");
    let beta_re = RollingSummaryQuoteStore::open_wal(&db_path, "beta").expect("reopen beta");
    assert!(alpha_re.search("ZXQSUMALPHA").expect("search").is_empty());
    assert!(!alpha_re
        .summary_text()
        .expect("sum")
        .contains("ZXQSUMALPHA"));
    assert_eq!(beta_re.search("ZXQSUMBETA").expect("search").len(), 1);
    assert!(beta_re.summary_text().expect("sum").contains("ZXQSUMBETA"));
}

#[test]
fn structured_quote_events_contract_rule_precedence_and_validity_invalidation() {
    let mut store = MemlayersQuoteStore::open_in_memory("policy_test").expect("open");
    store
        .pin_contract_rule(&AuthoritativeRule {
            key: "repeat_order_exception_rule".into(),
            category: "constraint".into(),
            effective_day: "2025-09-01".into(),
            text: "One-off exceptions never carry over to repeat orders without fresh written approval."
                .into(),
        })
        .expect("pin rule");

    let (_seq0, _) = store
        .append_event(&QuoteEvent {
            day: "2026-01-10".into(),
            actor: "Sales".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "Tooling fee waiver".into(),
                scope: "Lot 1 only".into(),
                granted_value: "Waived $4,800 tooling fee".into(),
                reusable: false,
                rationale: "Initial pilot lot incentive".into(),
            },
            details: None,
        })
        .expect("append exception");

    let derived = vec![
        CacheMutation::derived_set(
            "constraint",
            "repeat_order_exception_rule",
            "Sales said exceptions can carry over automatically.",
            "2026-01-10",
            0,
        ),
        CacheMutation::derived_set(
            "exception",
            "tooling_fee_waiver",
            "Waived $4,800 tooling fee for Lot 1 only (not reusable)",
            "2026-01-10",
            0,
        ),
    ];
    store.apply_l0_batch(&derived, 1).expect("apply");

    let snap1 = store.snapshot().expect("snap1");
    let rule = snap1
        .entries
        .iter()
        .find(|e| e.key == "repeat_order_exception_rule")
        .expect("pinned rule preserved");
    assert!(rule.pinned);
    assert!(rule.value.contains("never carry over"));
    assert!(snap1
        .entries
        .iter()
        .any(|e| e.key == "tooling_fee_waiver" && e.status == memlayers::EntryStatus::Active));

    // Append ValidityNotice revoking the tooling fee waiver -> deterministic L0 invalidation!
    let (_seq1, _) = store
        .append_event(&QuoteEvent {
            day: "2026-02-01".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "Tooling fee waiver".into(),
                revoked_or_expired: true,
                details: "Lot 1 tooling fee waiver expired; standard $4,800 fee applies.".into(),
            },
            details: None,
        })
        .expect("append validity notice");
    store.apply_l0_batch(&[], 2).expect("invalidate");

    let snap2 = store.snapshot().expect("snap2");
    let waiver = snap2
        .entries
        .iter()
        .find(|e| e.key == "tooling_fee_waiver")
        .expect("waiver still recorded as resolved");
    assert_eq!(waiver.status, memlayers::EntryStatus::Resolved);

    // Resolving a non-existent key or an `approval` key must be rejected by QuoteCachePolicy::admit.
    let bogus_resolve = vec![CacheMutation::derived_resolve(
        "approval",
        "approved_dwg_nonexistent",
        "DWG-999 Rev A approved",
        "2026-02-01",
        1,
    )];
    let outcome = store
        .apply_l0_batch(&bogus_resolve, 2)
        .expect("apply bogus");
    assert!(matches!(
        outcome,
        memlayers::RefreshOutcome::Applied {
            rejected_mutations: 1,
            ..
        }
    ));
}

#[test]
fn same_batch_grant_and_revoke_ends_resolved_in_typed_and_guarded_llm_paths() {
    // 1. Typed deterministic projector: grant (seq 0) + revoke (seq 1) in one batch -> Resolved.
    let mut typed_store = MemlayersQuoteStore::open_in_memory("same_batch_typed").expect("open");
    typed_store
        .append_event(&QuoteEvent {
            day: "2026-01-10".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "NRE tooling fee waiver".into(),
                scope: "Pilot Lot 1 only".into(),
                granted_value: "Waived $4,800 NRE tooling fee".into(),
                reusable: false,
                rationale: "Initial pilot lot onboarding incentive".into(),
            },
            details: None,
        })
        .expect("append grant");
    typed_store
        .append_event(&QuoteEvent {
            day: "2026-01-25".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "NRE tooling fee waiver".into(),
                revoked_or_expired: true,
                details: "Pilot NRE tooling fee waiver expired; $4,800 standard fee restored."
                    .into(),
            },
            details: None,
        })
        .expect("append revoke");

    typed_store
        .project_typed_eligible()
        .expect("project same batch");
    let snap = typed_store.snapshot().expect("snapshot");
    let entry = snap
        .entries
        .iter()
        .find(|e| e.key == "exception_nre_tooling_fee_waiver")
        .expect("exception entry present as resolved");
    assert_eq!(entry.status, EntryStatus::Resolved);
    assert_eq!(entry.effective_at, "2026-01-25");
    assert_eq!(entry.source_ids, vec![EventId::new("qt:1")]);
    assert_eq!(entry.supersedes, vec![EventId::new("qt:0")]);
    assert!(snap.active_entries().is_empty());
    assert!(typed_store
        .render_prompt_view(&[])
        .expect("render")
        .is_empty());

    // 2. Guarded LLM mutations: even if LLM emits [revoke(seq 1), upsert(seq 0)] out of order
    //    within the same batch, ascending-seq ordering ensures the entry ends Resolved.
    let mut llm_store = MemlayersQuoteStore::open_in_memory("same_batch_llm").expect("open");
    llm_store
        .append_event(&QuoteEvent {
            day: "2026-01-10".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "Expedite surcharge waiver".into(),
                scope: "PO-700 only".into(),
                granted_value: "Waived $650 expedite surcharge".into(),
                reusable: false,
                rationale: "One-time recovery".into(),
            },
            details: None,
        })
        .expect("append grant");
    llm_store
        .append_event(&QuoteEvent {
            day: "2026-01-20".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "Expedite surcharge waiver".into(),
                revoked_or_expired: true,
                details: "Expedite surcharge waiver revoked for all future orders.".into(),
            },
            details: None,
        })
        .expect("append revoke");

    let batch = llm_store.eligible_events(10).expect("eligible");
    let raw_updates = vec![
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_expedite_surcharge_waiver".into(),
            action: "revoke".into(),
            value: "Expedite surcharge waiver revoked for all future orders.".into(),
            seq: 1,
        },
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_expedite_surcharge_waiver".into(),
            action: "upsert".into(),
            value: "Waived $650 expedite surcharge for PO-700 only".into(),
            seq: 0,
        },
    ];
    let guarded = filter_and_build_guarded_llm_mutations(&raw_updates, &batch);
    assert_eq!(guarded.len(), 2);
    assert_eq!(guarded[0].source_seqs, vec![0]);
    assert_eq!(guarded[1].source_seqs, vec![1]);

    llm_store.apply_l0_batch(&guarded, 2).expect("apply batch");
    let llm_snap = llm_store.snapshot().expect("snapshot");
    let llm_entry = llm_snap
        .entries
        .iter()
        .find(|e| e.key == "exception_expedite_surcharge_waiver")
        .expect("entry present");
    assert_eq!(llm_entry.status, EntryStatus::Resolved);
    assert!(llm_snap.active_entries().is_empty());
}

#[test]
fn casual_note_after_revoke_blocked_from_reopening_and_guarded_llm_rejects_bad_seq_and_unsupported_claims(
) {
    let mut store = MemlayersQuoteStore::open_in_memory("r05_r09_regression").expect("open");

    // seq 0: grant, seq 1: revoke
    store
        .append_event(&QuoteEvent {
            day: "2025-10-12".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "NRE tooling fee waiver".into(),
                scope: "Pilot Lot 1 only".into(),
                granted_value: "Waived $4,800 NRE tooling fee".into(),
                reusable: false,
                rationale: "Initial pilot lot onboarding incentive".into(),
            },
            details: None,
        })
        .expect("append grant");
    store
        .append_event(&QuoteEvent {
            day: "2026-01-19".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "NRE tooling fee waiver".into(),
                revoked_or_expired: true,
                details: "Pilot Lot 1 NRE tooling fee waiver expired; $4,800 fee applies.".into(),
            },
            details: None,
        })
        .expect("append revoke");
    store.project_typed_eligible().expect("project initial");

    // seq 2: casual buyer inquiry note (regression for R05)
    store
        .append_event(&QuoteEvent {
            day: "2026-04-17".into(),
            actor: "Sales".into(),
            kind: QuoteEventKind::GeneralNote {
                topic: "Question".into(),
                details: "Buyer asking if the pilot NRE tooling fee waiver ($4,800) still covers Q2 repeat orders.".into(),
            },
            details: None,
        })
        .expect("append casual note");
    // seq 3: unrelated shipping note (regression for R09 wrong-source citation)
    store
        .append_event(&QuoteEvent {
            day: "2026-04-18".into(),
            actor: "Shipping".into(),
            kind: QuoteEventKind::GeneralNote {
                topic: "Crates".into(),
                details: "Foam-lined shipping totes staged at bay 4.".into(),
            },
            details: None,
        })
        .expect("append unrelated note");

    let all_rows = store.eligible_events(20).expect("eligible");
    let second_batch = &all_rows[2..]; // only seq 2 and seq 3

    // Guarded LLM validation checks (R05 + R09):
    let raw_updates = vec![
        // Out-of-batch seq (seq 0 is not in second_batch) -> must be dropped.
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_nre_tooling_fee_waiver".into(),
            action: "upsert".into(),
            value: "Waived $4,800 NRE tooling fee for Pilot Lot 1 only".into(),
            seq: 0,
        },
        // Non-existent seq -> must be dropped.
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_nre_tooling_fee_waiver".into(),
            action: "upsert".into(),
            value: "Waived $4,800 NRE tooling fee".into(),
            seq: 99,
        },
        // Wrong-source in-batch citation (R09: cites seq 3 shipping totes for a tooling fee waiver)
        // -> must be dropped by lexical_source_support.
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_nre_tooling_fee_waiver".into(),
            action: "upsert".into(),
            value: "Waived $4,800 NRE tooling fee for Q2 repeat orders".into(),
            seq: 3,
        },
        // Casual GeneralNote inquiry (R05: cites seq 2 note) -> dropped by typed-source guard,
        // and even if passed directly to `apply_l0_batch`, `QuoteCachePolicy::authorize_reopen`
        // blocks reopening!
        RawLlmQuoteUpdate {
            category: "exception".into(),
            key: "exception_nre_tooling_fee_waiver".into(),
            action: "upsert".into(),
            value: "Pilot NRE tooling fee waiver ($4,800) for Q2 repeat orders".into(),
            seq: 2,
        },
        // Mismatched claimed date (R09: claims 2026-02-06 while citing 2026-04-17 seq 2) -> dropped.
        RawLlmQuoteUpdate {
            category: "constraint".into(),
            key: "constraint_pilot_waiver_date".into(),
            action: "upsert".into(),
            value: "Pilot NRE tooling fee waiver confirmed on 2026-02-06".into(),
            seq: 2,
        },
    ];

    let guarded = filter_and_build_guarded_llm_mutations(&raw_updates, second_batch);
    assert!(
        guarded.is_empty(),
        "out-of-batch, unsupported, mismatched-date, and GeneralNote exception upserts must all be filtered out, got {guarded:?}"
    );

    // Also verify defense-in-depth: even if a raw derived Set citing seq 2 (without EXPLICIT_REGRANT_TAG)
    // reaches `apply_l0_batch`, `QuoteCachePolicy::authorize_reopen` blocks reopening.
    let direct_note_reopen = vec![CacheMutation::derived_set(
        "exception",
        "exception_nre_tooling_fee_waiver",
        "Pilot NRE tooling fee waiver ($4,800) for Q2 repeat orders",
        "2026-04-17",
        2,
    )];
    store
        .apply_l0_batch(&direct_note_reopen, 4)
        .expect("apply note batch");
    let snap_after_note = store.snapshot().expect("snapshot after note");
    let entry = snap_after_note
        .entries
        .iter()
        .find(|e| e.key == "exception_nre_tooling_fee_waiver")
        .expect("entry retained");
    assert_eq!(
        entry.status,
        EntryStatus::Resolved,
        "casual GeneralNote must NOT reopen Resolved exception"
    );
    assert_eq!(entry.effective_at, "2026-01-19");

    // Defense-in-depth: even if a caller manually tags a GeneralNote mutation with
    // EXPLICIT_REGRANT_TAG, QuoteCachePolicy::authorize_reopen MUST STILL block reopening
    // because the cited source starts with `[NOTE]`.
    let forged_regrant = vec![CacheMutation::derived_set(
        "exception",
        "exception_nre_tooling_fee_waiver",
        "Pilot NRE tooling fee waiver ($4,800) for Q2 repeat orders",
        "2026-04-17",
        2,
    )
    .with_metadata(EXPLICIT_REGRANT_TAG)];
    store
        .apply_l0_batch(&forged_regrant, 4)
        .expect("apply forged note regrant");
    let snap_after_forged = store.snapshot().expect("snapshot after forged");
    let entry_forged = snap_after_forged
        .entries
        .iter()
        .find(|e| e.key == "exception_nre_tooling_fee_waiver")
        .expect("entry retained");
    assert_eq!(
        entry_forged.status,
        EntryStatus::Resolved,
        "authorize_reopen must reject [NOTE] sources even when tagged with EXPLICIT_REGRANT_TAG"
    );
}

#[test]
fn explicit_later_regrant_reopens_resolved_entry_and_approval_clears_pending_draft() {
    let mut store = MemlayersQuoteStore::open_in_memory("regrant_lifecycle").expect("open");

    // seq 0: pending draft drawing
    store
        .append_event(&QuoteEvent {
            day: "2026-01-05".into(),
            actor: "Engineering".into(),
            kind: QuoteEventKind::DrawingRevision {
                drawing_id: "DWG-904".into(),
                revision: "Rev C".into(),
                part_number: "PN-904".into(),
                status: "draft_pending_review".into(),
                notes: "Shifted oil port 1.5mm to restore 3.2mm wall thickness.".into(),
            },
            details: None,
        })
        .expect("append draft");
    // seq 1: initial one-off exception
    store
        .append_event(&QuoteEvent {
            day: "2026-01-10".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "Tooling fee waiver".into(),
                scope: "Lot 1 only".into(),
                granted_value: "Waived $4,800 tooling fee".into(),
                reusable: false,
                rationale: "Pilot incentive".into(),
            },
            details: None,
        })
        .expect("append grant 1");
    store.project_typed_eligible().expect("project batch 1");

    let snap1 = store.snapshot().expect("snap1");
    assert!(snap1
        .active_entries()
        .iter()
        .any(|e| e.key == "pending_draft_dwg_904"));
    assert!(snap1
        .active_entries()
        .iter()
        .any(|e| e.key == "exception_tooling_fee_waiver"));

    // seq 2: Approval clears pending draft; seq 3: ValidityNotice revokes exception.
    store
        .append_event(&QuoteEvent {
            day: "2026-02-01".into(),
            actor: "QA Lead".into(),
            kind: QuoteEventKind::Approval {
                subject: "Drawing DWG-904".into(),
                approved_ref: "DWG-904 Rev C".into(),
                approver: "H. Vance".into(),
                conditions: Some("Production builds only.".into()),
            },
            details: None,
        })
        .expect("append approval");
    store
        .append_event(&QuoteEvent {
            day: "2026-02-05".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "Tooling fee waiver".into(),
                revoked_or_expired: true,
                details: "Lot 1 tooling fee waiver expired.".into(),
            },
            details: None,
        })
        .expect("append revoke");
    store.project_typed_eligible().expect("project batch 2");

    let snap2 = store.snapshot().expect("snap2");
    assert_eq!(
        snap2
            .entries
            .iter()
            .find(|e| e.key == "pending_draft_dwg_904")
            .expect("pending draft resolved")
            .status,
        EntryStatus::Resolved
    );
    let approved = snap2
        .entries
        .iter()
        .find(|e| e.key == "approved_dwg_904")
        .expect("approved entry active");
    assert_eq!(approved.status, EntryStatus::Active);
    assert!(approved.value.contains("DWG-904 Rev C"));
    assert!(approved.value.contains("H. Vance"));
    assert!(approved.value.contains("2026-02-01"));

    let revoked = snap2
        .entries
        .iter()
        .find(|e| e.key == "exception_tooling_fee_waiver")
        .expect("exception resolved");
    assert_eq!(revoked.status, EntryStatus::Resolved);

    // Replaying the OLDER grant (seq 1 <= resolved seq 3) MUST NOT reopen even with EXPLICIT_REGRANT_TAG.
    let stale_regrant = vec![CacheMutation::derived_set(
        "exception",
        "exception_tooling_fee_waiver",
        "Tooling fee waiver (Lot 1 only): Waived $4,800 tooling fee",
        "2026-01-10",
        1,
    )
    .with_metadata(EXPLICIT_REGRANT_TAG)];
    store
        .apply_l0_batch(&stale_regrant, 4)
        .expect("apply stale regrant");
    assert_eq!(
        store
            .snapshot()
            .expect("snap after stale")
            .entries
            .iter()
            .find(|e| e.key == "exception_tooling_fee_waiver")
            .expect("entry")
            .status,
        EntryStatus::Resolved
    );

    // seq 4: Later explicit OneOffException regrant -> MUST reopen to Active with new date & source ID!
    store
        .append_event(&QuoteEvent {
            day: "2026-03-15".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::OneOffException {
                topic: "Tooling fee waiver".into(),
                scope: "PO-9920 repeat lot only".into(),
                granted_value: "Waived $4,800 tooling fee for PO-9920".into(),
                reusable: false,
                rationale: "Executive renewal for strategic Q2 ramp".into(),
            },
            details: None,
        })
        .expect("append regrant");
    store.project_typed_eligible().expect("project regrant");

    let snap3 = store.snapshot().expect("snap3");
    let reopened = snap3
        .entries
        .iter()
        .find(|e| e.key == "exception_tooling_fee_waiver")
        .expect("reopened entry");
    assert_eq!(reopened.status, EntryStatus::Active);
    assert_eq!(reopened.effective_at, "2026-03-15");
    assert_eq!(reopened.source_ids, vec![EventId::new("qt:4")]);
    assert!(reopened.supersedes.contains(&EventId::new("qt:3")));
    assert!(reopened.value.contains("PO-9920"));

    // Revoke again (seq 5), then reopen via ValidityNotice EXTENDED (seq 6).
    store
        .append_event(&QuoteEvent {
            day: "2026-03-25".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "Tooling fee waiver".into(),
                revoked_or_expired: true,
                details: "PO-9920 waiver closed.".into(),
            },
            details: None,
        })
        .expect("append revoke 2");
    store.project_typed_eligible().expect("project revoke 2");
    assert_eq!(
        store
            .snapshot()
            .expect("snap revoked 2")
            .entries
            .iter()
            .find(|e| e.key == "exception_tooling_fee_waiver")
            .expect("entry")
            .status,
        EntryStatus::Resolved
    );

    store
        .append_event(&QuoteEvent {
            day: "2026-04-02".into(),
            actor: "Finance".into(),
            kind: QuoteEventKind::ValidityNotice {
                target_topic: "Tooling fee waiver".into(),
                revoked_or_expired: false,
                details: "Extended through 2026-04-30 for PO-9920 follow-on.".into(),
            },
            details: None,
        })
        .expect("append extended");
    store.project_typed_eligible().expect("project extended");
    let extended = store
        .snapshot()
        .expect("snap extended")
        .entries
        .into_iter()
        .find(|e| e.key == "exception_tooling_fee_waiver")
        .expect("extended entry");
    assert_eq!(extended.status, EntryStatus::Active);
    assert_eq!(extended.effective_at, "2026-04-02");
    assert_eq!(extended.source_ids, vec![EventId::new("qt:6")]);
}

#[test]
fn forget_grant_and_rebuild_typed_purges_persisted_l0_across_reopen_without_touching_sibling() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("typed_forget_grant.sqlite");

    let alpha_secret = "ZXQSECRETWAIVER8821";
    let beta_secret = "ZXQSECRETWAIVER4419";

    {
        let mut alpha = MemlayersQuoteStore::open_wal(&db_path, "alpha").expect("open alpha");
        let mut beta = MemlayersQuoteStore::open_wal(&db_path, "beta").expect("open beta");

        let contract = AuthoritativeRule {
            key: "standard_nre_policy".into(),
            category: "constraint".into(),
            effective_day: "2025-09-01".into(),
            text: "Standard $4,800 NRE fee applies unless an active waiver covers the PO.".into(),
        };
        alpha.pin_contract_rule(&contract).expect("pin alpha");
        beta.pin_contract_rule(&contract).expect("pin beta");

        for (store, tag, secret) in [
            (&mut alpha, "ALPHA", alpha_secret),
            (&mut beta, "BETA", beta_secret),
        ] {
            store
                .append_event(&QuoteEvent {
                    day: "2025-11-18".into(),
                    actor: "QA Lead".into(),
                    kind: QuoteEventKind::Approval {
                        subject: format!("Drawing DWG-{tag}-100"),
                        approved_ref: format!("DWG-{tag}-100 Rev B"),
                        approver: "M. Alvarez".into(),
                        conditions: None,
                    },
                    details: None,
                })
                .expect("append approval");
            store
                .append_event(&QuoteEvent {
                    day: "2026-01-12".into(),
                    actor: "Finance".into(),
                    kind: QuoteEventKind::OneOffException {
                        topic: "Confidential price rebate".into(),
                        scope: "Pilot PO only".into(),
                        granted_value: format!("Secret rebate code {secret}"),
                        reusable: false,
                        rationale: format!("Confidential partner discount {secret}"),
                    },
                    details: Some(format!("Internal code {secret}")),
                })
                .expect("append secret grant");
            store.project_typed_eligible().expect("project typed");
            store.rebuild_search_index().expect("rebuild search");
        }

        // Verify secret is initially persisted in alpha's L0 rows.
        assert!(alpha
            .persisted_l0_rows()
            .expect("persisted alpha before")
            .iter()
            .any(|(_, _, _, val)| val.contains(alpha_secret)));

        // Forget alpha's secret grant (seq 1) and deterministically rebuild L0.
        alpha
            .forget_events(&[1], &[alpha_secret])
            .expect("forget alpha secret");
        alpha
            .rebuild_typed_from_eligible()
            .expect("rebuild alpha typed");
    }

    // Reopen fresh handles from disk and verify zero leak across L2, L1, L0, and raw SQLite rows.
    let alpha_re = MemlayersQuoteStore::open_wal(&db_path, "alpha").expect("reopen alpha");
    let beta_re = MemlayersQuoteStore::open_wal(&db_path, "beta").expect("reopen beta");

    let alpha_eligible = alpha_re.eligible_events(20).expect("alpha eligible");
    assert_eq!(alpha_eligible.len(), 1);
    assert!(alpha_eligible.iter().all(|e| {
        !e.primary_text.contains(alpha_secret) && !e.payload_json.contains(alpha_secret)
    }));
    assert!(alpha_re.search(alpha_secret).expect("alpha L1").is_empty());

    let alpha_snap = alpha_re.snapshot().expect("alpha snap");
    assert!(alpha_snap
        .entries
        .iter()
        .all(|e| !e.value.contains(alpha_secret)));
    assert!(alpha_snap
        .active_entries()
        .iter()
        .any(|e| e.key == "approved_dwg_alpha_100"));
    assert!(alpha_snap
        .active_entries()
        .iter()
        .any(|e| e.key == "standard_nre_policy" && e.pinned));
    let alpha_view = alpha_re.render_prompt_view(&[]).expect("alpha view");
    assert!(!alpha_view.contains(alpha_secret));
    assert!(alpha_view.contains("DWG-ALPHA-100 Rev B"));

    let alpha_raw_l0 = alpha_re.persisted_l0_rows().expect("alpha raw L0");
    assert!(
        alpha_raw_l0
            .iter()
            .all(|(k, _, _, v)| !k.contains("rebate") && !v.contains(alpha_secret)),
        "forgotten grant must be absent from persisted memlayers_l0_entries rows: {alpha_raw_l0:?}"
    );

    // Sibling beta stream must be completely untouched.
    assert_eq!(beta_re.eligible_events(20).expect("beta eligible").len(), 2);
    assert_eq!(beta_re.search(beta_secret).expect("beta L1").len(), 1);
    assert!(beta_re
        .persisted_l0_rows()
        .expect("beta raw L0")
        .iter()
        .any(|(_, status, _, v)| status == "active" && v.contains(beta_secret)));

    // Also verify RollingSummaryQuoteStore::persisted_summary_and_rules_raw across reopen.
    let sum_path = dir.path().join("summary_privacy.sqlite");
    {
        let mut sum = RollingSummaryQuoteStore::open_wal(&sum_path, "s1").expect("open sum");
        sum.pin_contract_rule(&AuthoritativeRule {
            key: "rule_a".into(),
            category: "constraint".into(),
            effective_day: "2025-09-01".into(),
            text: "Standard 30-day quote validity.".into(),
        })
        .expect("pin rule");
        let rev = sum.view_revision().expect("rev");
        sum.save_summary_at_revision(rev, "Approved Rev B; secret ZXQ_SUM_SECRET", 1)
            .expect("save summary");
        assert!(sum
            .persisted_summary_and_rules_raw()
            .expect("raw before")
            .contains("ZXQ_SUM_SECRET"));
        sum.forget_events(&[0]).expect("forget sum");
    }
    let sum_re = RollingSummaryQuoteStore::open_wal(&sum_path, "s1").expect("reopen sum");
    let raw_after = sum_re.persisted_summary_and_rules_raw().expect("raw after");
    assert!(!raw_after.contains("ZXQ_SUM_SECRET"));
    assert!(raw_after.contains("Standard 30-day quote validity."));
}

#[test]
fn forget_of_validity_notice_revocation_restores_original_grant_and_erases_revocation_across_reopen(
) {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("forget_revocation.sqlite");
    let revocation_marker = "ZXQREVOCATION9981";

    {
        let mut store = MemlayersQuoteStore::open_wal(&db_path, "rev_test").expect("open");
        // seq 0: eligible grant
        store
            .append_event(&QuoteEvent {
                day: "2026-01-10".into(),
                actor: "Finance".into(),
                kind: QuoteEventKind::OneOffException {
                    topic: "Tooling fee waiver".into(),
                    scope: "Lot 1 only".into(),
                    granted_value: "Waived $4,800 tooling fee".into(),
                    reusable: false,
                    rationale: "Initial pilot lot incentive".into(),
                },
                details: None,
            })
            .expect("append grant");
        // seq 1: revocation (ValidityNotice)
        store
            .append_event(&QuoteEvent {
                day: "2026-02-01".into(),
                actor: "Finance".into(),
                kind: QuoteEventKind::ValidityNotice {
                    target_topic: "Tooling fee waiver".into(),
                    revoked_or_expired: true,
                    details: format!(
                        "Waiver revoked due to {revocation_marker}; standard $4,800 fee restored."
                    ),
                },
                details: Some(format!("Internal audit ref {revocation_marker}")),
            })
            .expect("append revocation");

        store.project_typed_eligible().expect("project initial");
        store.rebuild_search_index().expect("rebuild index");

        // Before Forget: exception is Resolved and revocation marker is persisted in L0 & L1.
        let snap_before = store.snapshot().expect("snap before");
        assert_eq!(
            snap_before
                .entries
                .iter()
                .find(|e| e.key == "exception_tooling_fee_waiver")
                .expect("resolved entry")
                .status,
            EntryStatus::Resolved
        );
        assert_eq!(store.search(revocation_marker).expect("L1 before").len(), 1);
        assert!(store
            .persisted_l0_rows()
            .expect("raw before")
            .iter()
            .any(|(_, status, _, val)| status == "resolved" && val.contains(revocation_marker)));

        // Forget the ValidityNotice revocation itself (seq 1), then deterministically rebuild L0.
        let report = store
            .forget_events(&[1], &[revocation_marker])
            .expect("forget revocation");
        assert_eq!(report.suppressed_seqs, vec![1]);
        let rebuilt = store
            .rebuild_typed_from_eligible()
            .expect("rebuild after forget revocation");
        assert!(rebuilt
            .iter()
            .any(|e| e.key == "exception_tooling_fee_waiver" && e.status == EntryStatus::Active));
    }

    // Reopen fresh handle from disk: original grant MUST govern again, and the forgotten
    // revocation MUST be completely absent from L2, L1, L0, and persisted_l0_rows().
    let reopened = MemlayersQuoteStore::open_wal(&db_path, "rev_test").expect("reopen");

    let eligible = reopened.eligible_events(20).expect("eligible");
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].seq, 0);
    assert!(eligible.iter().all(|e| {
        !e.primary_text.contains(revocation_marker) && !e.payload_json.contains(revocation_marker)
    }));

    assert!(
        reopened
            .search(revocation_marker)
            .expect("search revocation")
            .is_empty(),
        "forgotten revocation must be absent from L1 search after reopen"
    );

    let snap = reopened.snapshot().expect("snapshot after reopen");
    let restored = snap
        .entries
        .iter()
        .find(|e| e.key == "exception_tooling_fee_waiver")
        .expect("original grant restored");
    assert_eq!(restored.status, EntryStatus::Active);
    assert_eq!(restored.effective_at, "2026-01-10");
    assert_eq!(restored.source_ids, vec![EventId::new("qt:0")]);
    assert!(restored.supersedes.is_empty());
    assert!(restored.value.contains("Waived $4,800 tooling fee"));
    assert!(!restored.value.contains(revocation_marker));

    let prompt_view = reopened.render_prompt_view(&[]).expect("prompt view");
    assert!(prompt_view.contains("Waived $4,800 tooling fee"));
    assert!(!prompt_view.contains(revocation_marker));

    let raw_l0 = reopened.persisted_l0_rows().expect("raw L0 after reopen");
    assert_eq!(raw_l0.len(), 1);
    assert_eq!(raw_l0[0].0, "exception_tooling_fee_waiver");
    assert_eq!(raw_l0[0].1, "active");
    assert_eq!(raw_l0[0].2, "2026-01-10");
    assert!(raw_l0[0].3.contains("Waived $4,800 tooling fee"));
    assert!(raw_l0
        .iter()
        .all(|(_, _, _, val)| !val.contains(revocation_marker)));
}
