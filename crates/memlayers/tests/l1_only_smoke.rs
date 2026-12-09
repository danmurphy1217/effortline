//! L1-only smoke tests using `MemoryStore` + `SqlEventLog` with zero `CachePolicy`.
//!
//! Covers:
//! - Bounded search, Forget, and reopen without L0/CachePolicy.
//! - Two-stream isolation + stale prepared-rebuild rejection across Forget (zero-sleep Barrier).
//! - Explicit concurrent-append coverage semantics for `commit_index_rebuild` vs.
//!   `commit_index_rebuild_sql`.

use memlayers::{
    EventId, EventRecord, MemoryError, MemoryStore, SearchOrdering, SearchPolicy, SearchQuery,
    SqlEventLog,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

struct TableSqlLog {
    stream_id: String,
}

impl SqlEventLog for TableSqlLog {
    type Error = rusqlite::Error;

    fn event_count(&self, conn: &Connection) -> Result<u64, Self::Error> {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM l1_smoke_events WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn read_range(
        &self,
        conn: &Connection,
        start_seq: u64,
        limit: usize,
    ) -> Result<Vec<EventRecord>, Self::Error> {
        let mut stmt = conn.prepare(
            "SELECT seq, event_id, day, role, content \
             FROM l1_smoke_events WHERE stream_id = ?1 AND seq >= ?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![&self.stream_id, start_seq as i64, limit as i64],
            |row| {
                Ok(EventRecord {
                    seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    id: EventId::new(row.get::<_, String>(1)?),
                    timestamp: row.get(2)?,
                    role: row.get(3)?,
                    content: row.get(4)?,
                    secondary_content: None,
                })
            },
        )?;
        rows.collect()
    }

    fn get_by_seq(&self, conn: &Connection, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        conn.query_row(
            "SELECT seq, event_id, day, role, content \
             FROM l1_smoke_events WHERE stream_id = ?1 AND seq = ?2",
            params![&self.stream_id, seq as i64],
            |row| {
                Ok(EventRecord {
                    seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    id: EventId::new(row.get::<_, String>(1)?),
                    timestamp: row.get(2)?,
                    role: row.get(3)?,
                    content: row.get(4)?,
                    secondary_content: None,
                })
            },
        )
        .optional()
    }

    fn get_by_id(
        &self,
        conn: &Connection,
        id: &EventId,
    ) -> Result<Option<EventRecord>, Self::Error> {
        conn.query_row(
            "SELECT seq, event_id, day, role, content \
             FROM l1_smoke_events WHERE stream_id = ?1 AND event_id = ?2",
            params![&self.stream_id, id.as_str()],
            |row| {
                Ok(EventRecord {
                    seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    id: EventId::new(row.get::<_, String>(1)?),
                    timestamp: row.get(2)?,
                    role: row.get(3)?,
                    content: row.get(4)?,
                    secondary_content: None,
                })
            },
        )
        .optional()
    }
}

fn open_wal(path: &Path) -> Connection {
    let conn = Connection::open(path).expect("open wal");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA secure_delete = ON;
         CREATE TABLE IF NOT EXISTS l1_smoke_events (
             stream_id TEXT NOT NULL,
             seq INTEGER NOT NULL,
             event_id TEXT NOT NULL,
             day TEXT NOT NULL,
             role TEXT NOT NULL,
             content TEXT NOT NULL,
             PRIMARY KEY (stream_id, seq)
         );",
    )
    .expect("schema");
    conn
}

fn append_row(conn: &Connection, stream_id: &str, seq: i64, day: &str, content: &str) {
    conn.execute(
        "INSERT INTO l1_smoke_events (stream_id, seq, event_id, day, role, content) \
         VALUES (?1, ?2, ?3, ?4, 'user', ?5)",
        params![stream_id, seq, format!("ev:{seq}"), day, content],
    )
    .expect("insert event");
}

#[test]
fn l1_only_bounded_search_forget_reopen_and_barrier_fencing_without_cache_policy() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("l1_only.sqlite");

    {
        let mut conn = open_wal(&db_path);
        let store_a = MemoryStore::new("stream_a").with_search_policy(
            SearchPolicy::default()
                .with_max_hits(2)
                .with_ordering(SearchOrdering::NewestFirst),
        );
        let store_b = MemoryStore::new("stream_b");
        store_a.ensure_schema(&conn).expect("schema a");
        store_b.ensure_schema(&conn).expect("schema b");

        append_row(&conn, "stream_a", 0, "2026-01-01", "Approved bracket rev B");
        append_row(
            &conn,
            "stream_a",
            1,
            "2026-01-02",
            "Private margin floor KXQ441",
        );
        append_row(
            &conn,
            "stream_a",
            2,
            "2026-01-03",
            "Bracket tolerance 0.05mm",
        );

        append_row(&conn, "stream_b", 0, "2026-01-01", "Approved flange rev C");
        append_row(
            &conn,
            "stream_b",
            1,
            "2026-01-02",
            "Private margin floor KXQ882",
        );

        let log_a = TableSqlLog {
            stream_id: "stream_a".into(),
        };
        let log_b = TableSqlLog {
            stream_id: "stream_b".into(),
        };
        assert_eq!(
            store_a.rebuild_index_sql(&mut conn, &log_a).expect("idx a"),
            3
        );
        assert_eq!(
            store_b.rebuild_index_sql(&mut conn, &log_b).expect("idx b"),
            2
        );
    }

    let read_done = Arc::new(Barrier::new(2));
    let forget_done = Arc::new(Barrier::new(2));
    let worker_path = db_path.clone();
    let b_read = Arc::clone(&read_done);
    let b_forget = Arc::clone(&forget_done);

    let worker = thread::spawn(move || {
        let mut conn = open_wal(&worker_path);
        let store_a = MemoryStore::new("stream_a");
        let log_a = TableSqlLog {
            stream_id: "stream_a".into(),
        };
        let prepared = store_a
            .begin_index_rebuild_sql(&conn, &log_a)
            .expect("begin rebuild");
        assert_eq!(prepared.covered_through_seq(), 3);
        b_read.wait();
        b_forget.wait();

        let res = store_a.commit_index_rebuild_sql(&mut conn, &log_a, &prepared);
        assert!(
            matches!(res, Err(MemoryError::StaleRevision { .. })),
            "stale L1 rebuild must be rejected after Forget, got {res:?}"
        );
    });

    let mut main_conn = open_wal(&db_path);
    let store_a = MemoryStore::new("stream_a");
    let log_a = TableSqlLog {
        stream_id: "stream_a".into(),
    };
    read_done.wait();
    let report = store_a
        .forget_sequences_sql(&mut main_conn, &log_a, &[1])
        .expect("forget seq 1");
    assert_eq!(report.suppressed_seqs, vec![1]);
    forget_done.wait();
    worker.join().expect("join");
    drop(main_conn);

    // Reopen fresh connection from disk and verify Forget + sibling isolation.
    let reopened = open_wal(&db_path);
    let store_a = MemoryStore::new("stream_a").with_search_policy(
        SearchPolicy::default()
            .with_max_hits(2)
            .with_ordering(SearchOrdering::NewestFirst),
    );
    let store_b = MemoryStore::new("stream_b");
    let log_a = TableSqlLog {
        stream_id: "stream_a".into(),
    };
    let log_b = TableSqlLog {
        stream_id: "stream_b".into(),
    };

    assert!(store_a
        .search_sql(
            &reopened,
            &log_a,
            &SearchQuery {
                query: "KXQ441".into(),
                ..SearchQuery::default()
            }
        )
        .expect("search a secret")
        .is_empty());
    let hits_a = store_a
        .search_sql(
            &reopened,
            &log_a,
            &SearchQuery {
                query: "bracket".into(),
                ..SearchQuery::default()
            },
        )
        .expect("search a bracket");
    assert_eq!(hits_a.len(), 2);
    assert_eq!(hits_a[0].seq, 2); // NewestFirst

    let hits_b = store_b
        .search_sql(
            &reopened,
            &log_b,
            &SearchQuery {
                query: "KXQ882".into(),
                ..SearchQuery::default()
            },
        )
        .expect("search b secret");
    assert_eq!(hits_b.len(), 1);
    assert_eq!(hits_b[0].seq, 1);
}

