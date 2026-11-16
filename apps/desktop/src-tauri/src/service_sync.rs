//! Sync activities from a connected service into the library (D14). Each new activity's original
//! FIT file goes through the same import as "Add FIT files", so a file already saved is skipped.
//! The first sync reads the last `FIRST_SYNC_DAYS`; later syncs start a day before the last one.

use crate::library_save::{save_bytes_in_session, LibraryState};
use crate::library_secret::KeychainSecret;
use crate::secure_storage::{load_login, Service};
use effortline_core::library::ImportStatus;
use serde::{Deserialize, Serialize};
use tauri::{ipc::Channel, Manager};

const VERSION: u8 = 1;
const SYNC_FILE: &str = "service-sync.json";
const FIRST_SYNC_DAYS: u64 = 180;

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
    /// Garmin Connect downloads arrive in the next slice; sign-in works today.
    NotYetAvailable,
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
    let service = request.service;
    if service == Service::Garmin {
        return error(SyncError::NotYetAvailable);
    }
    let login = match load_login(service) {
        Ok(Some(login)) => login,
        Ok(None) => return error(SyncError::NoLogin),
        Err(()) => return error(SyncError::Locked),
    };
    tauri::async_runtime::spawn_blocking(move || sync_coros(&app, &login, &on_progress))
        .await
        .unwrap_or(error(SyncError::Unreachable))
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
    let Ok(directory) = app
        .path()
        .app_local_data_dir()
        .map(|path| path.join("library"))
    else {
        return error(SyncError::LibraryUnavailable);
    };
    let provider = KeychainSecret {
        directory: &directory,
        service: "com.danmurphy.effortline.library.v1",
        account: "primary",
    };
    let library_state = app.state::<LibraryState>();
    let total = items.len();
    let (mut imported, mut already_present, mut failed) = (0, 0, 0);
    for (done, item) in items.iter().enumerate() {
        // The library is held only while one file saves, so the chat can read it meanwhile.
        let saved = session.download_fit(item).ok().and_then(|bytes| {
            let mut library = library_state.0.lock().ok()?;
            save_bytes_in_session(&mut library, &bytes, &directory, &provider, &mut |_| {}).ok()
        });
        match saved.map(|result| result.status) {
            Some(ImportStatus::Saved) => imported += 1,
            Some(ImportStatus::AlreadyPresent) => already_present += 1,
            None => failed += 1,
        }
        let _ = on_progress.send(SyncProgress {
            version: VERSION,
            done: done + 1,
            total,
        });
    }
    // A later sync starts from today only when every file came through.
    if failed == 0 {
        state.coros = Some(day_number(today));
        store_state(app, &state);
    }
    SyncResponse::Done {
        version: VERSION,
        service: Service::Coros,
        imported,
        already_present,
        failed,
    }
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
