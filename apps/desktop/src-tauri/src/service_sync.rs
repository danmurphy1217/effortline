//! Sync activities from a connected service into the library (D14). Each new activity's original
//! FIT file goes through the same import as "Add FIT files", so a file already saved is skipped.
//! The first sync reads the last `FIRST_SYNC_DAYS`; later syncs start a day before the last one.
//! COROS is read from Rust; Garmin Connect from its own window (`garmin.rs`). Each service syncs
//! on launch, with Sync now, and every hour while the app is open. Each result and its time are
//! kept with the sync dates, and the window hears of each one, so a failure stays in view.

use crate::garmin::{SyncEvent, SyncFile, SyncList, SyncReport, SyncStatus};
use crate::library_save::{save_bytes_in_session, LibraryState};
use crate::library_secret::KeychainSecret;
use crate::secure_storage::{load_login, Service};
use effortline_core::library::ImportStatus;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::{ipc::Channel, Emitter, Manager};

const VERSION: u8 = 1;
const SYNC_FILE: &str = "service-sync.json";
const FIRST_SYNC_DAYS: u64 = 180;
/// The longest a Garmin sync waits for the athlete to finish signing in, such as with a code.
const GARMIN_SIGN_IN_WAIT: std::time::Duration = std::time::Duration::from_secs(300);
/// The longest a Garmin sync waits for its next file once the list has arrived.
const GARMIN_FILE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);
/// A Garmin original archive larger than this is not an activity.
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// How often each connected service syncs while the app is open, such as in the background.
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// The window event that carries a service's sync status.
const STATUS_EVENT: &str = "sync-status";

/// One sync at a time, whether the athlete, the launch, or the hourly timer starts it.
static SYNC_LOCK: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncRequest {
    version: u8,
    service: Service,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        /// Files that are not readable activities; a later sync would read them the same way.
        unreadable: usize,
        /// Files that did not arrive or could not be saved; the next sync tries them again.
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

/// The last day each service synced through, as YYYYMMDD, and how its last sync went. It holds no
/// secret and no activity data.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncState {
    #[serde(default)]
    coros: Option<u32>,
    #[serde(default)]
    garmin: Option<u32>,
    #[serde(default)]
    coros_status: Option<ServiceSyncStatus>,
    #[serde(default)]
    garmin_status: Option<ServiceSyncStatus>,
}

impl SyncState {
    fn status_mut(&mut self, service: Service) -> &mut Option<ServiceSyncStatus> {
        match service {
            Service::Coros => &mut self.coros_status,
            Service::Garmin => &mut self.garmin_status,
        }
    }

    /// Each service whose last sync needs the athlete, with when it last synced fully, among
    /// those `connected` accepts. A service that never synced fully is left out.
    fn out_of_date(&self, connected: impl Fn(Service) -> bool) -> Vec<(Service, i64)> {
        Service::ALL
            .into_iter()
            .filter_map(|service| {
                let status = match service {
                    Service::Coros => self.coros_status.as_ref(),
                    Service::Garmin => self.garmin_status.as_ref(),
                }?;
                let last_success_at = status.last_success_at?;
                (status.outcome.needs_attention() && connected(service))
                    .then_some((service, last_success_at))
            })
            .collect()
    }
}

/// How a service's last sync went, and when it last synced fully.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServiceSyncStatus {
    /// Unix milliseconds.
    attempted_at: i64,
    last_success_at: Option<i64>,
    outcome: SyncOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum SyncOutcome {
    Done {
        imported: usize,
        already_present: usize,
        unreadable: usize,
        failed: usize,
    },
    Error {
        code: SyncError,
    },
}

impl SyncOutcome {
    /// Whether the athlete should know: files did not come through, or the sync failed for a
    /// reason other than a locked app or a missing login. The window's banner uses the same rule.
    fn needs_attention(&self) -> bool {
        match self {
            Self::Done { failed, .. } => *failed > 0,
            Self::Error { code } => !matches!(code, SyncError::Locked | SyncError::NoLogin),
        }
    }
}

