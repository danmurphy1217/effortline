//! Sync activities from a connected service into the library (D14). Each new activity's original
//! FIT file goes through the same import as "Add FIT files", so a file already saved is skipped.
//! The first sync reads the last `FIRST_SYNC_DAYS`; later syncs start a day before the last one.
//! COROS is read from Rust; Garmin Connect from its own window (`garmin.rs`).

use crate::garmin::{SyncEvent, SyncFile, SyncList, SyncReport, SyncStatus};
use crate::library_save::{save_bytes_in_session, LibraryState};
use crate::library_secret::KeychainSecret;
use crate::secure_storage::{load_login, Service};
use effortline_core::library::ImportStatus;
use serde::{Deserialize, Serialize};
use tauri::{ipc::Channel, Manager};

const VERSION: u8 = 1;
const SYNC_FILE: &str = "service-sync.json";
const FIRST_SYNC_DAYS: u64 = 180;
/// The longest a Garmin sync waits for the athlete to finish signing in, such as with a code.
const GARMIN_SIGN_IN_WAIT: std::time::Duration = std::time::Duration::from_secs(300);
/// The longest a Garmin sync waits for its next file once the list has arrived.
const GARMIN_FILE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);
/// A Garmin original archive larger than this is not an activity.
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncRequest {
    version: u8,
    service: Service,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SyncError {
    InvalidRequest,
    Locked,
    NoLogin,
    LoginRejected,
    Unreachable,
    /// Garmin Connect needs the athlete to finish signing in, or the window was closed first.
    SignInUnfinished,
    /// The service no longer answers as its website did, so the sync stopped.
    ServiceChanged,
    LibraryUnavailable,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum SyncResponse {
    Done {
        version: u8,
        service: Service,
        imported: usize,
        already_present: usize,
        failed: usize,
    },
    Error {
        version: u8,
        code: SyncError,
    },
}

/// Progress while files download and import.
#[derive(Debug, Clone, Serialize)]
pub(super) struct SyncProgress {
    version: u8,
    done: usize,
    total: usize,
}

/// The last day each service synced through, as YYYYMMDD. It holds no secret.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncState {
    #[serde(default)]
    coros: Option<u32>,
    #[serde(default)]
    garmin: Option<u32>,
}

fn error(code: SyncError) -> SyncResponse {
    SyncResponse::Error {
        version: VERSION,
        code,
    }
}

fn day_number(day: chrono::NaiveDate) -> u32 {
    day.format("%Y%m%d").to_string().parse().unwrap_or(0)
}

/// The first day to read: a day before the last sync, or `FIRST_SYNC_DAYS` back.
fn start_day(last: Option<u32>, today: chrono::NaiveDate) -> u32 {
    let first = today - chrono::Days::new(FIRST_SYNC_DAYS);
    let from_last = last
        .and_then(|day| chrono::NaiveDate::parse_from_str(&day.to_string(), "%Y%m%d").ok())
        .map(|day| day - chrono::Days::new(1));
    day_number(from_last.map_or(first, |day| day.max(first).min(today)))
}

fn state_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|directory| directory.join(SYNC_FILE))
}

