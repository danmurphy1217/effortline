//! Storage tests use only synthetic FIT bytes and disposable secrets.
mod support;

use effortline_core::athlete_memory::{MemoryError, MAX_MEMORY_CHARS};
use effortline_core::conversation::{Conversation, ConversationTurn, TurnReply};
use effortline_core::fit_import::import_fit_activity;
use effortline_core::fit_import::{ActivitySummary, Sport};
use effortline_core::library::{
    ActivityLibrary, DeviceId, ImportStatus, LibraryError, LibrarySecret, LibrarySecretProvider,
    MemoryAuthor, MemoryFailure, MemoryWrite, SecretUnavailable,
};
use effortline_core::memory_layers::{
    FactDelta, FactDeltaAction, FactSlot, HistorySearchRequest, SpeakerFilter,
};
use std::fs;
use tempfile::tempdir;

struct TestSecret(u8);
impl LibrarySecretProvider for TestSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        Ok(LibrarySecret::from_bytes([self.0; 32]))
    }
}

#[test]
fn saves_reopens_and_deduplicates_encrypted_activity() {
    let directory = tempdir().unwrap();
    let bytes = support::synthetic_fit(4, true, 2);
    let expected = import_fit_activity(&bytes).unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let saved = library.import_fit_bytes(&bytes).unwrap();
    assert_eq!(saved.status, ImportStatus::Saved);
    assert_eq!(saved.summary, ActivitySummary::from(&expected.data));
    let duplicate = library.import_fit_bytes(&bytes).unwrap();
    assert_eq!(duplicate.status, ImportStatus::AlreadyPresent);
    assert_eq!(duplicate.summary, saved.summary);
    assert_eq!(
        library.find_activity(&saved.identity).unwrap(),
        Some(expected.clone())
    );
    drop(library);
    let database_bytes = fs::read(directory.path().join("library.sqlite3")).unwrap();
    assert!(!database_bytes.starts_with(b"SQLite format 3"));
    let object = fs::read_dir(directory.path().join("objects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_ne!(fs::read(object).unwrap(), bytes);
    assert!(matches!(
        ActivityLibrary::open(directory.path(), &TestSecret(2)),
        Err(LibraryError::CannotUnlock)
    ));
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(
        library.list_activity_ids().unwrap(),
        vec![saved.identity.clone()]
    );
    assert_eq!(
        library.find_activity(&saved.identity).unwrap(),
        Some(expected)
    );
    assert_eq!(
        library.read_original_bytes(&saved.identity).unwrap(),
        Some(bytes)
    );
}

#[test]
fn rejects_concurrent_open_and_invalid_import_without_saving() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert!(matches!(
        ActivityLibrary::open(directory.path(), &TestSecret(1)),
        Err(LibraryError::Busy)
    ));
    assert!(matches!(
        library.import_fit_bytes(b"invalid synthetic FIT"),
        Err(LibraryError::Import(_))
    ));
    assert!(library.list_activity_ids().unwrap().is_empty());
    assert_eq!(
        fs::read_dir(directory.path().join("objects"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn recovers_uncommitted_objects_but_preserves_committed_original() {
    let directory = tempdir().unwrap();
    let bytes = support::synthetic_fit(4, false, 1);
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let saved = library.import_fit_bytes(&bytes).unwrap();
    drop(library);
    let objects = directory.path().join("objects");
    let orphan = objects.join("00000000000000000000000000000000.fitenc");
    let temporary = objects.join(".tmp-11111111111111111111111111111111.fitenc");
    fs::write(&orphan, b"synthetic interrupted write").unwrap();
    fs::write(&temporary, b"synthetic partial write").unwrap();
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert!(!orphan.exists());
    assert!(!temporary.exists());
    assert_eq!(
        library.read_original_bytes(&saved.identity).unwrap(),
        Some(bytes)
    );
    assert_eq!(
        library
            .find_activity(&saved.identity)
            .unwrap()
            .unwrap()
            .data
            .samples[0]
            .heart_rate_bpm,
        None
    );
}

#[test]
fn detects_damaged_and_missing_original_without_overwriting_it() {
    let directory = tempdir().unwrap();
    let bytes = support::synthetic_fit(4, true, 1);
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let saved = library.import_fit_bytes(&bytes).unwrap();
    let object = fs::read_dir(directory.path().join("objects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut damaged = fs::read(&object).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&object, &damaged).unwrap();
    assert!(matches!(
        library.read_original_bytes(&saved.identity),
        Err(LibraryError::CorruptOriginal)
    ));
    assert!(matches!(
        library.import_fit_bytes(&bytes),
        Err(LibraryError::CorruptOriginal)
    ));
    assert_eq!(fs::read(&object).unwrap(), damaged);
    fs::remove_file(object).unwrap();
    assert!(matches!(
        library.find_activity(&saved.identity),
        Err(LibraryError::Incomplete)
    ));
    drop(library);
    assert!(matches!(
        ActivityLibrary::open(directory.path(), &TestSecret(1)),
        Err(LibraryError::Incomplete)
    ));
}

fn open_test_database(directory: &std::path::Path) -> rusqlite::Connection {
    let mut key = [0; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(None, &[1; 32])
        .expand(b"effortline/sqlcipher/v1", &mut key)
        .unwrap();
    let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    let database = rusqlite::Connection::open(directory.join("library.sqlite3")).unwrap();
    database
        .execute_batch(&format!("PRAGMA key = \"x'{hex}'\";"))
        .unwrap();
    database
}

#[test]
fn failed_sample_write_rolls_back_activity_and_allows_retry_after_recovery() {
    let directory = tempdir().unwrap();
    drop(ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap());
    let database = open_test_database(directory.path());
    database.execute_batch("CREATE TRIGGER fail_sample BEFORE INSERT ON samples WHEN NEW.sample_index = 1024 BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;").unwrap();
    drop(database);
    let bytes = support::synthetic_fit(4, true, 16_705);
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    use effortline_core::library::{LibraryProgress, LibraryStage};
    let mut events = Vec::new();
    assert!(matches!(
        library.import_fit_bytes_with_progress(&bytes, &mut |event| events.push(event)),
        Err(LibraryError::Database(_))
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        LibraryProgress::SamplesWritten {
            completed: 1024,
            total: 16_705,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LibraryProgress::Finished {
            stage: LibraryStage::SampleInserts,
            succeeded: false,
            ..
        }
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        LibraryProgress::Started(LibraryStage::DatabaseCommit)
    )));
    assert!(library.list_activity_ids().unwrap().is_empty());
    drop(library);
    let database = open_test_database(directory.path());
    database.execute_batch("DROP TRIGGER fail_sample;").unwrap();
    drop(database);
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(
        fs::read_dir(directory.path().join("objects"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        library.import_fit_bytes(&bytes).unwrap().status,
        ImportStatus::Saved
    );
}

#[test]
fn rejects_future_schema_without_changing_version() {
    let directory = tempdir().unwrap();
    drop(ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap());
    let database = open_test_database(directory.path());
    database.execute_batch("PRAGMA user_version = 9;").unwrap();
    drop(database);
    assert!(matches!(
        ActivityLibrary::open(directory.path(), &TestSecret(1)),
        Err(LibraryError::UnsupportedSchema)
    ));
    let database = open_test_database(directory.path());
    assert_eq!(
        database
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        9
    );
}

#[test]
#[ignore = "synthetic stage timing benchmark; run explicitly with --nocapture"]
fn synthetic_save_stage_timings() {
    use effortline_core::library::LibraryProgress;
    let bytes = support::synthetic_fit_sized(1121, 120875);
    let parsed = import_fit_activity(&bytes).unwrap();
    assert_eq!(parsed.data.samples.len(), 1121);
    let directory = tempdir().unwrap();
    let mut report = |event| {
        if let LibraryProgress::Finished {
            stage,
            elapsed,
            succeeded,
        } = event
        {
            println!(
                "synthetic stage={stage:?} elapsed_ms={:.3} succeeded={succeeded}",
                elapsed.as_secs_f64() * 1000.0
            );
        }
    };
    let mut library =
        ActivityLibrary::open_with_progress(directory.path(), &TestSecret(1), &mut report).unwrap();
    assert_eq!(
        library
            .import_fit_bytes_with_progress(&bytes, &mut report)
            .unwrap()
            .status,
        ImportStatus::Saved
    );
}

#[test]
fn progress_tracks_real_stages_and_never_reports_commit_after_failure() {
    use effortline_core::library::{LibraryProgress, LibraryStage};
    let directory = tempdir().unwrap();
    let mut events = Vec::new();
    let mut library =
        ActivityLibrary::open_with_progress(directory.path(), &TestSecret(1), &mut |event| {
            events.push(event)
        })
        .unwrap();
    let bytes = support::synthetic_fit(4, true, 1121);
    library
        .import_fit_bytes_with_progress(&bytes, &mut |event| events.push(event))
        .unwrap();
    let stages: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            LibraryProgress::Started(stage) => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        [
            LibraryStage::SecretAccess,
            LibraryStage::OpenRecovery,
            LibraryStage::FitParsing,
            LibraryStage::DuplicateCheck,
            LibraryStage::Encryption,
            LibraryStage::FileWriteSync,
            LibraryStage::SampleInserts,
            LibraryStage::DatabaseCommit
        ]
    );
    let boundaries: Vec<_> = events
        .iter()
        .copied()
        .filter(|event| !matches!(event, LibraryProgress::SamplesWritten { .. }))
        .collect();
    for pair in boundaries.as_chunks::<2>().0 {
        assert!(
            matches!(pair, [LibraryProgress::Started(a), LibraryProgress::Finished { stage: b, succeeded: true, .. }] if a == b)
        );
    }
    events.clear();
    assert!(library
        .import_fit_bytes_with_progress(b"synthetic invalid FIT", &mut |event| events.push(event))
        .is_err());
    assert!(matches!(
        events.as_slice(),
        [
            LibraryProgress::Started(LibraryStage::FitParsing),
            LibraryProgress::Finished {
                stage: LibraryStage::FitParsing,
                succeeded: false,
                ..
            }
        ]
    ));
}

#[test]
fn synthetic_large_save_stage_timings() {
    use effortline_core::library::LibraryProgress;
    let directory = tempdir().unwrap();
    let mut initial = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    for count in 1..=64 {
        initial
            .import_fit_bytes(&support::synthetic_fit(4, true, count))
            .unwrap();
    }
    drop(initial);
    let mut report = |event| {
        if let LibraryProgress::Finished {
            stage,
            elapsed,
            succeeded,
        } = event
        {
            println!(
                "synthetic stage={stage:?} elapsed_ms={:.3} succeeded={succeeded}",
                elapsed.as_secs_f64() * 1000.0
            );
        }
    };
    println!("synthetic mode=cold_open prepopulated_activities=64");
    let mut library =
        ActivityLibrary::open_with_progress(directory.path(), &TestSecret(1), &mut report).unwrap();
    for count in [16_705, 16_706] {
        let bytes = support::synthetic_fit(4, true, count);
        println!(
            "synthetic samples={count} bytes={} reuse={}",
            bytes.len(),
            count == 16_706
        );
        let mut written = Vec::new();
        let saved = library
            .import_fit_bytes_with_progress(&bytes, &mut |event| {
                report(event);
                if let LibraryProgress::SamplesWritten {
                    completed, total, ..
                } = event
                {
                    assert_eq!(total, count);
                    written.push(completed);
                }
            })
            .unwrap();
        assert_eq!(saved.status, ImportStatus::Saved);
        assert_eq!(written.last(), Some(&count));
        assert!(written.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            library
                .find_activity(&saved.identity)
                .unwrap()
                .unwrap()
                .data
                .samples
                .len(),
            count
        );
    }
    assert_eq!(library.list_activity_ids().unwrap().len(), 66);
    drop(library);
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(library.list_activity_ids().unwrap().len(), 66);
}

fn multi_sport_library(directory: &std::path::Path) -> Vec<(Vec<u8>, Sport)> {
    let activity = |fit_sport, fit_sub_sport, day: u32, climb_m| {
        support::synthetic_activity(&support::SyntheticActivity {
            fit_sport,
            fit_sub_sport,
            start_time: support::FIT_TIME + day * 86_400,
            duration_seconds: 1_800,
            distance_centimeters: 500_000,
            sample_count: 12,
            product_id: 42,
            heart_rate_bpm: Some(140),
            climb_m,
            timer_seconds: None,
            total_ascent_m: None,
            device_summary: None,
        })
    };
    let files = vec![
        (activity(1, None, 0, None), Sport::Running),
        (activity(2, None, 1, Some(120)), Sport::Cycling),
        (activity(17, None, 2, Some(300)), Sport::Hiking),
        (activity(5, Some(17), 3, None), Sport::Swimming),
        (activity(4, Some(6), 4, None), Sport::Cycling),
        (activity(200, None, 5, None), Sport::Other),
    ];
    let mut library = ActivityLibrary::open(directory, &TestSecret(1)).unwrap();
    for (bytes, _) in &files {
        library.import_fit_bytes(bytes).unwrap();
    }
    files
}

fn drop_v8_memory_tables_sql() -> &'static str {
    "DROP TABLE IF EXISTS memlayers_fts_effortline;
     DROP TABLE IF EXISTS memlayers_l0_entries;
     DROP TABLE IF EXISTS memlayers_suppressed;
     DROP TABLE IF EXISTS memlayers_state;
     DROP TABLE IF EXISTS effortline_memory_adapter_state;
     DROP TABLE IF EXISTS conversation_summary;
     DROP TABLE IF EXISTS athlete_memory;"
}

/// Rewrite a library into the version-1 layout: no FIT codes or altitude, and only running,
/// other, or unknown as sports.
fn downgrade_to_version_1(directory: &std::path::Path) {
    let sql = format!(
        "UPDATE activities SET sport = CASE sport WHEN 0 THEN 0 WHEN 1 THEN 1 ELSE 2 END;
         ALTER TABLE activities DROP COLUMN fit_sport;
         ALTER TABLE activities DROP COLUMN fit_sub_sport;
         ALTER TABLE samples DROP COLUMN altitude_m;
         ALTER TABLE activities DROP COLUMN timer_seconds;
         DROP TABLE conversation_turns;
         {}
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 1;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory).execute_batch(&sql).unwrap();
}

fn schema_version(directory: &std::path::Path) -> i64 {
    open_test_database(directory)
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn version_1_library_upgrades_with_sports_and_altitude_from_its_originals() {
    let directory = tempdir().unwrap();
    let files = multi_sport_library(directory.path());
    downgrade_to_version_1(directory.path());

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    for (bytes, sport) in &files {
        let expected = import_fit_activity(bytes).unwrap();
        let stored = library
            .find_activity(&expected.source.identity)
            .unwrap()
            .unwrap();
        assert_eq!(stored.data.sport, *sport);
        assert_eq!(
            stored, expected,
            "the upgraded record matches a fresh import"
        );
    }
    let hike = import_fit_activity(&files[2].0).unwrap();
    assert!(hike
        .data
        .samples
        .iter()
        .all(|sample| sample.altitude_m.is_some()));
    let run = import_fit_activity(&files[0].0).unwrap();
    assert!(run
        .data
        .samples
        .iter()
        .all(|sample| sample.altitude_m.is_none()));
}

#[test]
fn interrupted_upgrade_keeps_version_1_and_recovers_on_the_next_open() {
    let directory = tempdir().unwrap();
    let files = multi_sport_library(directory.path());
    downgrade_to_version_1(directory.path());
    // Damage one original, so the upgrade fails partway through.
    let last = import_fit_activity(&files[5].0).unwrap().source.identity;
    let object_name: String = open_test_database(directory.path())
        .query_row(
            "SELECT object_name FROM activities WHERE source_sha256 = ?1",
            [last.sha256.as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    let object = directory.path().join("objects").join(object_name);
    let original = fs::read(&object).unwrap();
    fs::write(&object, b"not an encrypted original").unwrap();

    assert!(matches!(
        ActivityLibrary::open(directory.path(), &TestSecret(1)),
        Err(LibraryError::CorruptOriginal)
    ));
    assert_eq!(schema_version(directory.path()), 1);
    let database = open_test_database(directory.path());
    let other_sports: i64 = database
        .query_row(
            "SELECT count(*) FROM activities WHERE sport = 2",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other_sports, 5, "the failed upgrade changed nothing");
    let columns: i64 = database
        .query_row(
            "SELECT count(*) FROM pragma_table_info('samples') WHERE name = 'altitude_m'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 0);
    drop(database);

    fs::write(&object, original).unwrap();
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    let ride = import_fit_activity(&files[1].0).unwrap();
    assert_eq!(
        library.find_activity(&ride.source.identity).unwrap(),
        Some(ride)
    );
}

fn turn(user: &str, reply: TurnReply) -> ConversationTurn {
    ConversationTurn {
        day: "2026-11-16".to_owned(),
        user: user.to_owned(),
        reply,
    }
}

#[test]
fn the_chat_is_kept_in_order_indexed_in_l1_and_a_retried_save_cannot_add_a_turn_twice() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(library.conversation().unwrap(), Conversation::default());
    let turns = vec![
        turn(
            "How was my week?",
            TurnReply::Text {
                text: "Three runs.".to_owned(),
                citations: vec!["a1".to_owned(), "b2".to_owned()],
            },
        ),
        turn("thanks", TurnReply::Quiet),
    ];
    library.append_conversation_turns(0, &turns).unwrap();
    assert!(matches!(
        library.append_conversation_turns(0, &turns[..1]),
        Err(LibraryError::Incomplete)
    ));
    // Newly appended turns are indexed into L1 FTS5 in the same transaction.
    let hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "week".to_owned(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 3,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].turn_index, 0);
    drop(library);

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(
        library.conversation().unwrap(),
        Conversation {
            turns,
            summary: None,
        }
    );
}

#[test]
fn a_version_2_library_upgrades_with_an_empty_chat() {
    let directory = tempdir().unwrap();
    drop(ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap());
    let sql = format!(
        "DROP TABLE conversation_turns;
         {}
         ALTER TABLE activities DROP COLUMN timer_seconds;
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 2;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory.path())
        .execute_batch(&sql)
        .unwrap();
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    assert_eq!(library.conversation().unwrap(), Conversation::default());
}

#[test]
fn a_version_3_library_upgrades_with_timer_time_from_its_originals() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let paused = support::synthetic_activity(&support::SyntheticActivity {
        fit_sport: 1,
        fit_sub_sport: None,
        start_time: 1_000_000_000,
        duration_seconds: 3_600,
        distance_centimeters: 1_000_000,
        sample_count: 20,
        product_id: 1,
        heart_rate_bpm: None,
        climb_m: None,
        timer_seconds: Some(3_000),
        total_ascent_m: None,
        device_summary: None,
    });
    let imported = import_fit_activity(&paused).unwrap();
    library.import_fit_bytes(&paused).unwrap();
    drop(library);
    let sql = format!(
        "ALTER TABLE activities DROP COLUMN timer_seconds;
         {}
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 3;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory.path())
        .execute_batch(&sql)
        .unwrap();

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    assert_eq!(
        library.find_activity(&imported.source.identity).unwrap(),
        Some(imported)
    );
    assert_eq!(
        library.activity_overviews().unwrap()[0].timer_seconds,
        Some(3_000.0)
    );
}

#[test]
fn a_version_4_library_upgrades_with_strength_training_from_its_fit_codes() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let strength = support::synthetic_activity(&support::SyntheticActivity {
        fit_sport: 10,
        fit_sub_sport: Some(20),
        start_time: 1_000_000_000,
        duration_seconds: 1_800,
        distance_centimeters: 0,
        sample_count: 20,
        product_id: 1,
        heart_rate_bpm: Some(110),
        climb_m: None,
        timer_seconds: None,
        total_ascent_m: None,
        device_summary: None,
    });
    library.import_fit_bytes(&strength).unwrap();
    drop(library);
    // Version 4 had no strength training, so it saved the session as another sport.
    let sql = format!(
        "UPDATE activities SET sport = 2;
         {}
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 4;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory.path())
        .execute_batch(&sql)
        .unwrap();

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    assert_eq!(
        library.activity_overviews().unwrap()[0].sport,
        Sport::StrengthTraining
    );
}

#[test]
fn a_device_is_named_by_its_maker_from_the_fit_profile() {
    let name = |manufacturer| {
        DeviceId {
            manufacturer,
            product: 1,
        }
        .manufacturer_name()
    };
    assert_eq!(name(1).as_deref(), Some("Garmin"));
    assert_eq!(name(294).as_deref(), Some("Coros"));
    assert_eq!(name(32).as_deref(), Some("Wahoo Fitness"));
    assert_eq!(name(65_000), None, "a number the profile does not name");
}

fn add_turns(library: &mut ActivityLibrary, count: usize) {
    let first = library.conversation().unwrap().turns.len();
    let turns: Vec<_> = (0..count)
        .map(|_| turn("I sprained my left ankle on a trail run.", TurnReply::Quiet))
        .collect();
    library.append_conversation_turns(first, &turns).unwrap();
}

fn delta_set(slot: FactSlot, key: &str, value: &str, turn_index: usize) -> FactDelta {
    FactDelta {
        slot,
        fact_key: key.to_owned(),
        action: FactDeltaAction::Set,
        value: value.to_owned(),
        source_turn_index: turn_index,
        effective_date: "2026-11-16".to_owned(),
    }
}

#[test]
fn athlete_memory_starts_empty_and_survives_a_reopen() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let memory = library.athlete_memory().unwrap();
    assert_eq!(
        (memory.text.as_str(), memory.revision, memory.read_through),
        ("", 0, 0)
    );
    assert_eq!(
        library
            .save_athlete_memory("## Goals\r\n- Marathon in October  \n", 0)
            .unwrap(),
        MemoryWrite::Saved { revision: 1 }
    );
    drop(library);

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let memory = library.athlete_memory().unwrap();
    assert_eq!(memory.text, "## Goals\n- Marathon in October");
    assert_eq!(memory.revision, 1);
    assert_eq!(memory.updated_by, Some(MemoryAuthor::Athlete));
    assert!(memory.updated_at_unix_ms.is_some());
}

#[test]
fn a_write_from_a_stale_revision_changes_nothing() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 2);
    // The athlete edits while an update that read revision 0 is still running.
    library
        .save_athlete_memory("## Goals\n- 10K in May", 0)
        .unwrap();
    let before = library.athlete_memory().unwrap();
    assert_eq!(
        library
            .commit_l0_memory_update(
                0,
                &[delta_set(
                    FactSlot::HealthConstraint,
                    "ankle",
                    "Sprained left ankle on trail run",
                    0,
                )],
                2,
            )
            .unwrap(),
        MemoryWrite::Conflict
    );
    assert_eq!(
        library.save_athlete_memory("## Goals", 0).unwrap(),
        MemoryWrite::Conflict
    );
    assert_eq!(
        library.clear_athlete_memory(0).unwrap(),
        MemoryWrite::Conflict
    );
    assert_eq!(
        library.athlete_memory().unwrap(),
        before,
        "the refused update leaves its turns unread for the next one"
    );
}

#[test]
fn an_update_applies_its_deltas_and_moves_past_the_turns_it_read() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 2);
    assert_eq!(
        library
            .commit_l0_memory_update(
                0,
                &[delta_set(
                    FactSlot::HealthConstraint,
                    "ankle_injury",
                    "Left ankle sprain from trail run",
                    0,
                )],
                2,
            )
            .unwrap(),
        MemoryWrite::Saved { revision: 1 }
    );
    let memory = library.athlete_memory().unwrap();
    assert!(memory.text.contains("Left ankle sprain from trail run"));
    assert_eq!(
        (memory.read_through, memory.updated_by),
        (2, Some(MemoryAuthor::Update))
    );

    add_turns(&mut library, 1);
    assert_eq!(
        library.commit_l0_memory_update(1, &[], 3).unwrap(),
        MemoryWrite::Saved { revision: 1 },
        "no deltas keep the revision"
    );
    let unchanged = library.athlete_memory().unwrap();
    assert_eq!((unchanged.text, unchanged.read_through), (memory.text, 3));

    assert!(matches!(
        library.commit_l0_memory_update(1, &[], 4),
        Err(LibraryError::Incomplete)
    ));
    assert!(matches!(
        library.commit_l0_memory_update(1, &[], 2),
        Err(LibraryError::Incomplete)
    ));
}

#[test]
fn refused_deltas_and_text_change_nothing() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 1);
    let before = library.athlete_memory().unwrap();
    assert_eq!(
        library
            .commit_l0_memory_update(
                0,
                &[delta_set(
                    FactSlot::AthleteNotes,
                    "athlete_notes",
                    "Overwrite athlete notes",
                    0,
                )],
                1,
            )
            .unwrap(),
        MemoryWrite::Refused(MemoryError::InvalidText)
    );
    assert_eq!(
        library
            .save_athlete_memory(&"x".repeat(MAX_MEMORY_CHARS + 1), 0)
            .unwrap(),
        MemoryWrite::Refused(MemoryError::TooLong)
    );
    assert_eq!(library.athlete_memory().unwrap(), before);
}

#[test]
fn clearing_memory_also_skips_the_chat_so_far_and_excludes_it_from_model_context() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 3);
    library
        .save_athlete_memory("## Goals\n- Marathon", 0)
        .unwrap();
    assert_eq!(
        library.clear_athlete_memory(1).unwrap(),
        MemoryWrite::Saved { revision: 2 }
    );
    drop(library);

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let memory = library.athlete_memory().unwrap();
    assert_eq!((memory.text.as_str(), memory.read_through), ("", 3));
    assert_eq!(
        library.conversation().unwrap().turns.len(),
        3,
        "visible chat transcript stays intact"
    );
    assert!(
        library
            .eligible_conversation_for_model()
            .unwrap()
            .turns
            .is_empty(),
        "cleared turns stay out of model context across reopen"
    );
    let hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "ankle sprained".to_owned(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 3,
        })
        .unwrap();
    assert!(hits.is_empty(), "cleared turns stay out of L1 search");
}

