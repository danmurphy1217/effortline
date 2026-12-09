//! Runnable L1-only quickstart: bounded FTS5 search, Forget suppression, and revision-fenced
//! rebuilds over a host SQLite table using `SqlEventLog` — with zero `CachePolicy` and zero L0.
//!
//! Run with:
//! `cargo run -p memlayers --example l1_only_quickstart --offline`

use memlayers::{
    EventId, EventRecord, MemoryError, MemoryStore, SearchOrdering, SearchPolicy, SearchQuery,
    SqlEventLog,
};
use rusqlite::{params, Connection, OptionalExtension};

struct NotesLog {
    stream_id: String,
}

impl SqlEventLog for NotesLog {
    type Error = rusqlite::Error;

    fn event_count(&self, conn: &Connection) -> Result<u64, Self::Error> {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM host_notes WHERE stream_id = ?1",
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
            "SELECT seq, event_id, day, author, body \
             FROM host_notes WHERE stream_id = ?1 AND seq >= ?2 ORDER BY seq LIMIT ?3",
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
            "SELECT seq, event_id, day, author, body \
             FROM host_notes WHERE stream_id = ?1 AND seq = ?2",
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
            "SELECT seq, event_id, day, author, body \
             FROM host_notes WHERE stream_id = ?1 AND event_id = ?2",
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE host_notes (
            stream_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            event_id TEXT NOT NULL,
            day TEXT NOT NULL,
            author TEXT NOT NULL,
            body TEXT NOT NULL,
            PRIMARY KEY (stream_id, seq)
        );",
    )?;

    let log = NotesLog {
        stream_id: "acme_rfq".into(),
    };
    let store = MemoryStore::new("acme_rfq").with_search_policy(
        SearchPolicy::default()
            .with_max_hits(3)
            .with_max_excerpt_chars(240)
            .with_ordering(SearchOrdering::NewestFirst),
    );
    store.ensure_schema(&conn)?;

    for (seq, day, author, body) in [
        (
            0_i64,
            "2026-01-10",
            "QA",
            "Approved DWG-100 Rev B for production.",
        ),
        (
            1_i64,
            "2026-01-18",
            "Sales",
            "Confidential internal margin floor ZQX991.",
        ),
        (
            2_i64,
            "2026-02-02",
            "Ops",
            "One-off rush turnaround for PO-900 only.",
        ),
    ] {
        conn.execute(
            "INSERT INTO host_notes (stream_id, seq, event_id, day, author, body) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params!["acme_rfq", seq, format!("note:{seq}"), day, author, body],
        )?;
    }

    // Atomic L1 index build directly through the write transaction (no SnapshotLog copy, no CachePolicy).
    let indexed = store.rebuild_index_sql(&mut conn, &log)?;
    println!("Indexed {indexed} eligible events.");

    let hits = store.search_sql(
        &conn,
        &log,
        &SearchQuery {
            query: "DWG-100 approved".into(),
            ..SearchQuery::default()
        },
    )?;
    println!(
        "Search hits: {:?}",
        hits.iter().map(|h| &h.event_id).collect::<Vec<_>>()
    );

    // Demonstrate revision fencing across Forget.
    let prepared = store.begin_index_rebuild_sql(&conn, &log)?;
    let report = store.forget_sequences_sql(&mut conn, &log, &[1])?;
    println!("Forgotten sequences: {:?}", report.suppressed_seqs);

    let stale = store.commit_index_rebuild_sql(&mut conn, &log, &prepared);
    assert!(matches!(stale, Err(MemoryError::StaleRevision { .. })));
    println!("Stale rebuild rejected as expected: {stale:?}");

    let post_forget_hits = store.search_sql(
        &conn,
        &log,
        &SearchQuery {
            query: "ZQX991".into(),
            ..SearchQuery::default()
        },
    )?;
    assert!(post_forget_hits.is_empty());
    println!("L1-only quickstart passed cleanly.");
    Ok(())
}
