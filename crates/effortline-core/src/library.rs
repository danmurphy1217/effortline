//! Encrypted, local activity storage. The caller owns the library directory and secret source.

use crate::athlete_memory::{apply_edits, check_text, normalize, MemoryEdit, MemoryError};
use crate::conversation::{Conversation, ConversationSummary, ConversationTurn, TurnReply};
use crate::fit_import::{
    canonical_sport, import_fit_activity, ActivityData, ActivitySample, ActivitySource,
    ActivitySummary, FitProvenance, ImportError, ImportedActivity, SourceIdentity, Sport,
    MAX_FIT_BYTES,
};
use crate::memory_layers::{
    self, FactDelta, FactSlot, ForgetReport, HistoryEvent, HistorySearchHit, HistorySearchRequest,
    L0ProjectionFailureReason, L0ProjectionOutcome, MaterializedFact, MemoryLayerState,
};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const SCHEMA_VERSION: i64 = 7;
const OBJECT_MAGIC: &[u8; 6] = b"ELFIT1";
const NONCE_BYTES: usize = 24;
const OBJECT_OVERHEAD: usize = OBJECT_MAGIC.len() + NONCE_BYTES + 16;

/// Real storage boundaries. Observers must return promptly and must not access the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryStage {
    SecretAccess,
    OpenRecovery,
    FitParsing,
    DuplicateCheck,
    Encryption,
    FileWriteSync,
    SampleInserts,
    DatabaseCommit,
}

/// Durations describe completed work, including failed stages. They contain no athlete data.
#[derive(Debug, Clone, Copy)]
pub enum LibraryProgress {
    /// Inserted rows are still uncommitted. This does not mean the activity is saved.
    SamplesWritten {
        completed: usize,
        total: usize,
        elapsed: Duration,
    },
    Started(LibraryStage),
    Finished {
        stage: LibraryStage,
        elapsed: Duration,
        succeeded: bool,
    },
}

fn measure<T>(
    stage: LibraryStage,
    report: &mut impl FnMut(LibraryProgress),
    work: impl FnOnce(&mut dyn FnMut(LibraryProgress)) -> Result<T, LibraryError>,
) -> Result<T, LibraryError> {
    report(LibraryProgress::Started(stage));
    let start = Instant::now();
    let result = work(report);
    report(LibraryProgress::Finished {
        stage,
        elapsed: start.elapsed(),
        succeeded: result.is_ok(),
    });
    result
}

/// A 256-bit random secret supplied by the host. The core never selects a secret store.
pub struct LibrarySecret(Zeroizing<[u8; 32]>);

impl LibrarySecret {
    /// The host must fill `bytes` from a cryptographically secure random source.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

#[derive(Debug)]
pub struct SecretUnavailable;

pub trait LibrarySecretProvider {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable>;
}

#[derive(Debug)]
pub enum LibraryError {
    Import(ImportError),
    SecretUnavailable,
    Busy,
    CannotUnlock,
    EncryptionUnavailable,
    UnsupportedSchema,
    Incomplete,
    CorruptOriginal,
    Randomness,
    Io(std::io::Error),
    Database(rusqlite::Error),
}

impl LibraryError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Import(error) => error.code(),
            Self::SecretUnavailable => "library_secret_unavailable",
            Self::Busy => "library_busy",
            Self::CannotUnlock => "library_cannot_unlock",
            Self::EncryptionUnavailable => "library_encryption_unavailable",
            Self::UnsupportedSchema => "library_unsupported_schema",
            Self::Incomplete => "library_incomplete",
            Self::CorruptOriginal => "library_corrupt_original",
            Self::Randomness => "library_randomness_unavailable",
            Self::Io(_) => "library_io",
            Self::Database(_) => "library_database",
        }
    }
}

