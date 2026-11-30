//! Garmin Connect sign-in and downloads with the athlete's saved login (D14). Garmin blocks
//! requests from non-browser clients, so the app opens Garmin Connect in its own browser window,
//! fills in the saved login on Garmin's sign-in page, and shows the window only when Garmin asks
//! for more, such as a two-factor code. The window may visit Garmin's domains only, keeps its
//! cookies apart from the app's, and has no access to the app's commands.
//!
//! To sync, a script in the window calls the endpoints Garmin Connect's own pages call: the
//! activity list, then each activity's original file, a zip. It hands each file back as a browser
//! download. The app accepts only downloads from Garmin Connect named for this sync, so the
//! window still has no way to call the app.

use crate::secure_storage::{Login, Service};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::webview::{DownloadEvent, PageLoadEvent};
use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};

const WINDOW_LABEL: &str = "garmin-sign-in";
const SYNC_LABEL: &str = "garmin-sync";
const ACTIVITIES_URL: &str = "https://connect.garmin.com/app/activities";
/// The page whose script and files the sync accepts.
const CONNECT_ORIGIN: &str = "https://connect.garmin.com/";
const START_URL: &str = "https://connect.garmin.com/app/home";
const SIGN_IN_HOST: &str = "sso.garmin.com";
/// The Garmin window's own cookie store, so removing the login can forget its session.
const DATA_STORE: [u8; 16] = *b"effortline-gmn01";
/// Long enough for the saved login to go through; after this, Garmin is asking for something.
pub(crate) const SHOW_AFTER: Duration = Duration::from_secs(12);
/// The most a JSON note from the sync script may hold.
const MAX_NOTE_BYTES: u64 = 64 * 1024;

/// What the app hears about a sign-in.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SignInEvent {
    version: u8,
    service: Service,
    status: SignInStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SignInStatus {
    SignedIn,
    /// The window closed before Garmin Connect opened.
    NotSignedIn,
}

/// Whether the window may visit a URL: Garmin's own domains, over HTTPS.
fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == "garmin.com" || host.ends_with(".garmin.com"))
}

/// Garmin Connect's web app has opened, so the sign-in worked.
fn signed_in(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("connect.garmin.com")
        && url.path().starts_with("/app")
}

/// A script that fills in and submits the saved login, once per window, on Garmin's sign-in
/// page only. A second submit after a rejected password would risk locking the account, so the
/// window then waits for the athlete.
fn autofill_script(login: &Login) -> String {
    let username = serde_json::to_string(&login.username).unwrap_or_default();
    let password = serde_json::to_string(&login.password).unwrap_or_default();
    format!(
        r#"(() => {{
  if (location.protocol !== "https:" || location.hostname !== "{SIGN_IN_HOST}") return;
  if (sessionStorage.getItem("effortline-filled")) return;
  const username = {username};
  const password = {password};
  const setValue = (input, value) => {{
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(input, value);
    input.dispatchEvent(new Event("input", {{ bubbles: true }}));
    input.dispatchEvent(new Event("change", {{ bubbles: true }}));
  }};
  let tries = 0;
  const timer = setInterval(() => {{
    tries += 1;
    const user = document.querySelector('input[type="email"], input[name="email"], input[name="username"], input#email, input#username');
    const pass = document.querySelector('input[type="password"]');
    if (user && pass) {{
      clearInterval(timer);
      sessionStorage.setItem("effortline-filled", "1");
      setValue(user, username);
      setValue(pass, password);
      const form = pass.form;
      const button = (form && form.querySelector('button[type="submit"], input[type="submit"]'))
        || document.querySelector('button[type="submit"]');
      if (button) button.click();
      else if (form) form.requestSubmit();
    }} else if (tries > 100) {{
      clearInterval(timer);
    }}
  }}, 200);
}})();"#
    )
}

fn notify(channel: &Channel<SignInEvent>, status: SignInStatus) {
    let _ = channel.send(SignInEvent {
        version: 1,
        service: Service::Garmin,
        status,
    });
}

