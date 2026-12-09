//! End-to-end tests of `memlayers` mechanics (L2, L1 contentless FTS5, L0 policies & staleness,
//! and code-enforced Clear/Forget across restart and rebuilds).

use memlayers::{
    AdmissionDecision, Authority, CacheEntry, CacheMutation, CachePolicy, DefaultCachePolicy,
    EntryStatus, EventId, EventRecord, FieldFilter, InMemoryEventLog, InvalidationDecision,
    MarkdownViewRenderer, MatchedField, MemoryError, MemoryStore, MutationAction, RefreshOutcome,
    SearchOrdering, SearchPolicy, SearchQuery,
};
use rusqlite::Connection;
use std::sync::{Arc, Barrier};
use std::time::Duration;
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

#[test]
fn two_stream_forget_rejects_stale_rebuild_and_isolates_sibling_stream() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shared_streams.sqlite3");

    let open_wal = |path: &std::path::Path| {
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON;")
            .unwrap();
        conn
    };

    // Two distinct project streams sharing ONE SQLite DB with overlapping sequence numbers 0, 1, 2.
    let mut log_a = InMemoryEventLog::new();
    log_a.push(
        "alpha:0",
        "2026-01-10",
        "lead",
        "Confidential Alpha deal: Zenith buyout approved at $24M.",
        None,
    );
    log_a.push(
        "alpha:1",
        "2026-01-18",
        "lead",
        "Alpha launch target is Q3 2026.",
        None,
    );
    log_a.push(
        "alpha:2",
        "2026-02-01",
        "eng",
        "Alpha backend runs on Rust 1.90.",
        None,
    );

    let mut log_b = InMemoryEventLog::new();
    // Same seq=0 and seq=1 as Stream A!
    log_b.push(
        "beta:0",
        "2026-01-05",
        "lead",
        "Beta primary database is Postgres 16.",
        None,
    );
    log_b.push(
        "beta:1",
        "2026-01-20",
        "lead",
        "Beta release owner is Elena Vance.",
        None,
    );

    let store_a = MemoryStore::new("project_alpha");
    let store_b = MemoryStore::new("project_beta");
    let policy = DefaultCachePolicy::new().with_lexical_grounding(1, 3);

    let mut conn_main = open_wal(&db_path);
    store_a.ensure_schema(&conn_main).unwrap();
    store_b.ensure_schema(&conn_main).unwrap();

    // Seed both streams' L1 FTS5 indexes and L0 caches before concurrent Forget.
    assert_eq!(store_a.rebuild_index(&mut conn_main, &log_a).unwrap(), 3);
    assert_eq!(store_b.rebuild_index(&mut conn_main, &log_b).unwrap(), 2);

    let mutations_a = vec![
        CacheMutation::derived_set(
            "decision",
            "deal_terms",
            "Zenith buyout approved at $24M",
            "2026-01-10",
            0,
        ),
        CacheMutation::derived_set(
            "deadline",
            "launch_target",
            "Alpha launch target is Q3 2026",
            "2026-01-18",
            1,
        ),
    ];
    let mutations_b = vec![
        CacheMutation::derived_set(
            "decision",
            "primary_db",
            "Beta primary database is Postgres 16",
            "2026-01-05",
            0,
        ),
        CacheMutation::derived_set(
            "owner",
            "release_owner",
            "Beta release owner is Elena Vance",
            "2026-01-20",
            1,
        ),
    ];
    store_a
        .apply_batch(&mut conn_main, &log_a, &policy, &mutations_a, 3)
        .unwrap();
    store_b
        .apply_batch(&mut conn_main, &log_b, &policy, &mutations_b, 2)
        .unwrap();

    let state_b_before = store_b.state(&conn_main).unwrap();
    let entries_b_before = store_b.entries(&conn_main).unwrap();

    // Deterministic two-phase barrier choreography (zero sleeps!):
    // 1. Worker A reads Stream A's L2 + revision BEFORE Forget, then waits at `after_read`.
    // 2. Main thread runs Forget(seq=0) on Stream A, then waits at `after_forget`.
    // 3. Worker A resumes and tries to publish its stale L1 index and stale L0 rebuild/batch,
    //    which MUST fail with `MemoryError::StaleRevision`, then retries cleanly.
    let after_read = Arc::new(Barrier::new(2));
    let after_forget = Arc::new(Barrier::new(2));

    let worker_db = db_path.clone();
    let worker_log_a = log_a.clone();
    let worker_store_a = store_a.clone();
    let worker_mutations_a = mutations_a.clone();
    let b_read = Arc::clone(&after_read);
    let b_forget = Arc::clone(&after_forget);

    let worker = std::thread::spawn(move || {
        let mut conn_worker = Connection::open(&worker_db).unwrap();
        conn_worker.busy_timeout(Duration::from_secs(5)).unwrap();
        let worker_policy = DefaultCachePolicy::new().with_lexical_grounding(1, 3);

        // Read Stream A BEFORE Forget happens.
        let base_rev = worker_store_a.state(&conn_worker).unwrap().view_revision;
        let prepared_index = worker_store_a
            .begin_index_rebuild(&conn_worker, &worker_log_a)
            .unwrap();
        assert_eq!(prepared_index.event_count(), 3);
        assert_eq!(prepared_index.base_revision(), base_rev);

        // Pause here while main thread executes Forget(seq=0) on Stream A.
        b_read.wait();
        b_forget.wait();

        // Resuming stale work built against `base_rev` MUST be rejected!
        let stale_index_err = worker_store_a
            .commit_index_rebuild(&mut conn_worker, &prepared_index)
            .expect_err("stale L1 index rebuild must be rejected after Forget");
        assert!(matches!(
            stale_index_err,
            MemoryError::StaleRevision { expected, actual } if expected == base_rev && actual > base_rev
        ));

        let stale_rebuild_err = worker_store_a
            .rebuild_at_revision(
                &mut conn_worker,
                &worker_log_a,
                &worker_policy,
                &worker_mutations_a,
                3,
                base_rev,
            )
            .expect_err("stale L0 rebuild must be rejected after Forget");
        assert!(matches!(
            stale_rebuild_err,
            MemoryError::StaleRevision { expected, actual } if expected == base_rev && actual > base_rev
        ));

        let stale_batch_err = worker_store_a
            .apply_batch_at_revision(
                &mut conn_worker,
                &worker_log_a,
                &worker_policy,
                &worker_mutations_a,
                3,
                base_rev,
            )
            .expect_err("stale L0 batch must be rejected after Forget");
        assert!(matches!(
            stale_batch_err,
            MemoryError::StaleRevision { expected, actual } if expected == base_rev && actual > base_rev
        ));

        // Clean retry after rejection succeeds and MUST NOT restore seq=0!
        assert_eq!(
            worker_store_a
                .rebuild_index(&mut conn_worker, &worker_log_a)
                .unwrap(),
            2
        );
        let retried_entries = worker_store_a
            .rebuild(
                &mut conn_worker,
                &worker_log_a,
                &worker_policy,
                &worker_mutations_a,
                3,
            )
            .unwrap();
        assert_eq!(retried_entries.len(), 1);
        assert_eq!(retried_entries[0].key, "launch_target");
    });

    // Wait until Worker A has read seq=0 into memory.
    after_read.wait();

    // Forget seq=0 ("Zenith") in Stream A only.
    let report_a = store_a
        .forget_matching(
            &mut conn_main,
            &log_a,
            &[0],
            |e| e.content.to_lowercase().contains("zenith"),
            |entry| entry.value.to_lowercase().contains("zenith"),
        )
        .unwrap();
    assert_eq!(report_a.suppressed_seqs, vec![0]);
    assert_eq!(report_a.purged_cache_entries, 1);

    // Release Worker A to attempt stale publish + clean retry.
    after_forget.wait();
    worker.join().expect("worker thread completed cleanly");

    // Checkpoint WAL and close all connections to simulate full restart.
    conn_main
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn_main);

    // Reopen fresh after restart and verify BOTH streams!
    let conn_reopened = open_wal(&db_path);

    // 1) Stream A's forgotten seq=0 is absent from history, window, search, and cache.
    let eligible_a = store_a
        .eligible_events_from(&conn_reopened, &log_a, 0)
        .unwrap();
    assert_eq!(
        eligible_a.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    let window_a = store_a
        .read_eligible_window(&conn_reopened, &log_a, 0, 1)
        .unwrap();
    assert_eq!(window_a.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1]);
    assert!(store_a
        .search(
            &conn_reopened,
            &log_a,
            &SearchQuery {
                query: "Zenith buyout 24M".into(),
                ..SearchQuery::default()
            }
        )
        .unwrap()
        .is_empty());
    let entries_a = store_a.entries(&conn_reopened).unwrap();
    assert_eq!(entries_a.len(), 1);
    assert_eq!(entries_a[0].key, "launch_target");
    assert!(entries_a[0].value.contains("Q3 2026"));

    // 2) Stream A's unrelated facts remain searchable and intact.
    let rust_hits_a = store_a
        .search(
            &conn_reopened,
            &log_a,
            &SearchQuery {
                query: "Rust 1.90".into(),
                ..SearchQuery::default()
            },
        )
        .unwrap();
    assert_eq!(rust_hits_a.len(), 1);
    assert_eq!(rust_hits_a[0].event_id, EventId::new("alpha:2"));

    // 3) Stream B (overlapping seq=0 & seq=1!) is 100% UNCHANGED in state, search, and cache!
    assert_eq!(store_b.state(&conn_reopened).unwrap(), state_b_before);
    assert!(store_b
        .suppressed_sequences(&conn_reopened)
        .unwrap()
        .is_empty());
    assert_eq!(store_b.entries(&conn_reopened).unwrap(), entries_b_before);
    let eligible_b = store_b
        .eligible_events_from(&conn_reopened, &log_b, 0)
        .unwrap();
    assert_eq!(
        eligible_b.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![0, 1]
    );
    let pg_hits_b = store_b
        .search(
            &conn_reopened,
            &log_b,
            &SearchQuery {
                query: "Postgres 16".into(),
                ..SearchQuery::default()
            },
        )
        .unwrap();
    assert_eq!(pg_hits_b.len(), 1);
    assert_eq!(pg_hits_b[0].event_id, EventId::new("beta:0"));
    assert!(pg_hits_b[0].excerpt.contains("Postgres 16"));

    // 4) Zero leaked "zenith" bytes remain on disk in the database file.
    conn_reopened
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn_reopened);
    let raw = std::fs::read(&db_path).unwrap();
    assert!(!raw
        .windows(b"zenith".len())
        .any(|w| w.eq_ignore_ascii_case(b"zenith")));
}