impl From<std::io::Error> for LibraryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for LibraryError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<ImportError> for LibraryError {
    fn from(error: ImportError) -> Self {
        Self::Import(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportStatus {
    Saved,
    AlreadyPresent,
}

pub struct ImportResult {
    pub identity: SourceIdentity,
    pub status: ImportStatus,
    pub summary: ActivitySummary,
}

/// One open library. The lock prevents a second process from racing orphan recovery.
pub struct ActivityLibrary {
    database: Connection,
    objects: PathBuf,
    object_key: Zeroizing<[u8; 32]>,
    _lock: File,
}

impl ActivityLibrary {
    /// Open or create a version-1 library. A pre-existing partial library is an error.
    pub fn open(
        directory: impl AsRef<Path>,
        provider: &impl LibrarySecretProvider,
    ) -> Result<Self, LibraryError> {
        Self::open_with_progress(directory, provider, &mut |_| {})
    }

    pub fn open_with_progress(
        directory: impl AsRef<Path>,
        provider: &impl LibrarySecretProvider,
        report: &mut impl FnMut(LibraryProgress),
    ) -> Result<Self, LibraryError> {
        let secret = measure(LibraryStage::SecretAccess, report, |_| {
            provider
                .load_secret()
                .map_err(|_| LibraryError::SecretUnavailable)
        })?;
        measure(LibraryStage::OpenRecovery, report, |_| {
            let database_key = derive_key(&secret.0, b"effortline/sqlcipher/v1")?;
            let object_key = derive_key(&secret.0, b"effortline/objects/v1")?;
            let directory = directory.as_ref();
            fs::create_dir_all(directory)?;
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(directory.join("library.lock"))?;
            lock.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => LibraryError::Busy,
                std::fs::TryLockError::Error(error) => LibraryError::Io(error),
            })?;

            let objects = directory.join("objects");
            let database_path = directory.join("library.sqlite3");
            let existing = database_path.exists();
            if !existing && objects.exists() && fs::read_dir(&objects)?.next().is_some() {
                return Err(LibraryError::Incomplete);
            }
            if existing && !objects.is_dir() {
                return Err(LibraryError::Incomplete);
            }
            fs::create_dir_all(&objects)?;

            let mut database = Connection::open(database_path)?;
            set_database_key(&database, &database_key)?;
            let _: String = database
                .query_row("PRAGMA cipher_version", [], |row| row.get(0))
                .map_err(|_| LibraryError::EncryptionUnavailable)?;
            let version: i64 = database
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|_| LibraryError::CannotUnlock)?;
            if existing {
                if !(1..=SCHEMA_VERSION).contains(&version) {
                    return Err(LibraryError::UnsupportedSchema);
                }
            } else {
                create_schema(&mut database)?;
            }
            database.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;",
        )?;
            let mut library = Self {
                database,
                objects,
                object_key,
                _lock: lock,
            };
            library.recover_orphans()?;
            if existing && version == 1 {
                library.upgrade_from_version_1()?;
            }
            if existing && version <= 2 {
                library.upgrade_to_version_3()?;
            }
            if existing && version <= 3 {
                library.upgrade_to_version_4()?;
            }
            if existing && version <= 4 {
                library.upgrade_to_version_5()?;
            }
            if existing && version <= 5 {
                library.upgrade_to_version_6()?;
            }
            if existing && version <= 6 {
                library.upgrade_to_version_7()?;
            }
            Ok(library)
        })
    }

    /// Import FIT bytes through the canonical importer. The same bytes return `AlreadyPresent`.
    pub fn import_fit_bytes(&mut self, bytes: &[u8]) -> Result<ImportResult, LibraryError> {
        self.import_fit_bytes_with_progress(bytes, &mut |_| {})
    }

    pub fn import_fit_bytes_with_progress(
        &mut self,
        bytes: &[u8],
        report: &mut impl FnMut(LibraryProgress),
    ) -> Result<ImportResult, LibraryError> {
        let activity = measure(LibraryStage::FitParsing, report, |_| {
            Ok(import_fit_activity(bytes)?)
        })?;
        let identity = activity.source.identity.clone();
        let summary = ActivitySummary::from(&activity.data);
        let present = measure(LibraryStage::DuplicateCheck, report, |_| {
            if self.find_activity(&identity)?.is_some() {
                self.read_original_bytes(&identity)?;
                Ok(true)
            } else {
                Ok(false)
            }
        })?;
        if present {
            return Ok(ImportResult {
                identity,
                status: ImportStatus::AlreadyPresent,
                summary,
            });
        }

        let object_name = random_object_name()?;
        let temporary_path = self.objects.join(format!(".tmp-{object_name}"));
        let final_path = self.objects.join(&object_name);
        let encrypted = measure(LibraryStage::Encryption, report, |_| {
            encrypt_original(&self.object_key, &identity, bytes)
        })?;
        measure(LibraryStage::FileWriteSync, report, |_| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)?;
            file.write_all(&encrypted)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary_path, &final_path)?;
            sync_directory(&self.objects)?;
            Ok(())
        })?;

        // The object is durable before the row is committed. A failed or interrupted commit
        // leaves an orphan; open() removes it after checking committed references.
        let transaction = measure(LibraryStage::SampleInserts, report, |report| {
            let transaction = self.database.transaction()?;
            save_activity(&transaction, &activity, &object_name, report)?;
            Ok(transaction)
        })?;
        measure(LibraryStage::DatabaseCommit, report, |_| {
            Ok(transaction.commit()?)
        })?;
        Ok(ImportResult {
            identity,
            status: ImportStatus::Saved,
            summary,
        })
    }

    /// Check one source identity without loading sample rows. A saved result requires
    /// an intact authenticated original, just as a duplicate import does.
    pub fn contains_verified_source_with_progress(
        &self,
        identity: &SourceIdentity,
        report: &mut impl FnMut(LibraryProgress),
    ) -> Result<bool, LibraryError> {
        measure(LibraryStage::DuplicateCheck, report, |_| {
            Ok(self.read_original_bytes(identity)?.is_some())
        })
    }

    /// List source identities without loading sample rows or original bytes.
    pub fn list_activity_ids(&self) -> Result<Vec<SourceIdentity>, LibraryError> {
        let mut statement = self
            .database
            .prepare("SELECT source_sha256 FROM activities ORDER BY start_unix_ms DESC")?;
        let hashes = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        hashes
            .map(|hash| source_identity(hash.map_err(LibraryError::Database)?))
            .collect()
    }

    /// One row per saved activity, newest first, with sample coverage counted in SQL so that
    /// filtering never loads sample rows.
    pub fn activity_overviews(&self) -> Result<Vec<ActivityOverview>, LibraryError> {
        let mut statement = self.database.prepare(
            "SELECT a.source_sha256, a.sport, a.start_unix_ms, a.end_unix_ms, a.total_distance_m, \
             count(s.sample_index), count(s.heart_rate_bpm), count(s.altitude_m), \
             a.manufacturer_id, a.product_id, a.timer_seconds, a.elapsed_seconds, \
             a.avg_speed_m_s FROM activities a LEFT JOIN samples s ON s.source_sha256 = a.source_sha256 \
             GROUP BY a.source_sha256 ORDER BY a.start_unix_ms DESC, a.source_sha256 DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<f64>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<f64>>(10)?,
                row.get::<_, Option<f64>>(11)?,
                row.get::<_, Option<f64>>(12)?,
            ))
        })?;
        rows.map(|row| {
            let (
                hash,
                sport,
                start,
                end,
                distance,
                samples,
                heart_rate,
                altitude,
                maker,
                product,
                timer,
                elapsed,
                avg_speed,
            ) = row?;
            let count = |value: i64| usize::try_from(value).map_err(|_| LibraryError::Incomplete);
            let id = |value: Option<i64>| {
                value
                    .map(u16::try_from)
                    .transpose()
                    .map_err(|_| LibraryError::Incomplete)
            };
            let device = id(maker)?
                .zip(id(product)?)
                .map(|(manufacturer, product)| DeviceId {
                    manufacturer,
                    product,
                });
            Ok(ActivityOverview {
                identity: source_identity(hash)?,
                sport: sport_from_code(sport).ok_or(LibraryError::Incomplete)?,
                start_unix_ms: start,
                end_unix_ms: end,
                total_distance_m: distance,
                timer_seconds: timer,
                elapsed_seconds: elapsed,
                avg_speed_m_s: avg_speed,
                sample_count: count(samples)?,
                heart_rate_samples: count(heart_rate)?,
                altitude_samples: count(altitude)?,
                device,
            })
        })
        .collect()
    }

    /// Load the six newest running activities that have a usable distance and duration.
    /// Original bytes are authenticated before an activity can be used as evidence.
    pub fn recent_running_activities(&self) -> Result<Vec<ImportedActivity>, LibraryError> {
        let mut statement = self.database.prepare(
            "SELECT source_sha256 FROM activities \
             WHERE sport = 1 AND total_distance_m > 0 AND end_unix_ms > start_unix_ms \
             ORDER BY start_unix_ms DESC, source_sha256 DESC LIMIT 6",
        )?;
        let hashes = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let identities = hashes
            .map(|hash| source_identity(hash.map_err(LibraryError::Database)?))
            .collect::<Result<Vec<_>, _>>()?;
        identities
            .into_iter()
            .map(|identity| {
                if self.read_original_bytes(&identity)?.is_none() {
                    return Err(LibraryError::Incomplete);
                }
                self.find_activity(&identity)?
                    .ok_or(LibraryError::Incomplete)
            })
            .collect()
    }

    /// Read canonical activity facts saved in SQLCipher. Missing identity is normal.
    pub fn find_activity(
        &self,
        identity: &SourceIdentity,
    ) -> Result<Option<ImportedActivity>, LibraryError> {
        let row = self
            .database
            .query_row(
                "SELECT object_name, manufacturer_id, product_id, created_at_unix_ms, sport, \
                 start_unix_ms, end_unix_ms, total_distance_m, fit_sport, fit_sub_sport, \
                 timer_seconds, total_ascent_m, elapsed_seconds, avg_heart_rate_bpm, \
                 avg_speed_m_s FROM activities WHERE source_sha256 = ?1",
                [identity.sha256.as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<f64>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, Option<i64>>(9)?,
                        row.get::<_, Option<f64>>(10)?,
                        row.get::<_, Option<f64>>(11)?,
                        row.get::<_, Option<f64>>(12)?,
                        row.get::<_, Option<f64>>(13)?,
                        row.get::<_, Option<f64>>(14)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            object_name,
            manufacturer,
            product,
            created,
            sport,
            start,
            end,
            distance,
            fit_sport,
            fit_sub_sport,
            timer_seconds,
            total_ascent_m,
            elapsed_seconds,
            avg_heart_rate_bpm,
            avg_speed_m_s,
        )) = row
        else {
            return Ok(None);
        };
        if !valid_object_name(&object_name) || !self.objects.join(&object_name).is_file() {
            return Err(LibraryError::Incomplete);
        }
        let sport = sport_from_code(sport).ok_or(LibraryError::Incomplete)?;
        let (fit_sport, fit_sub_sport) = (fit_code(fit_sport)?, fit_code(fit_sub_sport)?);
        let manufacturer_id = manufacturer
            .map(u16::try_from)
            .transpose()
            .map_err(|_| LibraryError::Incomplete)?;
        let product_id = product
            .map(u16::try_from)
            .transpose()
            .map_err(|_| LibraryError::Incomplete)?;
        let mut statement = self.database.prepare(
            "SELECT timestamp_unix_ms, distance_m, speed_m_s, heart_rate_bpm, altitude_m \
             FROM samples WHERE source_sha256 = ?1 ORDER BY sample_index",
        )?;
        let rows = statement.query_map([identity.sha256.as_slice()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<f64>>(1)?,
                row.get::<_, Option<f64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<f64>>(4)?,
            ))
        })?;
        let mut samples = Vec::new();
        for row in rows {
            let (timestamp_unix_ms, distance_m, speed_m_s, heart_rate_bpm, altitude_m) = row?;
            samples.push(ActivitySample {
                timestamp_unix_ms,
                distance_m,
                speed_m_s,
                heart_rate_bpm: heart_rate_bpm
                    .map(u8::try_from)
                    .transpose()
                    .map_err(|_| LibraryError::Incomplete)?,
                altitude_m,
            });
        }
        Ok(Some(ImportedActivity {
            source: ActivitySource {
                identity: identity.clone(),
                provenance: FitProvenance {
                    manufacturer_id,
                    product_id,
                    created_at_unix_ms: created,
                },
            },
            data: ActivityData {
                sport,
                fit_sport,
                fit_sub_sport,
                start_unix_ms: start,
                end_unix_ms: end,
                total_distance_m: distance,
                timer_seconds,
                total_ascent_m,
                elapsed_seconds,
                avg_heart_rate_bpm,
                avg_speed_m_s,
                samples,
            },
        }))
    }

    /// Decrypt the immutable source object and verify its content hash.
    pub fn read_original_bytes(
        &self,
        identity: &SourceIdentity,
    ) -> Result<Option<Vec<u8>>, LibraryError> {
        let object_name: Option<String> = self
            .database
            .query_row(
                "SELECT object_name FROM activities WHERE source_sha256 = ?1",
                [identity.sha256.as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(object_name) = object_name else {
            return Ok(None);
        };
        read_original(&self.objects, &self.object_key, identity, &object_name).map(Some)
    }

    /// Upgrade a version-1 library in one transaction. Add the new columns, then re-read each
    /// immutable original to fill its FIT sport codes, canonical sport, and altitude. A failed
    /// or interrupted upgrade rolls back, so the next open starts again from version 1.
    fn upgrade_from_version_1(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        transaction.execute_batch(
            "ALTER TABLE activities ADD COLUMN fit_sport INTEGER;
             ALTER TABLE activities ADD COLUMN fit_sub_sport INTEGER;
             ALTER TABLE samples ADD COLUMN altitude_m REAL;",
        )?;
        let stored: Vec<(Vec<u8>, String)> = transaction
            .prepare("SELECT source_sha256, object_name FROM activities")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (hash, object_name) in stored {
            let identity = source_identity(hash)?;
            let original = read_original(&self.objects, &self.object_key, &identity, &object_name)?;
            let imported = import_fit_activity(&original)?;
            let sample_count: i64 = transaction.query_row(
                "SELECT count(*) FROM samples WHERE source_sha256 = ?1",
                [identity.sha256.as_slice()],
                |row| row.get(0),
            )?;
            if imported.source.identity != identity
                || usize::try_from(sample_count).ok() != Some(imported.data.samples.len())
            {
                return Err(LibraryError::Incomplete);
            }
            transaction.execute(
                "UPDATE activities SET sport = ?2, fit_sport = ?3, fit_sub_sport = ?4 \
                 WHERE source_sha256 = ?1",
                params![
                    identity.sha256.as_slice(),
                    sport_code(imported.data.sport),
                    imported.data.fit_sport,
                    imported.data.fit_sub_sport,
                ],
            )?;
            let mut update = transaction.prepare(
                "UPDATE samples SET altitude_m = ?3 WHERE source_sha256 = ?1 AND sample_index = ?2",
            )?;
            for (index, sample) in imported.data.samples.iter().enumerate() {
                if let Some(altitude_m) = sample.altitude_m {
                    update.execute(params![
                        identity.sha256.as_slice(),
                        index as i64,
                        altitude_m
                    ])?;
                }
            }
        }
        transaction.execute_batch("PRAGMA user_version = 2;")?;
        transaction.commit()?;
        Ok(())
    }

    /// Version 3 adds the chat, which starts empty.
    fn upgrade_to_version_3(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        transaction.execute_batch(CONVERSATION_SCHEMA)?;
        transaction.execute_batch("PRAGMA user_version = 3;")?;
        transaction.commit()?;
        Ok(())
    }

    /// Version 4 adds each session's timer time, read again from each immutable original. A
    /// failed or interrupted upgrade rolls back, so the next open starts again from version 3.
    fn upgrade_to_version_4(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        transaction.execute_batch("ALTER TABLE activities ADD COLUMN timer_seconds REAL;")?;
        let stored: Vec<(Vec<u8>, String)> = transaction
            .prepare("SELECT source_sha256, object_name FROM activities")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (hash, object_name) in stored {
            let identity = source_identity(hash)?;
            let original = read_original(&self.objects, &self.object_key, &identity, &object_name)?;
            let imported = import_fit_activity(&original)?;
            if imported.source.identity != identity {
                return Err(LibraryError::Incomplete);
            }
            transaction.execute(
                "UPDATE activities SET timer_seconds = ?2 WHERE source_sha256 = ?1",
                params![identity.sha256.as_slice(), imported.data.timer_seconds],
            )?;
        }
        transaction.execute_batch("PRAGMA user_version = 4;")?;
        transaction.commit()?;
        Ok(())
    }

    /// Version 5 adds strength training as a sport. Each saved sport is mapped again from its
    /// stored FIT codes, in one transaction.
    fn upgrade_to_version_5(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        let stored: Vec<(Vec<u8>, Option<i64>, Option<i64>)> = transaction
            .prepare("SELECT source_sha256, fit_sport, fit_sub_sport FROM activities")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (hash, fit_sport, fit_sub_sport) in stored {
            let sport = canonical_sport(fit_code(fit_sport)?, fit_code(fit_sub_sport)?);
            transaction.execute(
                "UPDATE activities SET sport = ?2 WHERE source_sha256 = ?1",
                params![hash, sport_code(sport)],
            )?;
        }
        transaction.execute_batch("PRAGMA user_version = 5;")?;
        transaction.commit()?;
        Ok(())
    }

    /// Version 6 adds the athlete's memory (D17), which starts empty. Updates start reading at the
    /// first saved turn, so memory can learn from the chats before it.
    fn upgrade_to_version_6(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        transaction.execute_batch(MEMORY_SCHEMA)?;
        transaction.execute_batch("PRAGMA user_version = 6;")?;
        transaction.commit()?;
        Ok(())
    }

    /// Version 7 adds the device's own summary values for each session: total ascent, elapsed
    /// time, average heart rate, and average speed, read again from each immutable original (D18).
    /// A failed or interrupted upgrade rolls back, so the next open starts again from version 6.
    fn upgrade_to_version_7(&mut self) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        transaction.execute_batch(
            "ALTER TABLE activities ADD COLUMN total_ascent_m REAL;
             ALTER TABLE activities ADD COLUMN elapsed_seconds REAL;
             ALTER TABLE activities ADD COLUMN avg_heart_rate_bpm REAL;
             ALTER TABLE activities ADD COLUMN avg_speed_m_s REAL;",
        )?;
        let stored: Vec<(Vec<u8>, String)> = transaction
            .prepare("SELECT source_sha256, object_name FROM activities")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (hash, object_name) in stored {
            let identity = source_identity(hash)?;
            let original = read_original(&self.objects, &self.object_key, &identity, &object_name)?;
            let imported = import_fit_activity(&original)?;
            if imported.source.identity != identity {
                return Err(LibraryError::Incomplete);
            }
            let data = &imported.data;
            transaction.execute(
                "UPDATE activities SET total_ascent_m = ?2, elapsed_seconds = ?3, \
                 avg_heart_rate_bpm = ?4, avg_speed_m_s = ?5 WHERE source_sha256 = ?1",
                params![
                    identity.sha256.as_slice(),
                    data.total_ascent_m,
                    data.elapsed_seconds,
                    data.avg_heart_rate_bpm,
                    data.avg_speed_m_s,
                ],
            )?;
        }
        transaction.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        transaction.commit()?;
        Ok(())
    }

    /// The whole chat: every turn in order, and the summary of the older ones.
    pub fn conversation(&self) -> Result<Conversation, LibraryError> {
        let mut statement = self.database.prepare(
            "SELECT turn_index, day, user_text, reply_text, citations \
             FROM conversation_turns ORDER BY turn_index",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut turns = Vec::new();
        for row in rows {
            let (index, day, user, reply_text, citations) = row?;
            if usize::try_from(index).ok() != Some(turns.len()) {
                return Err(LibraryError::Incomplete);
            }
            turns.push(ConversationTurn {
                day,
                user,
                reply: match reply_text {
                    None => TurnReply::Quiet,
                    Some(text) => TurnReply::Text {
                        text,
                        citations: citations
                            .split('\n')
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .collect(),
                    },
                },
            });
        }
        let summary = self
            .database
            .query_row(
                "SELECT summary_text, turns_covered FROM conversation_summary WHERE id = 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .map(|(text, covered)| {
                usize::try_from(covered)
                    .ok()
                    .filter(|covered| *covered <= turns.len())
                    .map(|turns_covered| ConversationSummary {
                        text,
                        turns_covered,
                    })
                    .ok_or(LibraryError::Incomplete)
            })
            .transpose()?;
        Ok(Conversation { turns, summary })
    }

    /// Add turns at the end of the chat. `first_index` is the index of the first one, so a
    /// retried save cannot add a turn twice.
    pub fn append_conversation_turns(
        &mut self,
        first_index: usize,
        turns: &[ConversationTurn],
    ) -> Result<(), LibraryError> {
        let transaction = self.database.transaction()?;
        let count: i64 =
            transaction.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
                row.get(0)
            })?;
        if usize::try_from(count).ok() != Some(first_index) {
            return Err(LibraryError::Incomplete);
        }
        {
            let mut insert = transaction.prepare(
                "INSERT INTO conversation_turns (turn_index, day, user_text, reply_text, \
                 citations) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (offset, turn) in turns.iter().enumerate() {
                let (reply_text, citations) = match &turn.reply {
                    TurnReply::Quiet => (None, String::new()),
                    TurnReply::Text { text, citations } => {
                        if citations
                            .iter()
                            .any(|id| id.is_empty() || id.contains('\n'))
                        {
                            return Err(LibraryError::Incomplete);
                        }
                        (Some(text.as_str()), citations.join("\n"))
                    }
                };
                insert.execute(params![
                    (first_index + offset) as i64,
                    turn.day,
                    turn.user,
                    reply_text,
                    citations,
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Replace the summary of the older turns.
    pub fn save_conversation_summary(
        &mut self,
        summary: &ConversationSummary,
    ) -> Result<(), LibraryError> {
        let count: i64 =
            self.database
                .query_row("SELECT count(*) FROM conversation_turns", [], |row| {
                    row.get(0)
                })?;
        if usize::try_from(count).map_or(true, |count| summary.turns_covered > count) {
            return Err(LibraryError::Incomplete);
        }
        self.database.execute(
            "INSERT INTO conversation_summary (id, summary_text, turns_covered) \
             VALUES (1, ?1, ?2) ON CONFLICT(id) DO UPDATE SET \
             summary_text = excluded.summary_text, turns_covered = excluded.turns_covered",
            params![summary.text, summary.turns_covered as i64],
        )?;
        Ok(())
    }

    /// The athlete's memory as it is saved.
    pub fn athlete_memory(&self) -> Result<AthleteMemory, LibraryError> {
        read_memory(&self.database)
    }

    /// Save memory the athlete wrote. It saves only if no one changed memory since the athlete
    /// read `expected_revision`, so an edit never overwrites an update it did not see.
    pub fn save_athlete_memory(
        &mut self,
        text: &str,
        expected_revision: i64,
    ) -> Result<MemoryWrite, LibraryError> {
        let text = normalize(text);
        if let Err(error) = check_text(&text) {
            return Ok(MemoryWrite::Refused(error));
        }
        let transaction = self.database.transaction()?;
        let memory = read_memory(&transaction)?;
        if memory.revision != expected_revision {
            return Ok(MemoryWrite::Conflict);
        }
        let revision = write_memory(&transaction, &memory, &text, memory.read_through, "athlete")?;
        transaction.commit()?;
        Ok(MemoryWrite::Saved { revision })
    }

    /// Empty memory at the athlete's request. Updates then start after the newest turn, so the
    /// chat so far cannot fill it again.
    pub fn clear_athlete_memory(
        &mut self,
        expected_revision: i64,
    ) -> Result<MemoryWrite, LibraryError> {
        let transaction = self.database.transaction()?;
        let memory = read_memory(&transaction)?;
        if memory.revision != expected_revision {
            return Ok(MemoryWrite::Conflict);
        }
        let turns = turn_count(&transaction)?;
        let revision = write_memory(&transaction, &memory, "", turns, "athlete")?;
        transaction.commit()?;
        Ok(MemoryWrite::Saved { revision })
    }

    /// Commit an update that read memory at `expected_revision` and the turns before
    /// `read_through`. Its edits apply all or none. An empty list changes no line and only moves
    /// `read_through`. A conflict or a refused edit leaves memory and `read_through` as they were.
    pub fn commit_memory_update(
        &mut self,
        expected_revision: i64,
        edits: &[MemoryEdit],
        read_through: usize,
    ) -> Result<MemoryWrite, LibraryError> {
        let transaction = self.database.transaction()?;
        let memory = read_memory(&transaction)?;
        if memory.revision != expected_revision {
            return Ok(MemoryWrite::Conflict);
        }
        if read_through < memory.read_through || read_through > turn_count(&transaction)? {
            return Err(LibraryError::Incomplete);
        }
        let text = match apply_edits(&memory.text, edits) {
            Ok(text) => text,
            Err(error) => return Ok(MemoryWrite::Refused(error)),
        };
        let revision = if text == memory.text {
            transaction.execute(
                "UPDATE athlete_memory SET read_through = ?1, failures = 0 WHERE id = 1",
                params![read_through as i64],
            )?;
            memory.revision
        } else {
            write_memory(&transaction, &memory, &text, read_through, "update")?
        };
        transaction.commit()?;
        Ok(MemoryWrite::Saved { revision })
    }

    /// Count a failed update of the turns after `read_through`. The third failure in a row moves
    /// `read_through` to `batch_end`, so no batch of turns can block memory forever.
    pub fn record_memory_update_failure(
        &mut self,
        batch_end: usize,
    ) -> Result<MemoryFailure, LibraryError> {
        let transaction = self.database.transaction()?;
        let memory = read_memory(&transaction)?;
        if batch_end < memory.read_through || batch_end > turn_count(&transaction)? {
            return Err(LibraryError::Incomplete);
        }
        let failures = memory.failures + 1;
        let outcome = if failures >= MAX_MEMORY_UPDATE_FAILURES {
            transaction.execute(
                "UPDATE athlete_memory SET read_through = ?1, failures = 0 WHERE id = 1",
                params![batch_end as i64],
            )?;
            MemoryFailure::Skipped
        } else {
            transaction.execute(
                "UPDATE athlete_memory SET failures = ?1 WHERE id = 1",
                params![i64::from(failures)],
            )?;
            MemoryFailure::Counted { failures }
        };
        transaction.commit()?;
        Ok(outcome)
    }

    /// Opt-in three-layer memory experiment (PR #75): idempotently initializes encrypted suppression,
    /// external-content FTS5 (L1), and materialized hot-cache (L0) tables inside the existing
    /// SQLCipher library without changing `SCHEMA_VERSION` or production defaults.
    pub fn ensure_memory_layers(&mut self) -> Result<(), LibraryError> {
        memory_layers::ensure_schema(&mut self.database)
    }

    /// Persisted cursor and eligibility watermark for the three-layer memory experiment.
    pub fn memory_layer_state(&self) -> Result<MemoryLayerState, LibraryError> {
        memory_layers::read_state(&self.database)
    }

    /// Rebuild the encrypted FTS5 index (L1) strictly from currently eligible L2 turns.
    pub fn rebuild_memory_search_index(&mut self) -> Result<usize, LibraryError> {
        memory_layers::rebuild_l1_index(&mut self.database)
    }

    /// Return the model-safe view of the conversation, with cleared/suppressed turns and any
    /// summary covering them excluded in code.
    pub fn eligible_conversation_for_model(&self) -> Result<Conversation, LibraryError> {
        let full = self.conversation()?;
        memory_layers::eligible_conversation_for_model(&self.database, &full)
    }

    /// Return the model-safe legacy Markdown profile (`athlete_memory`), failing closed to empty
    /// if named-turn suppression invalidated unlinked legacy provenance.
    pub fn eligible_legacy_profile_for_model(&self) -> Result<String, LibraryError> {
        memory_layers::eligible_legacy_profile_for_model(&self.database)
    }

    /// Return all eligible L2 turns in chronological order without duplicating the transcript.
    pub fn eligible_history_turns(&self) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
        memory_layers::eligible_l2_turns(&self.database)
    }

    /// Return eligible L2 turns starting at `from_turn_index` for incremental L0 projection.
    pub fn eligible_history_turns_from(
        &self,
        from_turn_index: usize,
    ) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
        memory_layers::eligible_l2_turns_from(&self.database, from_turn_index)
    }

    /// Bounded read-only L1 search over encrypted FTS5 returning verbatim L2 excerpts with dates
    /// and stable source IDs.
    pub fn search_conversation_history(
        &self,
        request: &HistorySearchRequest,
    ) -> Result<Vec<HistorySearchHit>, LibraryError> {
        memory_layers::search_history(&self.database, request)
    }

    /// Bounded verbatim L2 window around `center_turn_index`, omitting cleared/suppressed turns.
    pub fn read_history_window(
        &self,
        center_turn_index: usize,
        radius: usize,
    ) -> Result<Vec<HistoryEvent>, LibraryError> {
        memory_layers::read_history_window(&self.database, center_turn_index, radius)
    }

    /// Clear all three memory layers and legacy profile for model use atomically while retaining
    /// visible L2 chat.
    pub fn clear_memory_layers(&mut self) -> Result<(), LibraryError> {
        memory_layers::clear_all_layers(&mut self.database)
    }

    /// Suppress specific named L2 turns in code across search, windows, summaries, routing,
    /// extraction, and L0 rebuilds; fails closed on unlinked legacy `athlete_memory`.
    /// Limit: suppresses only the named turn indices (not echoes in other turns).
    pub fn forget_history_turns(
        &mut self,
        turn_indices: &[usize],
    ) -> Result<ForgetReport, LibraryError> {
        memory_layers::forget_turns(&mut self.database, turn_indices)
    }

    /// Suppress named L2 turns plus any other turns echoing `transient_terms` (matched once at
    /// forget time without persisting tombstones), scrub matching lines from legacy
    /// `athlete_memory`, purge matching L0 facts/edits, and rebuild FTS5.
    pub fn forget_history_turns_and_echoes(
        &mut self,
        turn_indices: &[usize],
        transient_terms: &[&str],
    ) -> Result<ForgetReport, LibraryError> {
        memory_layers::forget_turns_and_echoes(&mut self.database, turn_indices, transient_terms)
    }

    /// Record an L0 extraction error or context overflow without advancing `l0_projected_through`
    /// or modifying existing L0 facts.
    pub fn record_l0_projection_failure(
        &mut self,
        reason: L0ProjectionFailureReason,
    ) -> Result<L0ProjectionOutcome, LibraryError> {
        memory_layers::record_l0_projection_failure(&mut self.database, reason)
    }

    /// Incrementally commit validated L0 deltas up to `batch_end`, verifying source support and
    /// advancing `l0_projected_through` atomically.
    pub fn apply_l0_projection_batch(
        &mut self,
        deltas: &[FactDelta],
        batch_end: usize,
    ) -> Result<L0ProjectionOutcome, LibraryError> {
        memory_layers::apply_l0_projection_batch(&mut self.database, deltas, batch_end)
    }

    /// Re-verify all persisted derived L0 facts against their cited L2 turns, marking unsupported
    /// or mis-cited entries `FactStatus::Unverified`.
    pub fn verify_l0_sources(&mut self) -> Result<Vec<MaterializedFact>, LibraryError> {
        memory_layers::verify_l0_sources(&mut self.database)
    }

    /// Persist an explicit athlete edit in L0. Outranks derived facts and survives rebuilds.
    pub fn save_l0_user_edit(
        &mut self,
        slot: FactSlot,
        fact_key: &str,
        value: &str,
        effective_date: &str,
    ) -> Result<i64, LibraryError> {
        memory_layers::save_l0_user_edit(&mut self.database, slot, fact_key, value, effective_date)
    }

    /// Atomically rebuild the L0 hot cache from chronological deltas plus persisted user edits.
    pub fn rebuild_l0_cache(
        &mut self,
        deltas: &[FactDelta],
        projected_through: usize,
    ) -> Result<Vec<MaterializedFact>, LibraryError> {
        memory_layers::rebuild_l0_cache(&mut self.database, deltas, projected_through)
    }

    /// Read all persisted L0 facts directly (O(1), no search).
    pub fn l0_facts(&self) -> Result<Vec<MaterializedFact>, LibraryError> {
        memory_layers::read_l0_facts(&self.database)
    }

    /// True when L0 projection recorded a failure or unread eligible L2 turns exist after
    /// `l0_projected_through`.
    pub fn is_l0_cache_stale(&self) -> Result<bool, LibraryError> {
        memory_layers::is_l0_cache_stale(&self.database)
    }

    /// Render the L0 prompt view while enforcing staleness signaling whenever projection failed
    /// or lags behind eligible L2 turns.
    pub fn render_l0_prompt_view(&self) -> Result<String, LibraryError> {
        memory_layers::render_l0_prompt_view_for_library(&self.database)
    }

    fn recover_orphans(&self) -> Result<(), LibraryError> {
        let mut statement = self
            .database
            .prepare("SELECT object_name FROM activities")?;
        let names = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut referenced = HashSet::new();
        for name in names {
            let name = name?;
            if !valid_object_name(&name) || !self.objects.join(&name).is_file() {
                return Err(LibraryError::Incomplete);
            }
            referenced.insert(name);
        }
        for entry in fs::read_dir(&self.objects)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (valid_object_name(&name) && !referenced.contains(name.as_ref()))
                || name.strip_prefix(".tmp-").is_some_and(valid_object_name)
            {
                fs::remove_file(entry.path())?;
            }
        }
        sync_directory(&self.objects)?;
        Ok(())
    }
}