#[test]
fn the_third_failed_update_skips_its_turns_and_a_success_resets_the_count() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 2);
    assert_eq!(
        library.record_memory_update_failure(2).unwrap(),
        MemoryFailure::Counted { failures: 1 }
    );
    library.commit_l0_memory_update(0, &[], 1).unwrap();
    assert_eq!(library.athlete_memory().unwrap().failures, 0);

    for failures in 1..=2 {
        assert_eq!(
            library.record_memory_update_failure(2).unwrap(),
            MemoryFailure::Counted { failures }
        );
    }
    assert_eq!(
        library.record_memory_update_failure(2).unwrap(),
        MemoryFailure::Skipped
    );
    let memory = library.athlete_memory().unwrap();
    assert_eq!((memory.read_through, memory.failures), (2, 0));
}

#[test]
fn a_version_5_library_upgrades_with_an_empty_memory_that_reads_the_earlier_chat() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    add_turns(&mut library, 2);
    drop(library);
    let sql = format!(
        "{}
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 5;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory.path())
        .execute_batch(&sql)
        .unwrap();

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    let memory = library.athlete_memory().unwrap();
    assert_eq!(
        (memory.text.as_str(), memory.revision, memory.read_through),
        ("", 0, 0)
    );
    assert_eq!(library.conversation().unwrap().turns.len(), 2);
}