fn load_state(app: &tauri::AppHandle) -> SyncState {
    state_path(app)
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store_state(app: &tauri::AppHandle, state: &SyncState) {
    let Some(path) = state_path(app) else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(state) else {
        return;
    };
    let temporary = path.with_extension("tmp");
    if std::fs::write(&temporary, bytes).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

#[tauri::command]
pub(super) async fn sync_service(
    app: tauri::AppHandle,
    request: SyncRequest,
    on_progress: Channel<SyncProgress>,
) -> SyncResponse {
    if request.version != VERSION {
        return error(SyncError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(SyncError::Locked);
    }
    // While Delete everything runs, no sync starts, so none can save into a new library.
    let Some(ticket) = crate::delete_everything::begin_sync() else {
        return error(SyncError::LibraryUnavailable);
    };
    let service = request.service;
    let login = match load_login(service) {
        Ok(Some(login)) => login,
        Ok(None) => return error(SyncError::NoLogin),
        Err(()) => return error(SyncError::Locked),
    };
    tauri::async_runtime::spawn_blocking(move || {
        let _running = ticket;
        match service {
            Service::Coros => sync_coros(&app, &login, &on_progress),
            Service::Garmin => sync_garmin(&app, &login, &on_progress),
        }
    })
    .await
    .unwrap_or(error(SyncError::Unreachable))
}

/// Where synced files are imported, and the counts so far.
struct Importer<'a> {
    app: &'a tauri::AppHandle,
    directory: std::path::PathBuf,
    imported: usize,
    already_present: usize,
    failed: usize,
}

impl<'a> Importer<'a> {
    fn new(app: &'a tauri::AppHandle) -> Option<Self> {
        let directory = app.path().app_local_data_dir().ok()?.join("library");
        Some(Self {
            app,
            directory,
            imported: 0,
            already_present: 0,
            failed: 0,
        })
    }

    /// Import one FIT file. The library is held only while it saves, so the chat can read it
    /// meanwhile.
    fn import(&mut self, bytes: &[u8]) {
        let provider = KeychainSecret::library(&self.directory);
        let library_state = self.app.state::<LibraryState>();
        let saved = library_state.0.lock().ok().and_then(|mut library| {
            save_bytes_in_session(&mut library, bytes, &self.directory, &provider, &mut |_| {}).ok()
        });
        match saved.map(|result| result.status) {
            Some(ImportStatus::Saved) => self.imported += 1,
            Some(ImportStatus::AlreadyPresent) => self.already_present += 1,
            None => self.failed += 1,
        }
    }

    fn done(self, service: Service) -> SyncResponse {
        SyncResponse::Done {
            version: VERSION,
            service,
            imported: self.imported,
            already_present: self.already_present,
            failed: self.failed,
        }
    }
}

/// The first day to sync as YYYY-MM-DD, for Garmin Connect's list.
fn iso_day(day: u32) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        day / 10_000,
        day / 100 % 100,
        day % 100
    )
}

fn sync_garmin(
    app: &tauri::AppHandle,
    login: &crate::secure_storage::Login,
    on_progress: &Channel<SyncProgress>,
) -> SyncResponse {
    let today = chrono::Local::now().date_naive();
    let mut state = load_state(app);
    let (Some(mut importer), Ok(cache)) = (Importer::new(app), app.path().app_cache_dir()) else {
        return error(SyncError::LibraryUnavailable);
    };
    let start = iso_day(start_day(state.garmin, today));
    let Ok(sync) = crate::garmin::start_sync(app, login, &start, cache.join("garmin-sync")) else {
        return error(SyncError::Unreachable);
    };
    let started = std::time::Instant::now();
    let mut shown = false;
    let mut total = None;
    let mut archives = 0;
    let mut report: Option<SyncReport> = None;
    loop {
        if report
            .as_ref()
            .is_some_and(|report| archives >= report.saved)
        {
            break;
        }
        let wait = match total {
            None if !shown => crate::garmin::SHOW_AFTER.saturating_sub(started.elapsed()),
            None => GARMIN_SIGN_IN_WAIT.saturating_sub(started.elapsed()),
            Some(_) => GARMIN_FILE_WAIT,
        };
        match sync.events.recv_timeout(wait) {
            Ok(SyncEvent::File(SyncFile::List, path)) => {
                let Some(list) = crate::garmin::read_note::<SyncList>(&path) else {
                    return error(SyncError::ServiceChanged);
                };
                total = Some(list.count);
                let _ = on_progress.send(SyncProgress {
                    version: VERSION,
                    done: 0,
                    total: list.count,
                });
            }
            Ok(SyncEvent::File(SyncFile::Archive, path)) => {
                archives += 1;
                let bytes = std::fs::File::open(&path).ok().and_then(|file| {
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(
                        &mut std::io::Read::take(file, MAX_ARCHIVE_BYTES + 1),
                        &mut bytes,
                    )
                    .ok()
                    .filter(|_| bytes.len() as u64 <= MAX_ARCHIVE_BYTES)
                    .map(|_| bytes)
                });
                let _ = std::fs::remove_file(&path);
                match bytes.map(|bytes| effortline_core::fit_archive::fit_files_in_zip(&bytes)) {
                    Some(Ok(files)) if !files.is_empty() => {
                        for file in files {
                            importer.import(&file);
                        }
                    }
                    _ => importer.failed += 1,
                }
                let _ = on_progress.send(SyncProgress {
                    version: VERSION,
                    done: archives,
                    total: total.unwrap_or(archives).max(archives),
                });
            }
            Ok(SyncEvent::File(SyncFile::Done, path)) => {
                let Some(done) = crate::garmin::read_note::<SyncReport>(&path) else {
                    return error(SyncError::ServiceChanged);
                };
                match done.status {
                    SyncStatus::Done => {
                        importer.failed += done.failed;
                        report = Some(done);
                    }
                    SyncStatus::NoToken | SyncStatus::ListFailed | SyncStatus::Failed => {
                        return error(SyncError::ServiceChanged)
                    }
                }
            }
            // Garmin is asking for something the saved login cannot answer, such as a code.
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if total.is_none() && !shown => {
                sync.show();
                shown = true;
            }
            Err(_) if total.is_none() => return error(SyncError::SignInUnfinished),
            Ok(SyncEvent::Closed) => return error(SyncError::SignInUnfinished),
            Err(_) => return error(SyncError::Unreachable),
        }
    }
    drop(sync);
    // A later sync starts from today only when every file came through.
    if importer.failed == 0 {
        state.garmin = Some(day_number(today));
        store_state(app, &state);
    }
    importer.done(Service::Garmin)
}