/// Open Garmin Connect in a hidden window and sign in with the saved login. `channel` hears when
/// Garmin Connect opens, or when the athlete closes the window first.
pub(crate) fn open_sign_in(app: &tauri::AppHandle, login: &Login, channel: Channel<SignInEvent>) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.close();
    }
    let Ok(start) = START_URL.parse() else {
        return;
    };
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let on_load = {
        let channel = channel.clone();
        let finished = finished.clone();
        move |window: tauri::WebviewWindow, payload: tauri::webview::PageLoadPayload<'_>| {
            if payload.event() == PageLoadEvent::Finished && signed_in(payload.url()) {
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                notify(&channel, SignInStatus::SignedIn);
                // Closing inside the window's own page-load callback would re-enter Tauri's
                // window table, so the close is queued from another thread.
                std::thread::spawn(move || {
                    let _ = window.close();
                });
            }
        }
    };
    let built = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(start))
        .title("Sign in to Garmin Connect")
        .inner_size(480.0, 720.0)
        .visible(false)
        .data_store_identifier(DATA_STORE)
        .initialization_script(autofill_script(login))
        .on_navigation(allowed)
        .on_page_load(on_load)
        .build();
    let Ok(window) = built else {
        notify(&channel, SignInStatus::NotSignedIn);
        return;
    };
    {
        let finished = finished.clone();
        window.on_window_event(move |event| {
            if matches!(event, tauri::WindowEvent::Destroyed)
                && !finished.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                notify(&channel, SignInStatus::NotSignedIn);
            }
        });
    }
    // Garmin is asking for something the saved login cannot answer, such as a two-factor code.
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(SHOW_AFTER);
        if !finished.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }
    });
}

/// Forget the Garmin session: clear the window's cookie store and close it. The work runs on its
/// own thread, so window changes are queued rather than made inside a command on the main thread.
/// Where a Garmin sync keeps the original files it downloads until they are saved. They are not
/// encrypted there, so the folder goes when the sync ends, at launch after a crash, and with
/// Delete everything.
pub(crate) fn sync_directory(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|cache| cache.join("garmin-sync"))
}

/// Remove any files a Garmin sync left behind; none is not an error.
pub(crate) fn remove_sync_files(app: &tauri::AppHandle) -> Result<(), ()> {
    match sync_directory(app).map(std::fs::remove_dir_all) {
        None | Some(Ok(())) => Ok(()),
        Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Some(Err(_)) => Err(()),
    }
}

pub(crate) fn forget_session(app: &tauri::AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || clear_session(&app));
}

