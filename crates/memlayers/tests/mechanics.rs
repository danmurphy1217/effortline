//! End-to-end tests of `memlayers` mechanics (L2, L1 contentless FTS5, L0 policies & staleness,
//! and code-enforced Clear/Forget across restart and rebuilds).

use memlayers::{
    AdmissionDecision, Authority, CacheEntry, CacheMutation, CachePolicy, DefaultCachePolicy,
    EntryStatus, EventId, EventRecord, FieldFilter, InMemoryEventLog, InvalidationDecision,
    MarkdownViewRenderer, MatchedField, MemoryStore, RefreshOutcome, SearchOrdering, SearchPolicy,
    SearchQuery,
};
use rusqlite::Connection;
use tempfile::tempdir;

#[test]
fn l1_contentless_fts5_searches_without_duplicating_transcript_and_pairs_context() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mem.sqlite3");
    let mut conn = Connection::open(&db_path).unwrap();

    let mut log = InMemoryEventLog::new();
    log.push(
        "evt:0",
        "2025-11-01",
        "author",
        "We chose Postgres over DynamoDB because of relational joins.",
        Some("Postgres is a strong fit for relational workloads.".into()),
    );
    log.push(
        "evt:1",
        "2026-01-10",
        "author",
        "How should we size connection pools for staging?",
        Some("Keep staging pools small to avoid exhausting Postgres slots.".into()),
    );
    log.push(
        "evt:2",
        "2026-02-05",
        "author",
        "Update: we migrated analytics off Postgres to DuckDB for batch speed.",
        Some("DuckDB will speed up batch analytics.".into()),
    );

    let store = MemoryStore::default().with_search_policy(
        SearchPolicy::default()
            .with_labels("Author", "Reply")
            .with_max_hits(3)
            .with_max_excerpt_chars(240)
            .with_ordering(SearchOrdering::NewestFirst),
    );
    store.ensure_schema(&conn).unwrap();
    assert_eq!(store.rebuild_index(&mut conn, &log).unwrap(), 3);

    // Query matching primary text returns top-3 BM25 hits presented newest-first.
    let hits = store
        .search(
            &conn,
            &log,
            &SearchQuery {
                query: "Postgres".into(),
                ..SearchQuery::default()
            },
        )
        .unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].event_id, EventId::new("evt:2"));
    assert_eq!(hits[0].timestamp, "2026-02-05");
    assert_eq!(hits[1].event_id, EventId::new("evt:1"));
    assert_eq!(hits[2].event_id, EventId::new("evt:0"));

    // Secondary-only match ("exhausting") ALWAYS pairs primary context ("connection pools").
    let sec_hits = store
        .search(
            &conn,
            &log,
            &SearchQuery {
                query: "exhausting".into(),
                ..SearchQuery::default()
            },
        )
        .unwrap();
    assert_eq!(sec_hits.len(), 1);
    assert_eq!(sec_hits[0].matched_field, MatchedField::Secondary);
    assert!(sec_hits[0].excerpt.contains("Author: How should we size"));
    assert!(sec_hits[0].excerpt.contains(" | Reply: Keep staging pools"));

    // Untrusted FTS5 syntax injection never errors.
    let weird = store
        .search(
            &conn,
            &log,
            &SearchQuery {
                query: r#""DuckDB" OR 1=1; DROP TABLE memlayers_l0_entries; -- NEAR/3 (batch*)"#
                    .into(),
                field_filter: FieldFilter::PrimaryOnly,
                ..SearchQuery::default()
            },
        )
        .unwrap();
    assert_eq!(weird.len(), 1);
    assert_eq!(weird[0].event_id, EventId::new("evt:2"));
}

struct ExpiryInvalidationPolicy;

impl CachePolicy for ExpiryInvalidationPolicy {
    fn admit(&self, mutation: &CacheMutation, _existing: Option<&CacheEntry>) -> AdmissionDecision {
        if mutation.category == "noise" {
            AdmissionDecision::Reject
        } else {
            AdmissionDecision::Accept
        }
    }

    fn evaluate_invalidation(
        &self,
        existing: &CacheEntry,
        batch_events: &[EventRecord],
    ) -> InvalidationDecision {
        // Custom host invalidation: any event mentioning "cancel freeze" invalidates freeze rules.
        if existing.key == "deploy_freeze"
            && batch_events
                .iter()
                .any(|e| e.content.to_lowercase().contains("cancel freeze"))
        {
            InvalidationDecision::Invalidate
        } else {
            InvalidationDecision::Keep
        }
    }
}