#[test]
fn a_version_6_library_upgrades_with_total_ascent_from_its_originals() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    let hilly = support::synthetic_activity(&support::SyntheticActivity {
        fit_sport: 1,
        fit_sub_sport: None,
        start_time: 1_000_000_000,
        duration_seconds: 3_600,
        distance_centimeters: 1_000_000,
        sample_count: 20,
        product_id: 1,
        heart_rate_bpm: None,
        climb_m: Some(40),
        timer_seconds: None,
        total_ascent_m: Some(57),
        device_summary: Some(support::DeviceSummary {
            elapsed_seconds: 3_605,
            avg_heart_rate_bpm: 147,
            avg_speed_mm_s: 2_777,
        }),
    });
    let imported = import_fit_activity(&hilly).unwrap();
    library.import_fit_bytes(&hilly).unwrap();
    drop(library);
    let sql = format!(
        "{}
         CREATE TABLE athlete_memory (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             memory_text TEXT NOT NULL,
             revision INTEGER NOT NULL CHECK(revision >= 0),
             read_through INTEGER NOT NULL CHECK(read_through >= 0),
             failures INTEGER NOT NULL CHECK(failures >= 0),
             updated_at_unix_ms INTEGER,
             updated_by TEXT CHECK(updated_by IN ('athlete', 'update'))
         );
         INSERT INTO athlete_memory (id, memory_text, revision, read_through, failures)
             VALUES (1, '', 0, 0, 0);
         ALTER TABLE activities DROP COLUMN total_ascent_m;
         ALTER TABLE activities DROP COLUMN elapsed_seconds;
         ALTER TABLE activities DROP COLUMN avg_heart_rate_bpm;
         ALTER TABLE activities DROP COLUMN avg_speed_m_s;
         PRAGMA user_version = 6;",
        drop_v8_memory_tables_sql()
    );
    open_test_database(directory.path())
        .execute_batch(&sql)
        .unwrap();

    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    let found = library
        .find_activity(&imported.source.identity)
        .unwrap()
        .unwrap();
    assert_eq!(found.data.total_ascent_m, Some(57.0));
    assert_eq!(found.data.avg_heart_rate_bpm, Some(147.0));
    assert_eq!(found.data.avg_speed_m_s, Some(2.777));
    assert_eq!(found.data.elapsed_seconds, Some(3_605.0));
    assert_eq!(found, imported);
}

