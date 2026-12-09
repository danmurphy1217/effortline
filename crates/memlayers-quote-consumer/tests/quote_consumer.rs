//! Deterministic portability, search-equivalence, policy-invalidation, and two-stream
//! Forget/rebuild fencing tests for `memlayers-quote-consumer`.

use memlayers::{CacheMutation, MemoryError};
use memlayers_quote_consumer::{
    AuthoritativeRule, MemlayersQuoteStore, QuoteEvent, QuoteEventKind, RollingSummaryQuoteStore,
    SummaryStoreError,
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