fn derive_key(secret: &[u8; 32], purpose: &[u8]) -> Result<Zeroizing<[u8; 32]>, LibraryError> {
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<Sha256>::new(None, secret)
        .expand(purpose, &mut *key)
        .map_err(|_| LibraryError::EncryptionUnavailable)?;
    Ok(key)
}

fn set_database_key(database: &Connection, key: &[u8; 32]) -> Result<(), LibraryError> {
    let mut sql = Zeroizing::new(String::from("PRAGMA key = \"x'"));
    for byte in key {
        write!(&mut *sql, "{byte:02x}").map_err(|_| LibraryError::EncryptionUnavailable)?;
    }
    sql.push_str("'\";");
    database.execute_batch(&sql)?;
    Ok(())
}

/// The chat (version 3). A quiet turn has no reply text. Citations are source ids, one per line.
const CONVERSATION_SCHEMA: &str = "CREATE TABLE conversation_turns (
        turn_index INTEGER PRIMARY KEY CHECK(turn_index >= 0),
        day TEXT NOT NULL,
        user_text TEXT NOT NULL,
        reply_text TEXT,
        citations TEXT NOT NULL
    );
    CREATE TABLE conversation_summary (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        summary_text TEXT NOT NULL,
        turns_covered INTEGER NOT NULL CHECK(turns_covered >= 0)
    );";

