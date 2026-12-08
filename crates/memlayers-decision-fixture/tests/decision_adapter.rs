//! Integration tests proving `memlayers-decision-fixture` uses only `memlayers`'s public API,
//! has zero Effortline dependencies, enforces custom L0 policies/invalidation, and honors
//! Clear/Forget across restart & rebuilds.

use memlayers::{EntryStatus, RefreshOutcome};
use memlayers_decision_fixture::{
    decision_set, DecisionCategory, ProjectDecisionStore, ThreadMessage,
};
use std::fs;
use std::path::Path;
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