#[test]
fn prepared_rebuild_concurrent_append_semantics_for_commit_vs_commit_sql() {
    // 1. `commit_index_rebuild` covers strictly `0..prepared.covered_through_seq()`.
    let mut conn1 = Connection::open_in_memory().expect("mem db 1");
    conn1
        .execute_batch(
            "CREATE TABLE l1_smoke_events (
                stream_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                event_id TEXT NOT NULL,
                day TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                PRIMARY KEY (stream_id, seq)
            );",
        )
        .expect("schema");
    let store = MemoryStore::new("concurrent_append");
    let log = TableSqlLog {
        stream_id: "concurrent_append".into(),
    };
    store.ensure_schema(&conn1).expect("ensure");
    append_row(
        &conn1,
        "concurrent_append",
        0,
        "2026-01-01",
        "Alpha tooling note",
    );
    let prepared1 = store
        .begin_index_rebuild_sql(&conn1, &log)
        .expect("begin 1");
    assert_eq!(prepared1.covered_through_seq(), 1);

    // Concurrent host append at seq=1 after prepare (does not bump view_revision).
    append_row(
        &conn1,
        "concurrent_append",
        1,
        "2026-01-02",
        "Concurrent omega turbine spec",
    );
    let indexed1 = store
        .commit_index_rebuild(&mut conn1, &prepared1)
        .expect("commit 1");
    assert_eq!(indexed1, 1);
    // `commit_index_rebuild` only indexed `0..1`, so `omega` is outside the snapshot.
    assert!(store
        .search_sql(
            &conn1,
            &log,
            &SearchQuery {
                query: "omega".into(),
                ..SearchQuery::default()
            }
        )
        .expect("search omega 1")
        .is_empty());

    // 2. `commit_index_rebuild_sql` indexes `0..covered_through_seq()` AND atomically catches up
    //    concurrently appended eligible events `seq >= covered_through_seq()` inside `&*tx`.
    let prepared2 = store
        .begin_index_rebuild_sql(&conn1, &log)
        .expect("begin 2");
    assert_eq!(prepared2.covered_through_seq(), 2);
    append_row(
        &conn1,
        "concurrent_append",
        2,
        "2026-01-03",
        "Concurrent delta gasket waiver",
    );
    let indexed2 = store
        .commit_index_rebuild_sql(&mut conn1, &log, &prepared2)
        .expect("commit_sql 2");
    assert_eq!(indexed2, 3);
    let hits = store
        .search_sql(
            &conn1,
            &log,
            &SearchQuery {
                query: "delta gasket".into(),
                ..SearchQuery::default()
            },
        )
        .expect("search delta");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, 2);
}