/// One row: the memory, its revision, the turns that updates have read, and failed updates on the
/// turns after those.
const MEMORY_SCHEMA: &str = "CREATE TABLE athlete_memory (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        memory_text TEXT NOT NULL,
        revision INTEGER NOT NULL CHECK(revision >= 0),
        read_through INTEGER NOT NULL CHECK(read_through >= 0),
        failures INTEGER NOT NULL CHECK(failures >= 0),
        updated_at_unix_ms INTEGER,
        updated_by TEXT CHECK(updated_by IN ('athlete', 'update'))
    );
    INSERT INTO athlete_memory (id, memory_text, revision, read_through, failures)
        VALUES (1, '', 0, 0, 0);";

fn create_schema(database: &mut Connection) -> Result<(), LibraryError> {
    let transaction = database.transaction()?;
    transaction.execute_batch(
        "CREATE TABLE activities (
            source_sha256 BLOB PRIMARY KEY CHECK(length(source_sha256) = 32),
            object_name TEXT NOT NULL UNIQUE,
            manufacturer_id INTEGER,
            product_id INTEGER,
            created_at_unix_ms INTEGER,
            sport INTEGER NOT NULL,
            start_unix_ms INTEGER NOT NULL,
            end_unix_ms INTEGER NOT NULL,
            total_distance_m REAL,
            fit_sport INTEGER,
            fit_sub_sport INTEGER,
            timer_seconds REAL,
            total_ascent_m REAL,
            elapsed_seconds REAL,
            avg_heart_rate_bpm REAL,
            avg_speed_m_s REAL
        );
        CREATE TABLE samples (
            source_sha256 BLOB NOT NULL REFERENCES activities(source_sha256),
            sample_index INTEGER NOT NULL,
            timestamp_unix_ms INTEGER NOT NULL,
            distance_m REAL,
            speed_m_s REAL,
            heart_rate_bpm INTEGER,
            altitude_m REAL,
            PRIMARY KEY(source_sha256, sample_index)
        );
        ",
    )?;
    transaction.execute_batch(CONVERSATION_SCHEMA)?;
    transaction.execute_batch(MEMORY_SCHEMA)?;
    transaction.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    transaction.commit()?;
    Ok(())
}