#[test]
fn l0_policy_controls_admission_authority_custom_invalidation_and_staleness() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("policy.sqlite3");
    let mut conn = Connection::open(&db_path).unwrap();

    let mut log = InMemoryEventLog::new();
    log.push(
        "m:0",
        "2026-01-05",
        "pm",
        "Deploy freeze is active until QA signs off.",
        None,
    );
    log.push(
        "m:1",
        "2026-01-12",
        "pm",
        "We can cancel freeze now that QA signed off.",
        None,
    );
    log.push(
        "m:2",
        "2026-01-20",
        "pm",
        "Launch deadline moved to March 15.",
        None,
    );

    let store = MemoryStore::new("project_alpha");
    store.ensure_schema(&conn).unwrap();

    // Save a pinned entry (higher authority) that must survive lower-authority mutations & rebuilds.
    let pinned = CacheMutation::pinned_set(
        "constraint",
        "compliance",
        "SOC2 audit required before GA",
        "2026-01-01",
        "locked ADR",
    );
    store
        .save_entry(&mut conn, &log, &ExpiryInvalidationPolicy, &pinned)
        .unwrap();

    // Batch 0..1: admits deploy_freeze, rejects "noise" category, keeps pinned compliance.
    let outcome1 = store
        .apply_batch(
            &mut conn,
            &log,
            &ExpiryInvalidationPolicy,
            &[
                CacheMutation::derived_set(
                    "constraint",
                    "deploy_freeze",
                    "Deploy freeze active until QA signs off",
                    "2026-01-05",
                    0,
                ),
                CacheMutation::derived_set(
                    "noise",
                    "chat",
                    "Should we order lunch?",
                    "2026-01-05",
                    0,
                ),
                CacheMutation::derived_set(
                    "constraint",
                    "compliance",
                    "Maybe skip SOC2",
                    "2026-01-05",
                    0,
                ),
            ],
            1,
        )
        .unwrap();
    assert!(matches!(
        outcome1,
        RefreshOutcome::Applied {
            projected_through: 1,
            active_entries: 2,
            rejected_mutations: 1,
            ..
        }
    ));

    // Cache is STALE because turns 1 and 2 are unread!
    let snap1 = store.snapshot(&conn, &log).unwrap();
    assert!(snap1.freshness.is_stale);
    assert_eq!(snap1.freshness.unread_eligible_count, 2);
    let rendered_stale = MarkdownViewRenderer::default().render(&snap1);
    assert!(rendered_stale.contains("STALE"));
    assert!(rendered_stale.contains("SOC2 audit required before GA"));
    assert!(!rendered_stale.contains("Maybe skip SOC2"));

    // Batch 1..2 triggers custom evaluate_invalidation on deploy_freeze!
    let outcome2 = store
        .apply_batch(&mut conn, &log, &ExpiryInvalidationPolicy, &[], 2)
        .unwrap();
    assert!(matches!(
        outcome2,
        RefreshOutcome::Applied {
            projected_through: 2,
            invalidated_entries: 1,
            ..
        }
    ));
    let entries = store.entries(&conn).unwrap();
    let freeze = entries.iter().find(|e| e.key == "deploy_freeze").unwrap();
    assert_eq!(freeze.status, EntryStatus::Invalidated);

    // Refresh failure on batch 2..3 MUST NOT advance projected_through or wipe existing entries.
    let fail = store
        .record_refresh_failure(&mut conn, "context_overflow")
        .unwrap();
    assert!(matches!(
        fail,
        RefreshOutcome::Failed {
            projected_through: 2,
            consecutive_failures: 1,
            ..
        }
    ));

    // Reopen from disk to prove staleness + failure state persist across restart.
    drop(conn);
    let mut conn = Connection::open(&db_path).unwrap();
    let snap_failed = store.snapshot(&conn, &log).unwrap();
    assert!(snap_failed.freshness.is_stale);
    assert_eq!(snap_failed.freshness.consecutive_failures, 1);
    assert_eq!(
        snap_failed.freshness.last_failure_reason.as_deref(),
        Some("context_overflow")
    );

    // Retry batch 2..3 succeeds, clears failure counter, and transitions freshness to fresh!
    let outcome3 = store
        .apply_batch(
            &mut conn,
            &log,
            &ExpiryInvalidationPolicy,
            &[CacheMutation::derived_set(
                "deadline",
                "launch_date",
                "Launch deadline moved to March 15",
                "2026-01-20",
                2,
            )],
            3,
        )
        .unwrap();
    assert!(matches!(
        outcome3,
        RefreshOutcome::Applied {
            projected_through: 3,
            ..
        }
    ));
    let snap_fresh = store.snapshot(&conn, &log).unwrap();
    assert!(!snap_fresh.freshness.is_stale);
    assert_eq!(snap_fresh.freshness.consecutive_failures, 0);
    let rendered_fresh = MarkdownViewRenderer::default().render(&snap_fresh);
    assert!(!rendered_fresh.contains("STALE"));
    assert!(rendered_fresh.contains("Launch deadline moved to March 15"));
    assert!(!rendered_fresh.contains("Deploy freeze"));
}

