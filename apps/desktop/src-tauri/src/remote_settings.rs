//! The optional remote models (D13): the athlete's own API key for each provider in the macOS
//! Keychain, and a small settings file that says which model the chat uses. Nothing is sent to a
//! provider before the athlete saves its key, and a key never crosses the IPC boundary again
//! after they save it.

use crate::remote_model::{Provider, RemoteChatModel, RemoteModelError, RemoteModelId};
use serde::{Deserialize, Serialize};
use tauri::Manager;

/// The version of the commands' requests and responses.
const VERSION: u8 = 1;
/// The version of the settings file. Version 1 named one OpenAI model; it now reads as the
/// local model.
const SETTINGS_VERSION: u8 = 2;
const SETTINGS_FILE: &str = "remote-model.json";
const KEYCHAIN_ACCOUNT: &str = "api-key";
const MAX_KEY_CHARS: usize = 512;

fn keychain_service(provider: Provider) -> &'static str {
    match provider {
        Provider::OpenAi => "com.danmurphy.effortline.openai.v1",
        Provider::Anthropic => "com.danmurphy.effortline.anthropic.v1",
    }
}

/// What the settings file holds. It has no secret.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSettings {
    version: u8,
    /// The remote model the chat uses, or `None` for the model on this Mac.
    selected: Option<RemoteModelId>,
}