fn save_activity(
    transaction: &rusqlite::Transaction<'_>,
    activity: &ImportedActivity,
    object_name: &str,
    report: &mut dyn FnMut(LibraryProgress),
) -> Result<(), LibraryError> {
    transaction.execute(
        "INSERT INTO activities (source_sha256, object_name, manufacturer_id, product_id, \
         created_at_unix_ms, sport, start_unix_ms, end_unix_ms, total_distance_m, fit_sport, \
         fit_sub_sport, timer_seconds, total_ascent_m, elapsed_seconds, avg_heart_rate_bpm, \
         avg_speed_m_s) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            activity.source.identity.sha256.as_slice(),
            object_name,
            activity.source.provenance.manufacturer_id,
            activity.source.provenance.product_id,
            activity.source.provenance.created_at_unix_ms,
            sport_code(activity.data.sport),
            activity.data.start_unix_ms,
            activity.data.end_unix_ms,
            activity.data.total_distance_m,
            activity.data.fit_sport,
            activity.data.fit_sub_sport,
            activity.data.timer_seconds,
            activity.data.total_ascent_m,
            activity.data.elapsed_seconds,
            activity.data.avg_heart_rate_bpm,
            activity.data.avg_speed_m_s,
        ],
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO samples (source_sha256, sample_index, timestamp_unix_ms, distance_m, \
         speed_m_s, heart_rate_bpm, altitude_m) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let started = Instant::now();
    let total = activity.data.samples.len();
    // Bound event volume even at the importer limit. Never emit one IPC event per row.
    let stride = (total / 100).max(1024);
    for (index, sample) in activity.data.samples.iter().enumerate() {
        insert.execute(params![
            activity.source.identity.sha256.as_slice(),
            index as i64,
            sample.timestamp_unix_ms,
            sample.distance_m,
            sample.speed_m_s,
            sample.heart_rate_bpm,
            sample.altitude_m,
        ])?;
        let completed = index + 1;
        if completed % stride == 0 || completed == total {
            report(LibraryProgress::SamplesWritten {
                completed,
                total,
                elapsed: started.elapsed(),
            });
        }
    }
    Ok(())
}