/// A service's status for the window: on each change, and when the window asks.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ServiceStatusView {
    service: Service,
    syncing: bool,
    status: Option<ServiceSyncStatus>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusRequest {
    version: u8,
}

#[derive(Debug, Serialize)]
pub(super) struct StatusResponse {
    version: u8,
    services: Vec<ServiceStatusView>,
}

/// Each service's last sync, for the window as it opens.
#[tauri::command]
pub(super) fn sync_status(app: tauri::AppHandle, request: StatusRequest) -> StatusResponse {
    let state = load_state(&app);
    let syncing = SYNCING.lock().map(|running| *running).unwrap_or(None);
    let _ = request.version;
    StatusResponse {
        version: VERSION,
        services: Service::ALL
            .iter()
            .map(|&service| ServiceStatusView {
                service,
                syncing: syncing == Some(service),
                status: match service {
                    Service::Coros => state.coros_status.clone(),
                    Service::Garmin => state.garmin_status.clone(),
                },
            })
            .collect(),
    }
}

/// The service syncing now, if any.
static SYNCING: Mutex<Option<Service>> = Mutex::new(None);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn tell_window(app: &tauri::AppHandle, service: Service, syncing: bool) {
    let status = load_state(app).status_mut(service).clone();
    let _ = app.emit(
        STATUS_EVENT,
        ServiceStatusView {
            service,
            syncing,
            status,
        },
    );
}

/// Keep how a sync went.
fn record(app: &tauri::AppHandle, service: Service, response: &SyncResponse) {
    let mut state = load_state(app);
    let previous = state.status_mut(service).take();
    *state.status_mut(service) = Some(next_status(previous, response, now_ms()));
    store_state(app, &state);
}

/// A service's status after a sync. The time of the last full sync moves only when nothing is
/// left to retry.
fn next_status(
    previous: Option<ServiceSyncStatus>,
    response: &SyncResponse,
    now: i64,
) -> ServiceSyncStatus {
    let mut last_success_at = previous.and_then(|status| status.last_success_at);
    let outcome = match *response {
        SyncResponse::Done {
            imported,
            already_present,
            unreadable,
            failed,
            ..
        } => {
            if failed == 0 {
                last_success_at = Some(now);
            }
            SyncOutcome::Done {
                imported,
                already_present,
                unreadable,
                failed,
            }
        }
        SyncResponse::Error { code, .. } => SyncOutcome::Error { code },
    };
    ServiceSyncStatus {
        attempted_at: now,
        last_success_at,
        outcome,
    }
}

/// A service's last sync in one line for a support email: what happened and when, never the
/// login or any activity.
pub(crate) fn support_line(app: &tauri::AppHandle, service: Service) -> String {
    let name = service.name();
    if !matches!(load_login(service), Ok(Some(_))) {
        return format!("{name}: not connected");
    }
    let mut state = load_state(app);
    let Some(status) = state.status_mut(service).take() else {
        return format!("{name}: connected, not synced yet");
    };
    let outcome = match status.outcome {
        SyncOutcome::Done {
            imported,
            already_present,
            unreadable,
            failed,
        } => format!(
            "done ({imported} added, {already_present} already saved, {unreadable} unreadable, {failed} did not come through)"
        ),
        SyncOutcome::Error { code } => format!(
            "failed ({})",
            serde_json::to_value(code)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default()
        ),
    };
    let local = |unix_ms: i64| {
        chrono::DateTime::from_timestamp_millis(unix_ms)
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default()
    };
    let last_full = status.last_success_at.map_or("never".into(), local);
    format!(
        "{name}: last sync {outcome} at {}; last full sync {last_full}",
        local(status.attempted_at)
    )
}

/// Each connected service whose last sync needs the athlete, with when it last synced fully, so
/// the chat can say that newer activities may be missing. It reads a login only for such a
/// service, so a turn after a good sync reads nothing from the Keychain.
pub(crate) fn out_of_date(app: &tauri::AppHandle) -> Vec<(Service, i64)> {
    load_state(app).out_of_date(|service| matches!(load_login(service), Ok(Some(_))))
}