fn seed_v7_library_with_memory_and_chat(directory: &std::path::Path, memory_text: &str) {
    let mut library = ActivityLibrary::open(directory, &TestSecret(1)).unwrap();
    library
        .append_conversation_turns(
            0,
            &[
                turn(
                    "I am training for the Big Sur Marathon in April and prefer Sunday long runs.",
                    TurnReply::Text {
                        text: "Great, we will build toward Big Sur.".to_owned(),
                        citations: Vec::new(),
                    },
                ),
                turn(
                    "My left Achilles felt tight after hill repeats last Tuesday.",
                    TurnReply::Text {
                        text: "Keep hills easy until it settles.".to_owned(),
                        citations: Vec::new(),
                    },
                ),
            ],
        )
        .unwrap();
    drop(library);

    let db = open_test_database(directory);
    db.execute_batch(&format!(
        "{}
         CREATE TABLE conversation_summary (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             summary_text TEXT NOT NULL,
             turns_covered INTEGER NOT NULL CHECK(turns_covered >= 0)
         );
         INSERT INTO conversation_summary (id, summary_text, turns_covered)
             VALUES (1, 'Legacy summary covering Big Sur.', 1);
         CREATE TABLE athlete_memory (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             memory_text TEXT NOT NULL,
             revision INTEGER NOT NULL CHECK(revision >= 0),
             read_through INTEGER NOT NULL CHECK(read_through >= 0),
             failures INTEGER NOT NULL CHECK(failures >= 0),
             updated_at_unix_ms INTEGER,
             updated_by TEXT CHECK(updated_by IN ('athlete', 'update'))
         );
         INSERT INTO athlete_memory (id, memory_text, revision, read_through, failures, updated_at_unix_ms, updated_by)
             VALUES (1, '', 4, 2, 0, 1700000000000, 'athlete');
         PRAGMA user_version = 7;",
        drop_v8_memory_tables_sql()
    ))
    .unwrap();
    db.execute(
        "UPDATE athlete_memory SET memory_text = ?1 WHERE id = 1",
        [memory_text],
    )
    .unwrap();
}