/// Failed updates in a row on the same turns before those turns are skipped.
pub const MAX_MEMORY_UPDATE_FAILURES: u32 = 3;

/// The athlete's memory as it is saved (D17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AthleteMemory {
    pub text: String,
    /// Moves on every change of the text, by the athlete or by an update.
    pub revision: i64,
    /// Updates have read the turns before this index.
    pub read_through: usize,
    /// Failed updates in a row on the turns after `read_through`.
    pub failures: u32,
    pub updated_at_unix_ms: Option<i64>,
    pub updated_by: Option<MemoryAuthor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAuthor {
    Athlete,
    Update,
}

/// The result of a write to memory. Only `Saved` changed anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryWrite {
    Saved {
        revision: i64,
    },
    /// Memory changed after the writer read it; the writer reads it again.
    Conflict,
    /// The text or the edits were refused.
    Refused(MemoryError),
}

/// The result of counting a failed update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryFailure {
    Counted {
        failures: u32,
    },
    /// The failed turns were skipped and will not be read again.
    Skipped,
}

fn read_memory(database: &Connection) -> Result<AthleteMemory, LibraryError> {
    let (text, revision, read_through, failures, updated_at_unix_ms, updated_by) = database
        .query_row(
            "SELECT memory_text, revision, read_through, failures, updated_at_unix_ms, \
             updated_by FROM athlete_memory WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )?;
    let updated_by = match updated_by.as_deref() {
        None => None,
        Some("athlete") => Some(MemoryAuthor::Athlete),
        Some("update") => Some(MemoryAuthor::Update),
        Some(_) => return Err(LibraryError::Incomplete),
    };
    Ok(AthleteMemory {
        text,
        revision,
        read_through: usize::try_from(read_through).map_err(|_| LibraryError::Incomplete)?,
        failures: u32::try_from(failures).map_err(|_| LibraryError::Incomplete)?,
        updated_at_unix_ms,
        updated_by,
    })
}

/// Write new text with the next revision, and return that revision.
fn write_memory(
    database: &Connection,
    memory: &AthleteMemory,
    text: &str,
    read_through: usize,
    author: &str,
) -> Result<i64, LibraryError> {
    let revision = memory.revision + 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    database.execute(
        "UPDATE athlete_memory SET memory_text = ?1, revision = ?2, read_through = ?3, \
         failures = 0, updated_at_unix_ms = ?4, updated_by = ?5 WHERE id = 1",
        params![text, revision, read_through as i64, now, author],
    )?;
    Ok(revision)
}

fn turn_count(database: &Connection) -> Result<usize, LibraryError> {
    let count: i64 = database.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    usize::try_from(count).map_err(|_| LibraryError::Incomplete)
}

/// A saved activity's stored facts and sample coverage, without its samples.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityOverview {
    pub identity: SourceIdentity,
    pub sport: Sport,
    pub start_unix_ms: i64,
    pub end_unix_ms: i64,
    pub total_distance_m: Option<f64>,
    /// The session's timer time in seconds, when the file records it.
    pub timer_seconds: Option<f64>,
    /// The device's elapsed time in seconds, pauses included, when the file records it.
    pub elapsed_seconds: Option<f64>,
    /// The device's average speed in meters per second, when the file records it.
    pub avg_speed_m_s: Option<f64>,
    pub sample_count: usize,
    pub heart_rate_samples: usize,
    pub altitude_samples: usize,
    /// The recording device, when the FIT file names both its manufacturer and product.
    pub device: Option<DeviceId>,
}