/// Forget every sync date and result, for Delete everything: a service connected again syncs
/// its whole first window.
pub(crate) fn forget_sync_state(app: &tauri::AppHandle) -> Result<(), ()> {
    match state_path(app).map(std::fs::remove_file) {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(()),
    }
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
    tauri::async_runtime::spawn_blocking(move || {
        run_sync(&app, request.service, true, &|progress| {
            let _ = on_progress.send(progress);
        })
    })
    .await
    .unwrap_or(error(SyncError::Unreachable))
}

/// Sync one service and keep how it went. With `interactive`, Garmin Connect shows its window
/// when it needs the athlete, such as for a code; an hourly sync stops there instead.
fn run_sync(
    app: &tauri::AppHandle,
    service: Service,
    interactive: bool,
    on_progress: &dyn Fn(SyncProgress),
) -> SyncResponse {
    if !crate::app_lock::is_unlocked() {
        return error(SyncError::Locked);
    }
    // While Delete everything runs, no sync starts, so none can save into a new library.
    let Some(_ticket) = crate::delete_everything::begin_sync() else {
        return error(SyncError::LibraryUnavailable);
    };
    let login = match load_login(service) {
        Ok(Some(login)) => login,
        Ok(None) => return error(SyncError::NoLogin),
        Err(()) => return error(SyncError::Locked),
    };
    let Ok(_one_at_a_time) = SYNC_LOCK.lock() else {
        return error(SyncError::LibraryUnavailable);
    };
    if let Ok(mut syncing) = SYNCING.lock() {
        *syncing = Some(service);
    }
    tell_window(app, service, true);
    let response = match service {
        Service::Coros => sync_coros(app, &login, on_progress),
        Service::Garmin => sync_garmin(app, &login, interactive, on_progress),
    };
    record(app, service, &response);
    if let Ok(mut syncing) = SYNCING.lock() {
        *syncing = None;
    }
    tell_window(app, service, false);
    response
}

/// Sync each connected service every `SYNC_EVERY` while the app is open. The launch sync comes
/// from the window, so the first of these runs an hour after launch.
pub(super) fn start_hourly_sync(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(SYNC_EVERY);
        if !crate::app_lock::is_unlocked() {
            continue;
        }
        for service in Service::ALL {
            if matches!(load_login(service), Ok(Some(_))) {
                let _ = run_sync(&app, service, false, &|_| {});
            }
        }
    });
}

