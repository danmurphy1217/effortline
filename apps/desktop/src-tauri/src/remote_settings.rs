//! The optional remote model (D13): the athlete's own API key in the macOS Keychain, and a small
//! settings file that says whether the chat uses it. Nothing is sent to the provider before the
//! athlete saves a key, and the key never crosses the IPC boundary again after they save it.

use crate::remote_model::{RemoteChatModel, RemoteModelError};
use serde::{Deserialize, Serialize};
use tauri::Manager;

const VERSION: u8 = 1;
const SETTINGS_FILE: &str = "remote-model.json";
const KEYCHAIN_SERVICE: &str = "com.danmurphy.effortline.openai.v1";
const KEYCHAIN_ACCOUNT: &str = "api-key";
/// The remote model the evaluation scores (D11); the athlete pays for its use with their key.
pub(super) const DEFAULT_MODEL: &str = "gpt-5.5-2026-04-23";
const MAX_KEY_CHARS: usize = 512;

/// What the settings file holds. It has no secret.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSettings {
    version: u8,
    enabled: bool,
    model: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusRequest {
    version: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveKeyRequest {
    version: u8,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UseLocalRequest {
    version: u8,
    remove_key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RemoteSettingsError {
    InvalidRequest,
    /// The app is locked, so the Keychain is not read.
    Locked,
    /// The provider did not accept the key.
    KeyRejected,
    /// The provider could not be reached to check the key.
    Unreachable,
    KeychainUnavailable,
    SettingsUnavailable,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum RemoteModelResponse {
    Ok {
        version: u8,
        /// True when the chat uses the remote model.
        enabled: bool,
        provider: &'static str,
        model: String,
    },
    Error {
        version: u8,
        code: RemoteSettingsError,
    },
}

fn ok(settings: &SavedSettings) -> RemoteModelResponse {
    RemoteModelResponse::Ok {
        version: VERSION,
        enabled: settings.enabled,
        provider: "openai",
        model: settings.model.clone(),
    }
}

fn error(code: RemoteSettingsError) -> RemoteModelResponse {
    RemoteModelResponse::Error {
        version: VERSION,
        code,
    }
}

fn settings_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|directory| directory.join(SETTINGS_FILE))
}

/// The saved settings, or the local model when none are saved or the file cannot be read.
fn load(app: &tauri::AppHandle) -> SavedSettings {
    settings_path(app)
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<SavedSettings>(&bytes).ok())
        .filter(|settings| settings.version == VERSION)
        .unwrap_or(SavedSettings {
            version: VERSION,
            enabled: false,
            model: DEFAULT_MODEL.into(),
        })
}

fn store(app: &tauri::AppHandle, settings: &SavedSettings) -> Result<(), RemoteSettingsError> {
    let path = settings_path(app).ok_or(RemoteSettingsError::SettingsUnavailable)?;
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory).map_err(|_| RemoteSettingsError::SettingsUnavailable)?;
    }
    let bytes =
        serde_json::to_vec(settings).map_err(|_| RemoteSettingsError::SettingsUnavailable)?;
    // Write through a temporary file, so an interrupted save never leaves a half-written file.
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes).map_err(|_| RemoteSettingsError::SettingsUnavailable)?;
    std::fs::rename(&temporary, &path).map_err(|_| RemoteSettingsError::SettingsUnavailable)
}

/// A key as the athlete pasted it, without surrounding space, or `None` when it cannot be one.
fn clean_key(text: &str) -> Option<&str> {
    let key = text.trim();
    (!key.is_empty() && key.len() <= MAX_KEY_CHARS && !key.chars().any(char::is_whitespace))
        .then_some(key)
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::{KEYCHAIN_ACCOUNT, KEYCHAIN_SERVICE};
    use security_framework::os::macos::keychain::SecKeychain;

    const ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn read() -> Result<Option<String>, ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT) {
            Ok((password, _)) => String::from_utf8(password.as_ref().to_vec())
                .map(Some)
                .map_err(|_| ()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(()),
        }
    }

    pub(super) fn write(key: &str) -> Result<(), ()> {
        SecKeychain::default()
            .and_then(|keychain| {
                keychain.set_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, key.as_bytes())
            })
            .map_err(|_| ())
    }

    pub(super) fn remove() -> Result<(), ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT) {
            Ok((_, item)) => {
                item.delete();
                Ok(())
            }
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    pub(super) fn read() -> Result<Option<String>, ()> {
        Err(())
    }
    pub(super) fn write(_: &str) -> Result<(), ()> {
        Err(())
    }
    pub(super) fn remove() -> Result<(), ()> {
        Err(())
    }
}