/// A recording device as a FIT file identifies it: manufacturer and product numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceId {
    pub manufacturer: u16,
    pub product: u16,
}

impl DeviceId {
    /// The manufacturer's name from the FIT profile, such as "Coros" or "Garmin", or `None` for
    /// a number the profile does not name.
    pub fn manufacturer_name(&self) -> Option<String> {
        use fitparser::profile::field_types::Manufacturer;
        let name = match Manufacturer::from(self.manufacturer) {
            Manufacturer::Value(_) => return None,
            maker => maker.to_string(),
        };
        Some(
            name.split('_')
                .map(|word| {
                    let mut letters = word.chars();
                    letters
                        .next()
                        .map(|first| first.to_uppercase().chain(letters).collect::<String>())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// Stored sport codes. Version 1 used 0, 1, and 2 with the same meanings.
fn sport_code(sport: Sport) -> i64 {
    match sport {
        Sport::Unknown => 0,
        Sport::Running => 1,
        Sport::Other => 2,
        Sport::Cycling => 3,
        Sport::Swimming => 4,
        Sport::Walking => 5,
        Sport::Hiking => 6,
        Sport::Rowing => 7,
        Sport::CrossCountrySkiing => 8,
        Sport::StrengthTraining => 9,
    }
}

/// A stored FIT sport or sub-sport code, which the importer read as one byte.
fn fit_code(code: Option<i64>) -> Result<Option<u8>, LibraryError> {
    code.map(u8::try_from)
        .transpose()
        .map_err(|_| LibraryError::Incomplete)
}

fn sport_from_code(code: i64) -> Option<Sport> {
    Some(match code {
        0 => Sport::Unknown,
        1 => Sport::Running,
        2 => Sport::Other,
        3 => Sport::Cycling,
        4 => Sport::Swimming,
        5 => Sport::Walking,
        6 => Sport::Hiking,
        7 => Sport::Rowing,
        8 => Sport::CrossCountrySkiing,
        9 => Sport::StrengthTraining,
        _ => return None,
    })
}

/// Read and decrypt one immutable original, bounded in size and checked against its identity.
fn read_original(
    objects: &Path,
    key: &[u8; 32],
    identity: &SourceIdentity,
    object_name: &str,
) -> Result<Vec<u8>, LibraryError> {
    if !valid_object_name(object_name) {
        return Err(LibraryError::Incomplete);
    }
    let mut encrypted = Vec::new();
    File::open(objects.join(object_name))?
        .take((MAX_FIT_BYTES + OBJECT_OVERHEAD + 1) as u64)
        .read_to_end(&mut encrypted)?;
    if encrypted.len() > MAX_FIT_BYTES + OBJECT_OVERHEAD {
        return Err(LibraryError::CorruptOriginal);
    }
    decrypt_original(key, identity, &encrypted)
}

fn random_object_name() -> Result<String, LibraryError> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(|_| LibraryError::Randomness)?;
    let mut name = String::with_capacity(32 + ".fitenc".len());
    for byte in random {
        write!(&mut name, "{byte:02x}").map_err(|_| LibraryError::Randomness)?;
    }
    name.push_str(".fitenc");
    Ok(name)
}

fn valid_object_name(name: &str) -> bool {
    name.len() == 39
        && name.ends_with(".fitenc")
        && name[..32].bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn encrypt_original(
    key: &[u8; 32],
    identity: &SourceIdentity,
    bytes: &[u8],
) -> Result<Vec<u8>, LibraryError> {
    let mut nonce = [0_u8; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| LibraryError::Randomness)?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: bytes,
                aad: &identity.sha256,
            },
        )
        .map_err(|_| LibraryError::CorruptOriginal)?;
    let mut result = Vec::with_capacity(OBJECT_MAGIC.len() + NONCE_BYTES + ciphertext.len());
    result.extend_from_slice(OBJECT_MAGIC);
    result.extend_from_slice(&nonce);
    result.extend_from_slice(&ciphertext);
    Ok(result)
}

fn decrypt_original(
    key: &[u8; 32],
    identity: &SourceIdentity,
    encrypted: &[u8],
) -> Result<Vec<u8>, LibraryError> {
    if encrypted.len() < OBJECT_OVERHEAD || !encrypted.starts_with(OBJECT_MAGIC) {
        return Err(LibraryError::CorruptOriginal);
    }
    let (nonce, ciphertext) = encrypted[OBJECT_MAGIC.len()..].split_at(NONCE_BYTES);
    let plaintext = XChaCha20Poly1305::new(key.into())
        .decrypt(
            &XNonce::try_from(nonce).map_err(|_| LibraryError::CorruptOriginal)?,
            Payload {
                msg: ciphertext,
                aad: &identity.sha256,
            },
        )
        .map_err(|_| LibraryError::CorruptOriginal)?;
    if Sha256::digest(&plaintext).as_slice() != identity.sha256 {
        return Err(LibraryError::CorruptOriginal);
    }
    Ok(plaintext)
}

fn source_identity(hash: Vec<u8>) -> Result<SourceIdentity, LibraryError> {
    let sha256 = hash.try_into().map_err(|_| LibraryError::Incomplete)?;
    Ok(SourceIdentity { sha256 })
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<(), LibraryError> {
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> Result<(), LibraryError> {
    Ok(())
}
