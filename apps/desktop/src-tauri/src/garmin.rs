//! Garmin Connect sign-in with the athlete's saved login (D14). Garmin blocks sign-ins from
//! non-browser clients, so the app opens Garmin Connect in its own browser window, fills in the
//! saved login on Garmin's sign-in page, and shows the window only when Garmin asks for more, such
//! as a two-factor code. The window may visit Garmin's domains only, keeps its cookies apart from
//! the app's, and has no access to the app's commands.

use crate::secure_storage::{Login, Service};
use serde::Serialize;
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::webview::PageLoadEvent;
use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};

const WINDOW_LABEL: &str = "garmin-sign-in";
const START_URL: &str = "https://connect.garmin.com/app/home";
const SIGN_IN_HOST: &str = "sso.garmin.com";
/// The Garmin window's own cookie store, so removing the login can forget its session.
const DATA_STORE: [u8; 16] = *b"effortline-gmn01";
/// Long enough for the saved login to go through; after this, Garmin is asking for something.
const SHOW_AFTER: Duration = Duration::from_secs(12);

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