#[test]
fn a_version_7_library_upgrades_preserving_wording_pinned_precedence_and_l1_search() {
    let directory = tempdir().unwrap();
    let original_wording =
        "## About\n- Trail marathoner, 45 mpw\n## Goals\n- Big Sur Marathon (custom athlete wording)";
    seed_v7_library_with_memory_and_chat(directory.path(), original_wording);

    let mut library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);

    // 1. Exact athlete wording, watermark, revision, and author metadata survived migration.
    let migrated = library.athlete_memory().unwrap();
    assert_eq!(migrated.text, original_wording);
    assert!(migrated.revision >= 4);
    assert_eq!(migrated.read_through, 2);
    assert_eq!(migrated.updated_by, Some(MemoryAuthor::Athlete));
    assert_eq!(migrated.updated_at_unix_ms, Some(1_700_000_000_000));

    // 2. Legacy rolling-summary and Markdown-memory tables are retired and dropped.
    let db = open_test_database(directory.path());
    let legacy_tables: i64 = db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
             AND name IN ('conversation_summary', 'athlete_memory')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_tables, 0);
    drop(db);

    // 3. Existing encrypted chat turns are immediately searchable in L1 FTS5.
    let hits = library
        .search_conversation_history(&HistorySearchRequest {
            query: "Achilles hill repeats".to_owned(),
            from_date: None,
            to_date: None,
            speaker: SpeakerFilter::Any,
            limit: 3,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].turn_index, 1);

    // 4. Pinned user-edit precedence holds: derived L0 updates cannot overwrite migrated wording.
    library
        .append_conversation_turns(
            2,
            &[turn(
                "I prefer morning workouts at 6am on weekdays.",
                TurnReply::Quiet,
            )],
        )
        .unwrap();
    let rev = library.athlete_memory().unwrap().revision;
    let write = library
        .commit_l0_memory_update(
            rev,
            &[delta_set(
                FactSlot::TrainingSchedule,
                "preferred_time",
                "Morning workouts at 6am on weekdays",
                2,
            )],
            3,
        )
        .unwrap();
    assert!(matches!(write, MemoryWrite::Saved { .. }));

    // Prompt view retains verbatim migrated wording alongside the new structured fact.
    let prompt = library.render_production_l0_prompt(true).unwrap();
    assert!(prompt.contains(original_wording));
    assert!(prompt.contains("Morning workouts at 6am on weekdays"));

    // 5. Everything survives close + reopen.
    drop(library);
    let reopened = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert!(reopened
        .athlete_memory()
        .unwrap()
        .text
        .contains(original_wording));
    assert!(reopened
        .render_production_l0_prompt(false)
        .unwrap()
        .contains(original_wording));
}