#[test]
fn default_policy_lifecycle_guards_block_missing_close_and_accidental_reopen() {
    let mut conn = Connection::open_in_memory().unwrap();
    let store = MemoryStore::new("lifecycle_guard");
    store.ensure_schema(&conn).unwrap();

    let mut log = InMemoryEventLog::new();
    log.push(
        "ev:0",
        "2026-01-05",
        "Finance",
        "Granted $3,200 CAM waiver for Eval Lot 1 only.",
        None,
    );
    log.push(
        "ev:1",
        "2026-01-28",
        "Finance",
        "Revoked Eval Lot 1 CAM waiver; standard fee applies.",
        None,
    );
    log.push(
        "ev:2",
        "2026-02-10",
        "Sales",
        "Buyer asked whether the Eval Lot 1 CAM waiver still applies.",
        None,
    );
    log.push(
        "ev:3",
        "2026-03-01",
        "Finance",
        "Explicitly regranted $3,200 CAM waiver for PO-9900.",
        None,
    );

    let policy = DefaultCachePolicy::new()
        .allow_categories(["exception", "constraint"])
        .block_reopening_closed(true)
        .with_regrant_metadata("explicit_regrant")
        .with_lexical_grounding(1, 3);

    // 1) Resolve / Invalidate on missing keys must be rejected by DefaultCachePolicy.
    let missing_close = vec![
        CacheMutation::derived_resolve("exception", "missing_waiver", "closed", "2026-01-05", 0),
        CacheMutation {
            category: "constraint".into(),
            key: "missing_constraint".into(),
            action: MutationAction::Invalidate,
            value: "invalidated".into(),
            effective_at: "2026-01-05".into(),
            authority: Authority::DERIVED,
            pinned: false,
            provenance_label: "derived".into(),
            source_seqs: vec![0],
            metadata: None,
        },
    ];
    let outcome0 = store
        .apply_batch(&mut conn, &log, &policy, &missing_close, 1)
        .unwrap();
    assert!(matches!(
        outcome0,
        RefreshOutcome::Applied {
            active_entries: 0,
            rejected_mutations: 2,
            ..
        }
    ));

    // 2) Pin an authoritative rule and verify derived updates cannot touch it.
    let pinned = CacheMutation::pinned_set(
        "constraint",
        "standard_policy",
        "Standard fee applies unless written waiver exists.",
        "2025-09-01",
        "contract_rule",
    );
    store.save_entry(&mut conn, &log, &policy, &pinned).unwrap();

    // 3) Grant and revoke in the same batch -> ends Resolved (not Active).
    let grant_and_revoke = vec![
        CacheMutation::derived_set(
            "exception",
            "cam_waiver",
            "Granted $3,200 CAM waiver for Eval Lot 1 only",
            "2026-01-05",
            0,
        ),
        CacheMutation::derived_resolve(
            "exception",
            "cam_waiver",
            "Revoked Eval Lot 1 CAM waiver",
            "2026-01-28",
            1,
        ),
        CacheMutation::derived_set(
            "constraint",
            "standard_policy",
            "Derived attempt to overwrite pinned rule",
            "2026-01-28",
            1,
        ),
    ];
    store
        .apply_batch(&mut conn, &log, &policy, &grant_and_revoke, 2)
        .unwrap();
    let entries_after_revoke = store.entries(&conn).unwrap();
    let waiver = entries_after_revoke
        .iter()
        .find(|e| e.key == "cam_waiver")
        .unwrap();
    assert_eq!(waiver.status, EntryStatus::Resolved);
    let rule = entries_after_revoke
        .iter()
        .find(|e| e.key == "standard_policy")
        .unwrap();
    assert!(rule.pinned);
    assert!(rule.value.contains("Standard fee applies"));

    // 4) Casual inquiry (equal-authority derived Set without explicit_regrant) CANNOT reopen!
    let accidental_reopen = vec![CacheMutation::derived_set(
        "exception",
        "cam_waiver",
        "Eval Lot 1 CAM waiver still applies",
        "2026-02-10",
        2,
    )];
    store
        .apply_batch(&mut conn, &log, &policy, &accidental_reopen, 3)
        .unwrap();
    let waiver_still_closed = store
        .entries(&conn)
        .unwrap()
        .into_iter()
        .find(|e| e.key == "cam_waiver")
        .unwrap();
    assert_eq!(waiver_still_closed.status, EntryStatus::Resolved);

    // 5) Explicit source-backed regrant (matching metadata + grounded in seq=3) DOES reopen!
    let explicit_regrant = vec![CacheMutation::derived_set(
        "exception",
        "cam_waiver",
        "Explicitly regranted $3,200 CAM waiver for PO-9900",
        "2026-03-01",
        3,
    )
    .with_metadata("explicit_regrant")];
    store
        .apply_batch(&mut conn, &log, &policy, &explicit_regrant, 4)
        .unwrap();
    let waiver_regranted = store
        .entries(&conn)
        .unwrap()
        .into_iter()
        .find(|e| e.key == "cam_waiver")
        .unwrap();
    assert_eq!(waiver_regranted.status, EntryStatus::Active);
    assert_eq!(waiver_regranted.effective_at, "2026-03-01");
    assert_eq!(waiver_regranted.source_ids, vec![EventId::new("ev:3")]);
}