/// Where synced files are imported, and the counts so far.
struct Importer<'a> {
    app: &'a tauri::AppHandle,
    directory: std::path::PathBuf,
    imported: usize,
    already_present: usize,
    unreadable: usize,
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
            unreadable: 0,
            failed: 0,
        })
    }

    /// Import one FIT file. The library is held only while it saves, so the chat can read it
    /// meanwhile.
    fn import(&mut self, bytes: &[u8]) {
        let provider = KeychainSecret::library(&self.directory);
        let library_state = self.app.state::<LibraryState>();
        let saved = library_state.0.lock().ok().map(|mut library| {
            save_bytes_in_session(&mut library, bytes, &self.directory, &provider, &mut |_| {})
        });
        match saved {
            Some(Ok(result)) if result.status == ImportStatus::Saved => self.imported += 1,
            Some(Ok(_)) => self.already_present += 1,
            // A file that is not a readable activity would fail the same way next time, so it
            // does not hold back the sync dates.
            Some(Err(code)) if code.is_unreadable_file() => self.unreadable += 1,
            _ => self.failed += 1,
        }
    }

    fn done(self, service: Service) -> SyncResponse {
        SyncResponse::Done {
            version: VERSION,
            service,
            imported: self.imported,
            already_present: self.already_present,
            unreadable: self.unreadable,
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
    interactive: bool,
    on_progress: &dyn Fn(SyncProgress),
) -> SyncResponse {
    let today = chrono::Local::now().date_naive();
    let mut state = load_state(app);
    let (Some(mut importer), Some(directory)) =
        (Importer::new(app), crate::garmin::sync_directory(app))
    else {
        return error(SyncError::LibraryUnavailable);
    };
    let start = iso_day(start_day(state.garmin, today));
    let Ok(sync) = crate::garmin::start_sync(app, login, &start, directory) else {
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
                on_progress(SyncProgress {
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
                on_progress(SyncProgress {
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
                if !interactive {
                    return error(SyncError::SignInUnfinished);
                }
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
    on_progress: &dyn Fn(SyncProgress),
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
        on_progress(SyncProgress {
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
    fn requests_are_closed_and_the_state_file_holds_days_and_results_only() {
        assert!(serde_json::from_str::<SyncRequest>(r#"{"version":1,"service":"coros"}"#).is_ok());
        assert!(
            serde_json::from_str::<SyncRequest>(r#"{"version":1,"service":"coros","days":9}"#)
                .is_err()
        );
        let older: SyncState = serde_json::from_str(r#"{"coros":20261116,"garmin":null}"#)
            .expect("a file from before results were kept still reads");
        assert_eq!(older.coros, Some(20261116));
        let state = SyncState {
            coros: Some(20261116),
            coros_status: Some(next_status(None, &error(SyncError::Unreachable), 5)),
            ..SyncState::default()
        };
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            r#"{"coros":20261116,"garmin":null,"coros_status":{"attempted_at":5,"last_success_at":null,"outcome":{"status":"error","code":"unreachable"}},"garmin_status":null}"#
        );
    }

    #[test]
    fn a_connected_service_is_out_of_date_only_after_a_sync_that_needs_the_athlete() {
        let status = |last_success_at, outcome| {
            Some(ServiceSyncStatus {
                attempted_at: 50,
                last_success_at,
                outcome,
            })
        };
        let failed = |code| SyncOutcome::Error { code };
        let done = |failed| SyncOutcome::Done {
            imported: 0,
            already_present: 0,
            unreadable: 0,
            failed,
        };
        let state = |garmin_status, coros_status| SyncState {
            garmin_status,
            coros_status,
            ..SyncState::default()
        };
        let all = |_| true;

        let unreachable = state(status(Some(10), failed(SyncError::Unreachable)), None);
        assert_eq!(unreachable.out_of_date(all), [(Service::Garmin, 10)]);
        assert_eq!(
            unreachable.out_of_date(|service| service != Service::Garmin),
            [],
            "a service whose login was removed is left out"
        );
        let partial = state(None, status(Some(10), done(2)));
        assert_eq!(partial.out_of_date(all), [(Service::Coros, 10)]);
        for quiet in [
            state(status(Some(10), done(0)), None),
            state(status(Some(10), failed(SyncError::Locked)), None),
            state(status(Some(10), failed(SyncError::NoLogin)), None),
            state(status(None, failed(SyncError::Unreachable)), None),
        ] {
            assert_eq!(quiet.out_of_date(all), []);
        }
    }

    #[test]
    fn the_last_full_sync_moves_only_when_nothing_is_left_to_retry() {
        let done = |unreadable, failed| SyncResponse::Done {
            version: VERSION,
            service: Service::Coros,
            imported: 1,
            already_present: 0,
            unreadable,
            failed,
        };
        let full = next_status(None, &done(1, 0), 10);
        assert_eq!(
            full.last_success_at,
            Some(10),
            "an unreadable file is not retried"
        );
        let partial = next_status(Some(full.clone()), &done(0, 2), 20);
        assert_eq!(
            (partial.attempted_at, partial.last_success_at),
            (20, Some(10))
        );
        let failed = next_status(Some(partial), &error(SyncError::Unreachable), 30);
        assert_eq!(failed.last_success_at, Some(10));
        assert_eq!(
            failed.outcome,
            SyncOutcome::Error {
                code: SyncError::Unreachable
            }
        );
    }
}