impl SavedSettings {
    fn select(selected: Option<RemoteModelId>) -> Self {
        Self {
            version: SETTINGS_VERSION,
            selected,
        }
    }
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
    model: RemoteModelId,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UseRemoteRequest {
    version: u8,
    model: RemoteModelId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveKeyRequest {
    version: u8,
    provider: Provider,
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
    /// No key is saved for the model's provider.
    NoKey,
    KeychainUnavailable,
    SettingsUnavailable,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum RemoteModelResponse {
    Ok {
        version: u8,
        /// The remote model the chat uses, or null for the model on this Mac.
        selected: Option<RemoteModelId>,
        providers: Vec<ProviderStatus>,
    },
    Error {
        version: u8,
        code: RemoteSettingsError,
    },
}

#[derive(Debug, Serialize)]
pub(super) struct ProviderStatus {
    provider: Provider,
    name: &'static str,
    /// True when a key is saved, so its models can be chosen without pasting it.
    key_saved: bool,
    models: Vec<ModelOption>,
}

#[derive(Debug, Serialize)]
pub(super) struct ModelOption {
    id: RemoteModelId,
    name: &'static str,
    detail: &'static str,
}

/// The settings, the models the app offers, and which providers have a key.
fn ok(selected: Option<RemoteModelId>) -> RemoteModelResponse {
    let unlocked = crate::app_lock::is_unlocked();
    RemoteModelResponse::Ok {
        version: VERSION,
        selected,
        providers: Provider::ALL
            .into_iter()
            .map(|provider| ProviderStatus {
                provider,
                name: provider.name(),
                key_saved: unlocked && matches!(keychain::read(provider), Ok(Some(_))),
                models: RemoteModelId::ALL
                    .into_iter()
                    .filter(|model| model.provider() == provider)
                    .map(|model| ModelOption {
                        id: model,
                        name: model.name(),
                        detail: model.detail(),
                    })
                    .collect(),
            })
            .collect(),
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
        .filter(|settings| settings.version == SETTINGS_VERSION)
        .unwrap_or(SavedSettings::select(None))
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

/// Save the choice and answer with the new status.
fn select(app: &tauri::AppHandle, selected: Option<RemoteModelId>) -> RemoteModelResponse {
    match store(app, &SavedSettings::select(selected)) {
        Ok(()) => ok(selected),
        Err(code) => error(code),
    }
}

/// A key as the athlete pasted it, without surrounding space, or `None` when it cannot be one.
fn clean_key(text: &str) -> Option<&str> {
    let key = text.trim();
    (!key.is_empty() && key.len() <= MAX_KEY_CHARS && !key.chars().any(char::is_whitespace))
        .then_some(key)
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::{keychain_service, Provider, KEYCHAIN_ACCOUNT};
    use security_framework::os::macos::keychain::SecKeychain;

    const ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn read(provider: Provider) -> Result<Option<String>, ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(keychain_service(provider), KEYCHAIN_ACCOUNT) {
            Ok((password, _)) => String::from_utf8(password.as_ref().to_vec())
                .map(Some)
                .map_err(|_| ()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(()),
        }
    }

    pub(super) fn write(provider: Provider, key: &str) -> Result<(), ()> {
        SecKeychain::default()
            .and_then(|keychain| {
                keychain.set_generic_password(
                    keychain_service(provider),
                    KEYCHAIN_ACCOUNT,
                    key.as_bytes(),
                )
            })
            .map_err(|_| ())
    }

    pub(super) fn remove(provider: Provider) -> Result<(), ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(keychain_service(provider), KEYCHAIN_ACCOUNT) {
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
    use super::Provider;

    pub(super) fn read(_: Provider) -> Result<Option<String>, ()> {
        Err(())
    }
    pub(super) fn write(_: Provider, _: &str) -> Result<(), ()> {
        Err(())
    }
    pub(super) fn remove(_: Provider) -> Result<(), ()> {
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
    ok(load(&app).selected)
}

/// Check the key with the model's provider, keep it in the Keychain, and use the model.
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
    let model = request.model;
    let checked = tauri::async_runtime::spawn_blocking(move || {
        RemoteChatModel::new(key.clone(), model)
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
    if keychain::write(model.provider(), &key).is_err() {
        return error(RemoteSettingsError::KeychainUnavailable);
    }
    select(&app, Some(model))
}

/// Use a remote model whose provider already has a saved key.
#[tauri::command]
pub(super) fn use_remote_model(
    app: tauri::AppHandle,
    request: UseRemoteRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(RemoteSettingsError::Locked);
    }
    match keychain::read(request.model.provider()) {
        Ok(Some(_)) => select(&app, Some(request.model)),
        Ok(None) => error(RemoteSettingsError::NoKey),
        Err(()) => error(RemoteSettingsError::KeychainUnavailable),
    }
}

/// Use the model on this Mac.
#[tauri::command]
pub(super) fn use_local_model(
    app: tauri::AppHandle,
    request: StatusRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    select(&app, None)
}

/// Remove a provider's key. When the chat uses one of its models, it goes back to the model on
/// this Mac.
#[tauri::command]
pub(super) fn remove_remote_api_key(
    app: tauri::AppHandle,
    request: RemoveKeyRequest,
) -> RemoteModelResponse {
    if request.version != VERSION {
        return error(RemoteSettingsError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(RemoteSettingsError::Locked);
    }
    if keychain::remove(request.provider).is_err() {
        return error(RemoteSettingsError::KeychainUnavailable);
    }
    let selected = load(&app)
        .selected
        .filter(|model| model.provider() != request.provider);
    select(&app, selected)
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
    let model = load(app).selected?;
    if !crate::app_lock::is_unlocked() {
        return Some(Err(RemoteUnavailable::Locked));
    }
    Some(match keychain::read(model.provider()) {
        Ok(Some(key)) => Ok(RemoteChatModel::new(key, model)),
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
        assert!(serde_json::from_str::<SaveKeyRequest>(
            r#"{"version":1,"model":"claude-sonnet-5-5","api_key":"sk-x"}"#
        )
        .is_ok());
        assert!(
            serde_json::from_str::<SaveKeyRequest>(
                r#"{"version":1,"model":"o3","api_key":"sk-x"}"#
            )
            .is_err(),
            "only offered models"
        );
        assert!(serde_json::from_str::<SaveKeyRequest>(
            r#"{"version":1,"model":"gpt-6.1-sol","api_key":"sk-x","provider":"openai"}"#
        )
        .is_err());
        let saved =
            serde_json::to_string(&SavedSettings::select(Some(RemoteModelId::Gpt61Sol))).unwrap();
        assert_eq!(saved, r#"{"version":2,"selected":"gpt-6.1-sol"}"#);
        assert!(
            serde_json::from_str::<SavedSettings>(
                r#"{"version":1,"enabled":true,"model":"gpt-5.5-2026-04-23"}"#
            )
            .is_err(),
            "an earlier settings file reads as the local model"
        );
        let status = serde_json::to_value(ok(Some(RemoteModelId::ClaudeSonnet55))).unwrap();
        assert_eq!(status["status"], "ok");
        assert_eq!(status["selected"], "claude-sonnet-5-5");
        assert_eq!(status["providers"][1]["provider"], "anthropic");
        assert_eq!(
            status["providers"][1]["models"][0]["name"], "Claude Sonnet 5.5",
            "a provider's default comes first"
        );
        assert_eq!(
            status["providers"][1]["key_saved"], false,
            "the tests run locked, so no key is read"
        );
    }
}
