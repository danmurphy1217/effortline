//! Importing a whole Garmin Connect or COROS export (D14): the zip archive the provider sends, or
//! the folder it unzips to. Core walks it and hands over each FIT file; each one is saved like a
//! synced file, holding the library only while it saves so the chat can read meanwhile. An export
//! can hold thousands of files, so progress and the result are counts, and the athlete can stop it
//! with `cancel_fit_import`.

use crate::batch_import::{start_batch, BatchCancellation, BatchCommandError};
use crate::diagnostics::{Diagnostics, Event};
use crate::library_save::{save_bytes_in_session, LibraryState};
use crate::library_secret::KeychainSecret;
use effortline_core::bulk_export::{for_each_fit_file, ExportError};
use effortline_core::library::ImportStatus;
use serde::{Deserialize, Serialize};
use std::ops::ControlFlow;
use std::sync::atomic::Ordering;
use tauri::{ipc::Channel, Manager};
use tauri_plugin_dialog::DialogExt;

/// The command, progress, and response version.
const VERSION: u8 = 1;

/// What the athlete chooses: the export's zip archive, or the folder it unzipped to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExportSource {
    Zip,
    Folder,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportRequest {
    version: u8,
    source: ExportSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExportImportError {
    InvalidRequest,
    Locked,
    LibraryBusy,
    LibraryLocationUnavailable,
    RandomnessUnavailable,
    /// The chosen file or folder could not be read.
    Unreadable,
    /// The chosen file is not a zip archive.
    NotAnArchive,
    /// The export holds more FIT files than one import may take.
    TooManyFiles,
}

impl From<BatchCommandError> for ExportImportError {
    fn from(error: BatchCommandError) -> Self {
        match error {
            BatchCommandError::RandomnessUnavailable => Self::RandomnessUnavailable,
            _ => Self::LibraryBusy,
        }
    }
}

impl From<ExportError> for ExportImportError {
    fn from(error: ExportError) -> Self {
        match error {
            ExportError::Unreadable => Self::Unreadable,
            ExportError::NotAnArchive => Self::NotAnArchive,
            ExportError::TooManyFiles => Self::TooManyFiles,
        }
    }
}

/// Counts so far. `found` grows as the walk goes, since an export's size is not known up front.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(super) struct ExportCounts {
    found: usize,
    saved: usize,
    already_present: usize,
    failed: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum ExportProgress {
    Started {
        version: u8,
        batch_id: String,
    },
    Counted {
        version: u8,
        batch_id: String,
        counts: ExportCounts,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum ExportResponse {
    PickerCancelled {
        version: u8,
    },
    Error {
        version: u8,
        code: ExportImportError,
    },
    Completed {
        version: u8,
        cancelled: bool,
        counts: ExportCounts,
        /// FIT files or inner archives that could not be read at all.
        unreadable: usize,
    },
}

fn error(code: ExportImportError) -> ExportResponse {
    ExportResponse::Error {
        version: VERSION,
        code,
    }
}

#[tauri::command]
pub(super) async fn import_export(
    app: tauri::AppHandle,
    request: ExportRequest,
    on_progress: Channel<ExportProgress>,
) -> ExportResponse {
    if request.version != VERSION {
        return error(ExportImportError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(ExportImportError::Locked);
    }
    let (operation, started) = app.state::<Diagnostics>().begin(Event::ExportImportStarted);
    let worker_app = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        import_chosen(&worker_app, request.source, &on_progress)
    })
    .await
    .unwrap_or(error(ExportImportError::Unreadable));
    let (counts, unreadable, cancelled, failure) = match &result {
        ExportResponse::Completed {
            counts,
            unreadable,
            cancelled,
            ..
        } => (*counts, *unreadable, *cancelled, None),
        ExportResponse::Error { code, .. } => (ExportCounts::default(), 0, false, Some(*code)),
        ExportResponse::PickerCancelled { .. } => (ExportCounts::default(), 0, true, None),
    };
    app.state::<Diagnostics>().record(
        operation,
        Event::ExportImportFinished {
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            found: counts.found,
            saved: counts.saved,
            already_present: counts.already_present,
            failed: counts.failed,
            unreadable,
            cancelled,
            error: failure,
        },
    );
    result
}

fn import_chosen(
    app: &tauri::AppHandle,
    source: ExportSource,
    on_progress: &Channel<ExportProgress>,
) -> ExportResponse {
    let cancel_state = app.state::<BatchCancellation>();
    let batch = match start_batch(&cancel_state) {
        Ok(batch) => batch,
        Err(code) => return error(code.into()),
    };
    let dialog = app.dialog().file();
    let chosen = match source {
        ExportSource::Zip => dialog
            .add_filter("Zip archive", &["zip"])
            .blocking_pick_file(),
        ExportSource::Folder => dialog.blocking_pick_folder(),
    };
    let Some(path) = chosen.and_then(|chosen| chosen.into_path().ok()) else {
        return ExportResponse::PickerCancelled { version: VERSION };
    };
    let Ok(directory) = app
        .path()
        .app_local_data_dir()
        .map(|path| path.join("library"))
    else {
        return error(ExportImportError::LibraryLocationUnavailable);
    };
    let provider = KeychainSecret::library(&directory);
    let library_state = app.state::<LibraryState>();
    let _ = on_progress.send(ExportProgress::Started {
        version: VERSION,
        batch_id: batch.id.clone(),
    });
    let mut counts = ExportCounts::default();
    let walked = for_each_fit_file(&path, &mut |bytes| {
        if batch.cancelled.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        counts.found += 1;
        let saved = library_state.0.lock().ok().and_then(|mut library| {
            save_bytes_in_session(&mut library, &bytes, &directory, &provider, &mut |_| {}).ok()
        });
        match saved.map(|result| result.status) {
            Some(ImportStatus::Saved) => counts.saved += 1,
            Some(ImportStatus::AlreadyPresent) => counts.already_present += 1,
            None => counts.failed += 1,
        }
        let _ = on_progress.send(ExportProgress::Counted {
            version: VERSION,
            batch_id: batch.id.clone(),
            counts,
        });
        ControlFlow::Continue(())
    });
    match walked {
        Ok(walk) => ExportResponse::Completed {
            version: VERSION,
            cancelled: walk.stopped,
            counts,
            unreadable: walk.unreadable,
        },
        Err(code) => error(code.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_closed_and_name_a_known_source() {
        for source in ["zip", "folder"] {
            let request = format!(r#"{{"version":1,"source":"{source}"}}"#);
            assert!(serde_json::from_str::<ExportRequest>(&request).is_ok());
        }
        assert!(
            serde_json::from_str::<ExportRequest>(r#"{"version":1,"source":"drive"}"#).is_err()
        );
        assert!(serde_json::from_str::<ExportRequest>(r#"{"version":1}"#).is_err());
    }

    #[test]
    fn a_completed_import_reports_counts_only() {
        let response = ExportResponse::Completed {
            version: VERSION,
            cancelled: false,
            counts: ExportCounts {
                found: 3,
                saved: 2,
                already_present: 1,
                failed: 0,
            },
            unreadable: 1,
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({
                "status": "completed",
                "version": 1,
                "cancelled": false,
                "counts": {"found": 3, "saved": 2, "already_present": 1, "failed": 0},
                "unreadable": 1
            })
        );
    }
}