fn sync_coros(
    app: &tauri::AppHandle,
    login: &crate::secure_storage::Login,
    on_progress: &Channel<SyncProgress>,
) -> SyncResponse {
    let session = match crate::coros::sign_in(login) {
        Ok(session) => session,
        Err(crate::coros::CorosError::Rejected) => return error(SyncError::LoginRejected),
        Err(_) => return error(SyncError::Unreachable),
    };
    let today = chrono::Local::now().date_naive();
    let mut state = load_state(app);
    let items = match session.activities_since(start_day(state.coros, today)) {
        Ok(items) => items,
        Err(_) => return error(SyncError::Unreachable),
    };
    let Some(mut importer) = Importer::new(app) else {
        return error(SyncError::LibraryUnavailable);
    };
    let total = items.len();
    for (done, item) in items.iter().enumerate() {
        match session.download_fit(item) {
            Ok(bytes) => importer.import(&bytes),
            Err(_) => importer.failed += 1,
        }
        let _ = on_progress.send(SyncProgress {
            version: VERSION,
            done: done + 1,
            total,
        });
    }
    // A later sync starts from today only when every file came through.
    if importer.failed == 0 {
        state.coros = Some(day_number(today));
        store_state(app, &state);
    }
    importer.done(Service::Coros)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sync_starts_a_day_before_the_last_one_but_never_before_the_first_window() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 16).unwrap();
        assert_eq!(start_day(None, today), 20260520, "180 days back");
        assert_eq!(start_day(Some(20261110), today), 20261109);
        assert_eq!(start_day(Some(20250101), today), 20260520);
        assert_eq!(
            start_day(Some(99999999), today),
            20260520,
            "a bad day reads as none"
        );
    }

    #[test]
    fn garmin_reads_the_first_day_as_an_iso_date() {
        assert_eq!(iso_day(20260520), "2026-05-20");
        assert_eq!(iso_day(20261109), "2026-11-09");
    }

    #[test]
    fn requests_are_closed_and_the_state_file_holds_days_only() {
        assert!(serde_json::from_str::<SyncRequest>(r#"{"version":1,"service":"coros"}"#).is_ok());
        assert!(
            serde_json::from_str::<SyncRequest>(r#"{"version":1,"service":"coros","days":9}"#)
                .is_err()
        );
        let state = SyncState {
            coros: Some(20261116),
            garmin: None,
        };
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            r#"{"coros":20261116,"garmin":null}"#
        );
    }
}
