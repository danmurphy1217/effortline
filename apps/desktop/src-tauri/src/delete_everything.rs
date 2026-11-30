//! Delete everything (D14): the library, with every saved activity, its original files, and the
//! chat; the library's Keychain key; the Garmin and COROS logins and the Garmin web session, so the
//! launch sync cannot bring the activities back; the sync dates and results; and the API keys and
//! the model choice. The model
//! file on this Mac stays, since it holds nothing about the athlete. There is no backup yet, so the
//! app asks first.

use crate::batch_import::BatchCancellation;
use crate::investigation::TrainingChatState;
use crate::library_save::LibraryState;
use crate::secure_storage::{remove_login, Service};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tauri::Manager;

/// The command and response version.
const VERSION: u8 = 1;

/// Set while a deletion runs, so no sync starts and saves into a new library meanwhile.
static DELETING: AtomicBool = AtomicBool::new(false);
/// Syncs that are running. A deletion starts only when there are none.
static SYNCS: AtomicUsize = AtomicUsize::new(0);

/// A running sync; it ends when dropped.
pub(crate) struct SyncTicket(());

impl Drop for SyncTicket {
    fn drop(&mut self) {
        SYNCS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Start a sync, or `None` while a deletion runs. A sync counts itself before it checks, and a
/// deletion marks itself before it counts, so one of them always sees the other.
pub(crate) fn begin_sync() -> Option<SyncTicket> {
    SYNCS.fetch_add(1, Ordering::SeqCst);
    let ticket = SyncTicket(());
    (!DELETING.load(Ordering::SeqCst)).then_some(ticket)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteRequest {
    version: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeleteError {
    InvalidRequest,
    Locked,
    /// A sync or a file import is running; the athlete can try again when it ends.
    Busy,
    /// Some library files are left. Its key is kept, so what is left still opens.
    LibraryNotDeleted,
    /// The library is gone, but a login, an API key, or the model choice could not be removed.
    SecretsNotDeleted,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum DeleteResponse {
    Deleted { version: u8 },
    Error { version: u8, code: DeleteError },
}

fn error(code: DeleteError) -> DeleteResponse {
    DeleteResponse::Error {
        version: VERSION,
        code,
    }
}

#[tauri::command]
pub(super) async fn delete_everything(
    app: tauri::AppHandle,
    request: DeleteRequest,
) -> DeleteResponse {
    if request.version != VERSION {
        return error(DeleteError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(DeleteError::Locked);
    }
    tauri::async_runtime::spawn_blocking(move || {
        if DELETING.swap(true, Ordering::SeqCst) {
            return error(DeleteError::Busy);
        }
        let result = delete_all(&app);
        DELETING.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => DeleteResponse::Deleted { version: VERSION },
            Err(code) => error(code),
        }
    })
    .await
    .unwrap_or(error(DeleteError::LibraryNotDeleted))
}

fn delete_all(app: &tauri::AppHandle) -> Result<(), DeleteError> {
    if SYNCS.load(Ordering::SeqCst) > 0 || app.state::<BatchCancellation>().is_active() {
        return Err(DeleteError::Busy);
    }
    // Logins first: with them gone, no launch sync can start and bring the activities back.
    let logins_removed = Service::ALL
        .iter()
        .map(|service| remove_login(*service))
        .fold(true, |all, removed| all & removed.is_ok());
    crate::garmin::forget_session(app);
    // Files outside the library: Garmin downloads a crash left behind, and the diagnostic logs.
    let logs_removed = app.path().app_log_dir().map_or(Ok(()), |directory| {
        crate::diagnostics::remove_logs(&directory)
    });
    if crate::garmin::remove_sync_files(app).is_err() || logs_removed.is_err() {
        return Err(DeleteError::LibraryNotDeleted);
    }
    let directory = app
        .path()
        .app_local_data_dir()
        .map_err(|_| DeleteError::LibraryNotDeleted)?
        .join("library");
    // The chat is held throughout, so no turn or compaction saves into a new library meanwhile.
    let library_state = app.state::<LibraryState>();
    app.state::<TrainingChatState>()
        .forget_after(|| {
            let mut library = library_state
                .0
                .lock()
                .map_err(|_| DeleteError::LibraryNotDeleted)?;
            // Close the database before its files go.
            *library = None;
            remove_library_files(&directory)?;
            crate::library_secret::remove_library_secret()
                .map_err(|_| DeleteError::SecretsNotDeleted)
        })
        .unwrap_or(Err(DeleteError::LibraryNotDeleted))?;
    let settings_removed = crate::remote_settings::forget_all(app).is_ok()
        && crate::service_sync::forget_sync_state(app).is_ok();
    if logins_removed && settings_removed {
        Ok(())
    } else {
        Err(DeleteError::SecretsNotDeleted)
    }
}

/// Remove the library directory and everything in it; a library that was never made is no error.
fn remove_library_files(directory: &Path) -> Result<(), DeleteError> {
    match std::fs::remove_dir_all(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(DeleteError::LibraryNotDeleted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_files_go_and_a_missing_library_is_not_an_error() {
        let parent = tempfile::tempdir().unwrap();
        let library = parent.path().join("library");
        std::fs::create_dir_all(library.join("objects").join("ab")).unwrap();
        std::fs::write(library.join("library.sqlite3"), b"synthetic").unwrap();
        std::fs::write(library.join("objects").join("ab").join("cd"), b"synthetic").unwrap();
        assert_eq!(remove_library_files(&library), Ok(()));
        assert!(!library.exists());
        assert_eq!(remove_library_files(&library), Ok(()), "already gone");
    }

    #[test]
    fn no_sync_starts_while_a_deletion_runs_and_a_deletion_sees_a_running_sync() {
        let ticket = begin_sync().expect("no deletion is running");
        assert!(
            SYNCS.load(Ordering::SeqCst) >= 1,
            "a deletion sees the sync"
        );
        drop(ticket);
        DELETING.store(true, Ordering::SeqCst);
        assert!(begin_sync().is_none(), "no sync starts during a deletion");
        DELETING.store(false, Ordering::SeqCst);
        assert!(begin_sync().is_some());
    }

    #[test]
    fn requests_are_closed() {
        assert!(serde_json::from_str::<DeleteRequest>(r#"{"version":1}"#).is_ok());
        assert!(serde_json::from_str::<DeleteRequest>(r#"{"version":1,"keep":"x"}"#).is_err());
    }
}