fn clear_session(app: &tauri::AppHandle) {
    let window = match app.get_webview_window(WINDOW_LABEL) {
        Some(window) => window,
        None => {
            let Ok(blank) = "about:blank".parse() else {
                return;
            };
            let Ok(window) =
                WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(blank))
                    .visible(false)
                    .data_store_identifier(DATA_STORE)
                    .build()
            else {
                return;
            };
            window
        }
    };
    let _ = window.clear_all_browsing_data();
    let _ = window.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        text.parse().unwrap()
    }

    #[test]
    fn the_window_stays_on_garmin_over_https() {
        assert!(allowed(&url(
            "https://sso.garmin.com/portal/sso/en-US/sign-in"
        )));
        assert!(allowed(&url("https://connect.garmin.com/app/home")));
        assert!(!allowed(&url("http://connect.garmin.com/app/home")));
        assert!(!allowed(&url("https://garmin.com.example.net/")));
        assert!(!allowed(&url("https://evilgarmin.com/")));
        assert!(signed_in(&url("https://connect.garmin.com/app/home")));
        assert!(!signed_in(&url("https://sso.garmin.com/app/home")));
    }

    #[test]
    fn only_this_syncs_files_from_garmin_connect_are_accepted() {
        assert_eq!(
            sync_file("effortline-ab12-list.json", "ab12"),
            Some(SyncFile::List)
        );
        assert_eq!(
            sync_file("effortline-ab12-done.json", "ab12"),
            Some(SyncFile::Done)
        );
        assert_eq!(
            sync_file("effortline-ab12-1234567890.zip", "ab12"),
            Some(SyncFile::Archive)
        );
        assert_eq!(
            sync_file("effortline-ffff-list.json", "ab12"),
            None,
            "another sync"
        );
        assert_eq!(sync_file("effortline-ab12-../x.zip", "ab12"), None);
        assert_eq!(sync_file("effortline-ab12-12.exe", "ab12"), None);
        assert_eq!(sync_file("effortline-ab12-.zip", "ab12"), None);
        assert!(from_connect(&url(
            "blob:https://connect.garmin.com/0b6f3c1e-5d0a-4d4f-9a39-1f0c8a2b7e11"
        )));
        assert!(!from_connect(&url("blob:https://example.com/0b6f3c1e")));
        assert!(!from_connect(&url("https://connect.garmin.com/file.zip")));
        assert_ne!(nonce(), nonce());
    }

    #[test]
    fn the_sync_script_runs_on_garmin_connect_pages_only_with_its_values_escaped() {
        let day = "2026-05-20\"</script>";
        let script = sync_script("ab12", day);
        assert!(script.contains(r#"location.hostname !== "connect.garmin.com""#));
        assert!(script.contains(r#"const nonce = "ab12";"#));
        assert!(script.contains(r#"const startDay = "2026-05-20\"</script>";"#));
        assert!(script.contains("/gc-api/download-service/files/activity/"));
        let report: SyncReport =
            serde_json::from_str(r#"{"status":"done","saved":3,"failed":1}"#).unwrap();
        assert_eq!(
            (report.status, report.saved, report.failed),
            (SyncStatus::Done, 3, 1)
        );
        assert!(serde_json::from_str::<SyncList>(r#"{"count":2,"extra":1}"#).is_err());
    }

    #[test]
    fn the_login_is_escaped_into_the_script_and_filled_only_on_the_sign_in_page() {
        let script = autofill_script(&Login {
            username: "a@example.com".into(),
            password: "quote\" and \\ and </script>".into(),
        });
        assert!(script.contains(r#"const password = "quote\" and \\ and </script>";"#));
        assert!(script.contains(r#"location.hostname !== "sso.garmin.com""#));
        assert!(
            script.contains("effortline-filled"),
            "submits once per window"
        );
    }
}

/// What a file from the sync script holds, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncFile {
    /// How many activities the script will download.
    List,
    /// One activity's original file, a zip.
    Archive,
    /// The script finished.
    Done,
}

/// What the sync window hands back.
#[derive(Debug)]
pub(crate) enum SyncEvent {
    File(SyncFile, PathBuf),
    /// The athlete closed the window.
    Closed,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncList {
    pub(crate) count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SyncStatus {
    Done,
    /// The page had no CSRF token: Garmin Connect changed, or is not signed in.
    NoToken,
    /// Garmin did not return the activity list.
    ListFailed,
    Failed,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncReport {
    pub(crate) status: SyncStatus,
    /// Archives handed back.
    pub(crate) saved: usize,
    /// Activities whose file Garmin did not return.
    pub(crate) failed: usize,
}

/// Read a small JSON note from the sync script.
pub(crate) fn read_note<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, MAX_NOTE_BYTES), &mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The kind of a file the script named for this sync, or `None` for any other name.
fn sync_file(name: &str, nonce: &str) -> Option<SyncFile> {
    let rest = name
        .strip_prefix("effortline-")?
        .strip_prefix(nonce)?
        .strip_prefix('-')?;
    match rest {
        "list.json" => Some(SyncFile::List),
        "done.json" => Some(SyncFile::Done),
        _ => rest
            .strip_suffix(".zip")
            .filter(|id| !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()))
            .map(|_| SyncFile::Archive),
    }
}

/// A download made by a Garmin Connect page: a blob of that origin.
fn from_connect(url: &Url) -> bool {
    url.scheme() == "blob" && url.path().starts_with(CONNECT_ORIGIN)
}

/// The script that lists activities from `start_day` (YYYY-MM-DD) on and hands back each original
/// file. It runs once per sync, on a signed-in Garmin Connect page only.
fn sync_script(nonce: &str, start_day: &str) -> String {
    let nonce = serde_json::to_string(nonce).unwrap_or_default();
    let start_day = serde_json::to_string(start_day).unwrap_or_default();
    format!(
        r#"(() => {{
  if (location.protocol !== "https:" || location.hostname !== "connect.garmin.com") return;
  if (!location.pathname.startsWith("/app")) return;
  const nonce = {nonce};
  const startDay = {start_day};
  const pause = (ms) => new Promise((done) => setTimeout(done, ms));
  const save = (name, blob) => {{
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `effortline-${{nonce}}-${{name}}`;
    document.documentElement.appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 120000);
  }};
  const note = (name, value) => save(name, new Blob([JSON.stringify(value)], {{ type: "application/json" }}));
  const run = async () => {{
    let token = null;
    for (let tries = 0; tries < 150 && !token; tries += 1) {{
      token = document.querySelector('meta[name="csrf-token"]')?.content || null;
      if (!token) await pause(200);
    }}
    if (sessionStorage.getItem(`effortline-sync-${{nonce}}`)) return;
    sessionStorage.setItem(`effortline-sync-${{nonce}}`, "1");
    if (!token) return note("done.json", {{ status: "no_token", saved: 0, failed: 0 }});
    const headers = {{ "connect-csrf-token": token, accept: "*/*" }};
    const ids = [];
    for (let start = 0; start < 2000; start += 100) {{
      const response = await fetch(`/gc-api/activitylist-service/activities/search/activities?limit=100&start=${{start}}`, {{ headers, credentials: "include" }});
      if (!response.ok) return note("done.json", {{ status: "list_failed", saved: 0, failed: 0 }});
      const page = await response.json();
      if (!Array.isArray(page) || page.length === 0) break;
      let older = false;
      for (const activity of page) {{
        const day = String(activity?.startTimeLocal ?? "").slice(0, 10);
        if (day && day < startDay) {{ older = true; continue; }}
        if (Number.isSafeInteger(activity?.activityId) && activity.activityId > 0) ids.push(activity.activityId);
      }}
      if (older || page.length < 100) break;
    }}
    note("list.json", {{ count: ids.length }});
    let saved = 0;
    let failed = 0;
    for (const id of ids) {{
      const response = await fetch(`/gc-api/download-service/files/activity/${{id}}`, {{ headers, credentials: "include" }});
      if (response.ok) {{
        save(`${{id}}.zip`, await response.blob());
        saved += 1;
      }} else {{
        failed += 1;
      }}
      await pause(300);
    }}
    note("done.json", {{ status: "done", saved, failed }});
  }};
  const start = () => run().catch(() => note("done.json", {{ status: "failed", saved: 0, failed: 0 }}));
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start, {{ once: true }});
  else start();
}})();"#
    )
}

/// A sync in its own hidden Garmin window. Dropping it closes the window and removes its files.
pub(crate) struct GarminSync {
    window: tauri::WebviewWindow,
    pub(crate) events: Receiver<SyncEvent>,
    directory: PathBuf,
}

impl GarminSync {
    /// Show the window, because Garmin is asking the athlete for something.
    pub(crate) fn show(&self) {
        let _ = self.window.show();
        let _ = self.window.set_focus();
    }
}

impl Drop for GarminSync {
    fn drop(&mut self) {
        let _ = self.window.close();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A tag no page can guess, so the app accepts only this sync's files.
fn nonce() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
    );
    format!("{:016x}", hasher.finish())
}

/// Open Garmin Connect's activities in a hidden window that syncs from `start_day` (YYYY-MM-DD).
/// Files land in `directory`, which the sync owns.
pub(crate) fn start_sync(
    app: &tauri::AppHandle,
    login: &Login,
    start_day: &str,
    directory: PathBuf,
) -> Result<GarminSync, ()> {
    if let Some(window) = app.get_webview_window(SYNC_LABEL) {
        let _ = window.close();
    }
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).map_err(|_| ())?;
    let start: Url = ACTIVITIES_URL.parse().map_err(|_| ())?;
    let nonce = nonce();
    let (sender, events) = std::sync::mpsc::channel::<SyncEvent>();
    // Where each accepted download is going, by its blob URL.
    let pending: Arc<Mutex<HashMap<String, (SyncFile, PathBuf)>>> = Arc::default();
    let on_download = {
        let sender = sender.clone();
        let directory = directory.clone();
        let nonce = nonce.clone();
        move |_: tauri::Webview, event: DownloadEvent<'_>| match event {
            DownloadEvent::Requested { url, destination } => {
                let name = destination
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
                let kind = name.as_deref().and_then(|name| sync_file(name, &nonce));
                match (kind, name, from_connect(&url), pending.lock()) {
                    (Some(kind), Some(name), true, Ok(mut pending)) => {
                        let path = directory.join(name);
                        pending.insert(url.to_string(), (kind, path.clone()));
                        *destination = path;
                        true
                    }
                    _ => false,
                }
            }
            DownloadEvent::Finished { url, success, .. } => {
                let file = pending
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.remove(url.as_str()));
                if let (Some((kind, path)), true) = (file, success) {
                    let _ = sender.send(SyncEvent::File(kind, path));
                }
                true
            }
            _ => false,
        }
    };
    let window = WebviewWindowBuilder::new(app, SYNC_LABEL, WebviewUrl::External(start))
        .title("Garmin Connect")
        .inner_size(480.0, 720.0)
        .visible(false)
        .data_store_identifier(DATA_STORE)
        .initialization_script(autofill_script(login))
        .initialization_script(sync_script(&nonce, start_day))
        .on_navigation(allowed)
        .on_download(on_download)
        // macOS suspends a hidden web view's work, which stopped a sync after a few files
        // (2026-11-16). The sync window stays hidden, so it must keep running.
        .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
        .build()
        .map_err(|_| ())?;
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            let _ = sender.send(SyncEvent::Closed);
        }
    });
    Ok(GarminSync {
        window,
        events,
        directory,
    })
}