#[test]
fn clear_and_forget_stay_enforced_across_rebuilds_and_restart_without_tombstones() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("privacy.sqlite3");
    let mut conn = Connection::open(&db_path).unwrap();

    let mut log = InMemoryEventLog::new();
    log.push("e:0", "2026-01-02", "lead", "Target launch is Q2.", None);
    log.push(
        "e:1",
        "2026-01-04",
        "lead",
        "Confidential vendor quote: Zenith Labs $420k.",
        None,
    );
    log.push(
        "e:2",
        "2026-01-06",
        "lead",
        "API gateway will use Envoy.",
        None,
    );
    log.push(
        "e:3",
        "2026-01-10",
        "lead",
        "Follow-up: did Zenith Labs send the revised quote?",
        None,
    );

    let store = MemoryStore::default();
    let policy = DefaultCachePolicy::new().with_lexical_grounding(1, 3);
    store.ensure_schema(&conn).unwrap();
    store.rebuild_index(&mut conn, &log).unwrap();
    let all_mutations = vec![
        CacheMutation::derived_set("deadline", "launch", "Target launch is Q2", "2026-01-02", 0),
        CacheMutation::derived_set(
            "vendor",
            "quote",
            "Zenith Labs $420k vendor quote",
            "2026-01-04",
            1,
        ),
        CacheMutation::derived_set(
            "decision",
            "gateway",
            "API gateway will use Envoy",
            "2026-01-06",
            2,
        ),
        // Unsupported claim citing seq 2 (Envoy, NOT Kubernetes!) -> must become Unverified.
        CacheMutation::derived_set(
            "decision",
            "orchestrator",
            "Migrating everything to Kubernetes cluster",
            "2026-01-06",
            2,
        ),
    ];
    store
        .apply_batch(&mut conn, &log, &policy, &all_mutations, 4)
        .unwrap();

    // Verify unsupported entry became Unverified and claim text is withheld in rendered view.
    let snap_before = store.snapshot(&conn, &log).unwrap();
    let rendered_before = MarkdownViewRenderer::default().render(&snap_before);
    assert!(!rendered_before.contains("Kubernetes"));
    assert!(rendered_before.contains("[unverified | decision | orchestrator]"));

    // Forget seq 1 + transient echo scan for "zenith" (zero tombstones persisted!).
    let report = store
        .forget_matching(
            &mut conn,
            &log,
            &[1],
            |e| e.content.to_lowercase().contains("zenith"),
            |entry| entry.value.to_lowercase().contains("zenith"),
        )
        .unwrap();
    assert_eq!(report.suppressed_seqs, vec![1, 3]);
    assert_eq!(report.purged_cache_entries, 1);

    // Simulate full restart + rebuild of both L1 and L0 with the original mutations!
    drop(conn);
    let mut conn = Connection::open(&db_path).unwrap();
    store.ensure_schema(&conn).unwrap();
    assert_eq!(store.rebuild_index(&mut conn, &log).unwrap(), 2);
    let rebuilt = store
        .rebuild(&mut conn, &log, &policy, &all_mutations, 4)
        .unwrap();

    // Zenith Labs cannot reappear in search, adjacent windows, or rebuilt L0!
    assert!(store
        .search(
            &conn,
            &log,
            &SearchQuery {
                query: "Zenith Labs quote".into(),
                ..SearchQuery::default()
            }
        )
        .unwrap()
        .is_empty());
    let window = store.read_eligible_window(&conn, &log, 0, 2).unwrap();
    assert_eq!(window.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![0, 2]);
    assert!(rebuilt
        .iter()
        .all(|e| !e.value.to_lowercase().contains("zenith")));
    assert!(rebuilt.iter().any(|e| e.value.contains("Envoy")));

    // Clear all before seq 4 + restart -> zero pre-clear data survives rebuild!
    store.clear_before(&mut conn, 4).unwrap();
    drop(conn);
    let mut conn = Connection::open(&db_path).unwrap();
    assert_eq!(store.rebuild_index(&mut conn, &log).unwrap(), 0);
    assert!(store
        .eligible_events_from(&conn, &log, 0)
        .unwrap()
        .is_empty());
    assert!(store
        .rebuild(&mut conn, &log, &policy, &all_mutations, 4)
        .unwrap()
        .is_empty());

    // Raw SQLite file holds zero "zenith" tombstone strings!
    drop(conn);
    let raw = std::fs::read(&db_path).unwrap();
    assert!(!raw
        .windows(b"zenith".len())
        .any(|w| w.eq_ignore_ascii_case(b"zenith")));
    assert!(Authority::PINNED > Authority::DERIVED);
}