#[tauri::command]
pub(super) fn remote_model_status(
    app: tauri::AppHandle,
    request: StatusRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    ok(&load(&app))
}

/// Check the key with the provider, keep it in the Keychain, and turn the remote model on.
#[tauri::command]
pub(super) async fn save_remote_api_key(
    app: tauri::AppHandle,
    request: SaveKeyRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(RemoteSettingsError::Locked);
    }
    let Some(key) = clean_key(&request.api_key).map(str::to_owned) else {
        return error(RemoteSettingsError::InvalidRequest);
    };
    let checked = tauri::async_runtime::spawn_blocking(move || {
        RemoteChatModel::new(key.clone(), DEFAULT_MODEL.into())
            .check_key()
            .map(|()| key)
    })
    .await;
    let key = match checked {
        Ok(Ok(key)) => key,
        Ok(Err(RemoteModelError::Status(401 | 403, _))) => {
            return error(RemoteSettingsError::KeyRejected)
        }
        Ok(Err(_)) | Err(_) => return error(RemoteSettingsError::Unreachable),
    };
    if keychain::write(&key).is_err() {
        return error(RemoteSettingsError::KeychainUnavailable);
    }
    let settings = SavedSettings {
        version: VERSION,
        enabled: true,
        model: DEFAULT_MODEL.into(),
    };
    match store(&app, &settings) {
        Ok(()) => ok(&settings),
        Err(code) => error(code),
    }
}

/// Turn the remote model off, and remove the key when asked.
#[tauri::command]
pub(super) fn use_local_model(
    app: tauri::AppHandle,
    request: UseLocalRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    let settings = SavedSettings {
        enabled: false,
        ..load(&app)
    };
    if let Err(code) = store(&app, &settings) {
        return error(code);
    }
    if request.remove_key {
        if !crate::app_lock::is_unlocked() {
            return error(RemoteSettingsError::Locked);
        }
        if keychain::remove().is_err() {
            return error(RemoteSettingsError::KeychainUnavailable);
        }
    }
    ok(&settings)
}

/// Why the chat cannot use the remote model it is set to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteUnavailable {
    Locked,
    NoKey,
}

/// The remote model for a chat turn: `None` when the athlete uses the local model.
pub(super) fn active_remote_model(
    app: &tauri::AppHandle,
) -> Option<Result<RemoteChatModel, RemoteUnavailable>> {
    let settings = load(app);
    if !settings.enabled {
        return None;
    }
    if !crate::app_lock::is_unlocked() {
        return Some(Err(RemoteUnavailable::Locked));
    }
    Some(match keychain::read() {
        Ok(Some(key)) => Ok(RemoteChatModel::new(key, settings.model)),
        Ok(None) | Err(()) => Err(RemoteUnavailable::NoKey),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_key_is_trimmed_and_checked_before_any_use() {
        assert_eq!(clean_key("  sk-proj-abc123 \n"), Some("sk-proj-abc123"));
        assert_eq!(clean_key(""), None);
        assert_eq!(clean_key("sk proj"), None, "no spaces inside a key");
        assert_eq!(clean_key(&"k".repeat(MAX_KEY_CHARS + 1)), None);
    }

    #[test]
    fn requests_and_settings_are_closed_and_hold_no_secret() {
        assert!(
            serde_json::from_str::<SaveKeyRequest>(r#"{"version":1,"api_key":"sk-x"}"#).is_ok()
        );
        assert!(serde_json::from_str::<SaveKeyRequest>(
            r#"{"version":1,"api_key":"sk-x","model":"o3"}"#
        )
        .is_err());
        let saved = serde_json::to_string(&SavedSettings {
            version: VERSION,
            enabled: true,
            model: DEFAULT_MODEL.into(),
        })
        .unwrap();
        assert!(
            !saved.contains("sk-"),
            "the settings file never holds the key"
        );
        let status = serde_json::to_value(ok(&SavedSettings {
            version: VERSION,
            enabled: true,
            model: DEFAULT_MODEL.into(),
        }))
        .unwrap();
        assert_eq!(status["status"], "ok");
        assert_eq!(status["provider"], "openai");
    }
}