#[test]
fn an_interrupted_version_7_to_8_migration_rolls_back_and_retries_cleanly() {
    let directory = tempdir().unwrap();
    let original_wording = "## Goals\n- Big Sur 2027, keep easy days easy";
    seed_v7_library_with_memory_and_chat(directory.path(), original_wording);

    // Simulate a failure mid-migration (after schema init, when migrating athlete_memory into L0)
    // by creating a pre-existing memlayers_l0_entries table with a failing trigger.
    let db = open_test_database(directory.path());
    db.execute_batch(
        "CREATE TABLE memlayers_l0_entries (
             namespace TEXT NOT NULL,
             entry_key TEXT NOT NULL,
             category TEXT NOT NULL,
             value TEXT NOT NULL,
             effective_at TEXT NOT NULL,
             status TEXT NOT NULL,
             authority INTEGER NOT NULL,
             pinned INTEGER NOT NULL,
             provenance_label TEXT NOT NULL,
             source_ids TEXT NOT NULL,
             supersedes TEXT NOT NULL,
             revision INTEGER NOT NULL,
             metadata TEXT,
             PRIMARY KEY (namespace, entry_key)
         );
         CREATE TRIGGER fail_v8_migration BEFORE INSERT ON memlayers_l0_entries
         BEGIN
             SELECT RAISE(ABORT, 'simulated crash during v8 migration');
         END;",
    )
    .unwrap();
    drop(db);

    // First open fails and must roll back cleanly to version 7 without losing legacy data.
    assert!(ActivityLibrary::open(directory.path(), &TestSecret(1)).is_err());
    assert_eq!(schema_version(directory.path()), 7);
    let db = open_test_database(directory.path());
    let still_intact: String = db
        .query_row(
            "SELECT memory_text FROM athlete_memory WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(still_intact, original_wording);
    db.execute_batch("DROP TRIGGER fail_v8_migration; DROP TABLE memlayers_l0_entries;")
        .unwrap();
    drop(db);

    // Next open retries and completes the v7 -> v8 migration cleanly.
    let library = ActivityLibrary::open(directory.path(), &TestSecret(1)).unwrap();
    assert_eq!(schema_version(directory.path()), 8);
    assert_eq!(library.athlete_memory().unwrap().text, original_wording);
    assert_eq!(
        library
            .search_conversation_history(&HistorySearchRequest {
                query: "Big Sur Marathon".to_owned(),
                from_date: None,
                to_date: None,
                speaker: SpeakerFilter::Any,
                limit: 3,
            })
            .unwrap()
            .len(),
        1
    );
}
