//! Secure storage for the logins of the services an athlete syncs activities from (D14): Garmin
//! Connect and COROS. Each login is kept in the macOS Keychain and sent only to its own service.
//! It never reaches the model, and it never crosses the IPC boundary again after it is saved.

use serde::{Deserialize, Serialize};

/// The command and response version.
const VERSION: u8 = 1;
const KEYCHAIN_ACCOUNT: &str = "login";
const MAX_FIELD_CHARS: usize = 320;

/// A service the athlete can sync activities from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Service {
    Garmin,
    Coros,
}

impl Service {
    pub(crate) const ALL: [Self; 2] = [Self::Garmin, Self::Coros];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Garmin => "Garmin Connect",
            Self::Coros => "COROS",
        }
    }

    fn keychain_service(self) -> &'static str {
        match self {
            Self::Garmin => "com.danmurphy.effortline.garmin.v1",
            Self::Coros => "com.danmurphy.effortline.coros.v1",
        }
    }
}

/// One saved login, kept as JSON inside its Keychain item.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Login {
    pub(crate) username: String,
    pub(crate) password: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Login")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusRequest {
    version: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveLoginRequest {
    version: u8,
    service: Service,
    username: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveLoginRequest {
    version: u8,
    service: Service,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SecureStorageError {
    InvalidRequest,
    /// The app is locked, so the Keychain is not read.
    Locked,
    /// The service did not accept the login.
    LoginRejected,
    /// The service could not be reached to check the login.
    Unreachable,
    KeychainUnavailable,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum SecureStorageResponse {
    Ok {
        version: u8,
        services: Vec<ServiceStatus>,
    },
    Error {
        version: u8,
        code: SecureStorageError,
    },
}

#[derive(Debug, Serialize)]
pub(super) struct ServiceStatus {
    service: Service,
    name: &'static str,
    /// The saved username, or `None` when no login is saved. The password is never returned.
    username: Option<String>,
}

fn error(code: SecureStorageError) -> SecureStorageResponse {
    SecureStorageResponse::Error {
        version: VERSION,
        code,
    }
}

/// Which services have a saved login.
fn ok() -> SecureStorageResponse {
    let unlocked = crate::app_lock::is_unlocked();
    SecureStorageResponse::Ok {
        version: VERSION,
        services: Service::ALL
            .into_iter()
            .map(|service| ServiceStatus {
                service,
                name: service.name(),
                username: unlocked
                    .then(|| load_login(service).ok().flatten())
                    .flatten()
                    .map(|login| login.username),
            })
            .collect(),
    }
}

/// A login as the athlete typed it: the username trimmed, the password exact, both bounded.
fn clean_login(username: &str, password: &str) -> Option<Login> {
    let username = username.trim();
    (!username.is_empty()
        && username.chars().count() <= MAX_FIELD_CHARS
        && !password.is_empty()
        && password.chars().count() <= MAX_FIELD_CHARS)
        .then(|| Login {
            username: username.to_owned(),
            password: password.to_owned(),
        })
}

/// Remove a service's saved login; no login is not an error.
pub(crate) fn remove_login(service: Service) -> Result<(), ()> {
    keychain::remove(service.keychain_service(), KEYCHAIN_ACCOUNT)
}

/// The saved login for a service, or `None` when there is none.
pub(crate) fn load_login(service: Service) -> Result<Option<Login>, ()> {
    match keychain::read(service.keychain_service(), KEYCHAIN_ACCOUNT)? {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|_| ()),
        None => Ok(None),
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use security_framework::os::macos::keychain::SecKeychain;

    const ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn read(service: &str, account: &str) -> Result<Option<String>, ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(service, account) {
            Ok((password, _)) => String::from_utf8(password.as_ref().to_vec())
                .map(Some)
                .map_err(|_| ()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(()),
        }
    }

    pub(super) fn write(service: &str, account: &str, secret: &str) -> Result<(), ()> {
        SecKeychain::default()
            .and_then(|keychain| keychain.set_generic_password(service, account, secret.as_bytes()))
            .map_err(|_| ())
    }

    pub(super) fn remove(service: &str, account: &str) -> Result<(), ()> {
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(service, account) {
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
    pub(super) fn read(_: &str, _: &str) -> Result<Option<String>, ()> {
        Err(())
    }
    pub(super) fn write(_: &str, _: &str, _: &str) -> Result<(), ()> {
        Err(())
    }
    pub(super) fn remove(_: &str, _: &str) -> Result<(), ()> {
        Err(())
    }
}

#[tauri::command]
pub(super) fn secure_storage_status(request: StatusRequest) -> SecureStorageResponse {
    if request.version != VERSION {
        return error(SecureStorageError::InvalidRequest);
    }
    ok()
}

/// Save a login. A COROS login is checked with COROS first. A Garmin login is checked when the
/// app signs in to Garmin Connect in its own window, which the athlete may need for a code.
#[tauri::command]
pub(super) async fn save_service_login(
    app: tauri::AppHandle,
    request: SaveLoginRequest,
    on_sign_in: tauri::ipc::Channel<crate::garmin::SignInEvent>,
) -> SecureStorageResponse {
    if request.version != VERSION {
        return error(SecureStorageError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(SecureStorageError::Locked);
    }
    let Some(login) = clean_login(&request.username, &request.password) else {
        return error(SecureStorageError::InvalidRequest);
    };
    let service = request.service;
    if service == Service::Coros {
        let checked = {
            let login = login.clone();
            tauri::async_runtime::spawn_blocking(move || crate::coros::sign_in(&login)).await
        };
        match checked {
            Ok(Ok(_)) => {}
            Ok(Err(crate::coros::CorosError::Rejected)) => {
                return error(SecureStorageError::LoginRejected)
            }
            Ok(Err(_)) | Err(_) => return error(SecureStorageError::Unreachable),
        }
    }
    let Ok(json) = serde_json::to_string(&login) else {
        return error(SecureStorageError::KeychainUnavailable);
    };
    if keychain::write(service.keychain_service(), KEYCHAIN_ACCOUNT, &json).is_err() {
        return error(SecureStorageError::KeychainUnavailable);
    }
    if service == Service::Garmin {
        crate::garmin::open_sign_in(&app, &login, on_sign_in);
    }
    ok()
}

/// Remove a saved login.
#[tauri::command]
pub(super) fn remove_service_login(
    app: tauri::AppHandle,
    request: RemoveLoginRequest,
) -> SecureStorageResponse {
    if request.version != VERSION {
        return error(SecureStorageError::InvalidRequest);
    }
    if !crate::app_lock::is_unlocked() {
        return error(SecureStorageError::Locked);
    }
    if remove_login(request.service).is_err() {
        return error(SecureStorageError::KeychainUnavailable);
    }
    if request.service == Service::Garmin {
        crate::garmin::forget_session(&app);
    }
    ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_is_trimmed_bounded_and_never_debug_printed_with_its_password() {
        let login = clean_login("  athlete@example.com ", " pass word ").unwrap();
        assert_eq!(login.username, "athlete@example.com");
        assert_eq!(login.password, " pass word ", "a password is kept exactly");
        assert!(clean_login("", "x").is_none());
        assert!(clean_login("a@example.com", "").is_none());
        assert!(clean_login(&"a".repeat(MAX_FIELD_CHARS + 1), "x").is_none());
        assert!(!format!("{login:?}").contains("pass word"));
    }

    #[test]
    fn requests_are_closed_and_the_status_never_holds_a_password() {
        assert!(serde_json::from_str::<SaveLoginRequest>(
            r#"{"version":1,"service":"coros","username":"a@example.com","password":"x"}"#
        )
        .is_ok());
        assert!(serde_json::from_str::<SaveLoginRequest>(
            r#"{"version":1,"service":"strava","username":"a","password":"x"}"#
        )
        .is_err());
        let status = serde_json::to_value(ok()).unwrap();
        assert_eq!(status["services"][0]["name"], "Garmin Connect");
        assert!(
            status["services"][0]["username"].is_null(),
            "tests run locked"
        );
        assert!(!status.to_string().contains("password"));
    }
}
