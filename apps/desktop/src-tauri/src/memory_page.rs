//! The Memory page's commands (D17): read the athlete's memory, save their edit, or clear it. A
//! write names the revision it read, so it never overwrites a change it did not see; on a
//! conflict the page gets the newer memory and the athlete decides again.

use crate::chat_memory::with_library;
use effortline_core::athlete_memory::MemoryError;
use effortline_core::library::{AthleteMemory, MemoryAuthor, MemoryWrite};
use serde::{Deserialize, Serialize};

/// The command and response version.
const VERSION: u8 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemoryRequest {
    version: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveMemoryRequest {
    version: u8,
    text: String,
    /// The revision the page showed.
    revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClearMemoryRequest {
    version: u8,
    /// The revision the page showed.
    revision: i64,
}

/// Memory as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct MemoryView {
    text: String,
    revision: i64,
    updated_at_unix_ms: Option<i64>,
    updated_by: Option<Author>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Author {
    Athlete,
    Update,
}

impl From<AthleteMemory> for MemoryView {
    fn from(memory: AthleteMemory) -> Self {
        Self {
            text: memory.text,
            revision: memory.revision,
            updated_at_unix_ms: memory.updated_at_unix_ms,
            updated_by: memory.updated_by.map(|author| match author {
                MemoryAuthor::Athlete => Author::Athlete,
                MemoryAuthor::Update => Author::Update,
            }),
        }
    }
}

impl MemoryView {
    /// Memory before the library exists: empty, at revision 0.
    fn empty() -> Self {
        Self {
            text: String::new(),
            revision: 0,
            updated_at_unix_ms: None,
            updated_by: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RefusedText {
    TooLong,
    InvalidText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MemoryPageError {
    InvalidRequest,
    Locked,
    LibraryUnavailable,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum MemoryResponse {
    /// Memory as it is now, after a read or a write. `automatic_updates` is true when a remote
    /// model keeps memory up to date; with the local model, memory changes only by hand.
    Memory {
        version: u8,
        memory: MemoryView,
        automatic_updates: bool,
    },
    /// Memory changed after the page read it. This is the newer memory.
    Conflict {
        version: u8,
        memory: MemoryView,
        automatic_updates: bool,
    },
    /// The text was not saved.
    Refused {
        version: u8,
        code: RefusedText,
    },
    Error {
        version: u8,
        code: MemoryPageError,
    },
}

fn error(code: MemoryPageError) -> MemoryResponse {
    MemoryResponse::Error {
        version: VERSION,
        code,
    }
}

/// Check the request version and the app lock.
fn allowed(version: u8) -> Result<(), MemoryResponse> {
    if version != VERSION {
        return Err(error(MemoryPageError::InvalidRequest));
    }
    if !crate::app_lock::is_unlocked() {
        return Err(error(MemoryPageError::Locked));
    }
    Ok(())
}

#[tauri::command]
pub(super) async fn athlete_memory(
    app: tauri::AppHandle,
    request: MemoryRequest,
) -> MemoryResponse {
    if let Err(response) = allowed(request.version) {
        return response;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let updates = crate::remote_settings::remote_model_selected(&app);
        match with_library(&app, false, |library| library.athlete_memory()) {
            Ok(Some(memory)) => shown(memory.into(), updates),
            Ok(None) => shown(MemoryView::empty(), updates),
            Err(()) => error(MemoryPageError::LibraryUnavailable),
        }
    })
    .await
    .unwrap_or(error(MemoryPageError::LibraryUnavailable))
}

#[tauri::command]
pub(super) async fn save_athlete_memory(
    app: tauri::AppHandle,
    request: SaveMemoryRequest,
) -> MemoryResponse {
    if let Err(response) = allowed(request.version) {
        return response;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let updates = crate::remote_settings::remote_model_selected(&app);
        written(
            with_library(&app, true, |library| {
                let write = library.save_athlete_memory(&request.text, request.revision)?;
                Ok((write, library.athlete_memory()?))
            }),
            updates,
        )
    })
    .await
    .unwrap_or(error(MemoryPageError::LibraryUnavailable))
}

#[tauri::command]
pub(super) async fn clear_athlete_memory(
    app: tauri::AppHandle,
    request: ClearMemoryRequest,
) -> MemoryResponse {
    if let Err(response) = allowed(request.version) {
        return response;
    }
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let updates = crate::remote_settings::remote_model_selected(&app);
        // Hold `TrainingChatState` across the library clear (`TrainingChatState -> LibraryState`
        // lock order, matching `training_chat` and `delete_everything`) and reset the cached
        // session before releasing the lock whenever the clear commits.
        let Some(result) = app
            .state::<crate::investigation::TrainingChatState>()
            .run_and_invalidate_if(
                || {
                    with_library(&app, false, |library| {
                        let write = library.clear_athlete_memory(request.revision)?;
                        Ok((write, library.athlete_memory()?))
                    })
                },
                |outcome| matches!(outcome, Ok(Some((MemoryWrite::Saved { .. }, _)))),
            )
        else {
            return error(MemoryPageError::LibraryUnavailable);
        };
        match result {
            // With no library there is nothing to clear.
            Ok(None) => shown(MemoryView::empty(), updates),
            other => written(other, updates),
        }
    })
    .await
    .unwrap_or(error(MemoryPageError::LibraryUnavailable))
}

fn shown(memory: MemoryView, automatic_updates: bool) -> MemoryResponse {
    MemoryResponse::Memory {
        version: VERSION,
        memory,
        automatic_updates,
    }
}

/// The page's answer to a write: memory as it is now, the newer memory on a conflict, or why the
/// text was refused.
fn written(
    result: Result<Option<(MemoryWrite, AthleteMemory)>, ()>,
    automatic_updates: bool,
) -> MemoryResponse {
    let Ok(Some((write, memory))) = result else {
        return error(MemoryPageError::LibraryUnavailable);
    };
    match write {
        MemoryWrite::Saved { .. } => shown(memory.into(), automatic_updates),
        MemoryWrite::Conflict => MemoryResponse::Conflict {
            version: VERSION,
            memory: memory.into(),
            automatic_updates,
        },
        MemoryWrite::Refused(MemoryError::TooLong) => MemoryResponse::Refused {
            version: VERSION,
            code: RefusedText::TooLong,
        },
        MemoryWrite::Refused(_) => MemoryResponse::Refused {
            version: VERSION,
            code: RefusedText::InvalidText,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(text: &str, revision: i64) -> AthleteMemory {
        AthleteMemory {
            text: text.to_owned(),
            revision,
            read_through: 0,
            failures: 0,
            updated_at_unix_ms: Some(5),
            updated_by: Some(MemoryAuthor::Update),
        }
    }

    #[test]
    fn requests_are_closed() {
        assert!(serde_json::from_str::<MemoryRequest>(r#"{"version":1}"#).is_ok());
        assert!(serde_json::from_str::<MemoryRequest>(r#"{"version":1,"extra":0}"#).is_err());
        assert!(serde_json::from_str::<SaveMemoryRequest>(
            r###"{"version":1,"text":"## Goals","revision":2}"###
        )
        .is_ok());
        assert!(
            serde_json::from_str::<SaveMemoryRequest>(r#"{"version":1,"text":"x"}"#).is_err(),
            "a save names the revision it read"
        );
        assert!(serde_json::from_str::<ClearMemoryRequest>(
            r#"{"version":1,"revision":2,"all":true}"#
        )
        .is_err());
    }

    #[test]
    fn a_write_answers_with_memory_as_it_is_now() {
        let saved = written(
            Ok(Some((
                MemoryWrite::Saved { revision: 3 },
                memory("## Goals", 3),
            ))),
            true,
        );
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::json!({
                "status": "memory",
                "version": 1,
                "automatic_updates": true,
                "memory": {
                    "text": "## Goals",
                    "revision": 3,
                    "updated_at_unix_ms": 5,
                    "updated_by": "update"
                }
            })
        );
        let conflict = written(Ok(Some((MemoryWrite::Conflict, memory("newer", 4)))), false);
        assert_eq!(
            serde_json::to_value(&conflict).unwrap()["status"],
            "conflict"
        );
        let refused = written(
            Ok(Some((
                MemoryWrite::Refused(MemoryError::TooLong),
                memory("", 0),
            ))),
            false,
        );
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            serde_json::json!({"status": "refused", "version": 1, "code": "too_long"})
        );
        assert_eq!(
            serde_json::to_value(written(Err(()), false)).unwrap()["code"],
            "library_unavailable"
        );
    }
}
