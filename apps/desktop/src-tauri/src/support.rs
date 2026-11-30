//! Get help (D14): an email draft to the support address, opened in the athlete's own mail app.
//! Effortline sends nothing itself. The draft holds a short details block the athlete can edit or
//! delete before sending: the app and macOS versions and each source's last sync. No login, email
//! address, or activity data goes in it. Rust writes the whole draft, so the window cannot add to
//! it.

use crate::secure_storage::Service;
use serde::{Deserialize, Serialize};

/// Where support email goes.
const SUPPORT_ADDRESS: &str = "danielmurph8@gmail.com";
const VERSION: u8 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HelpRequest {
    version: u8,
    topic: HelpTopic,
}

/// What the athlete wants help with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum HelpTopic {
    // A struct variant, so an unknown field is refused as in every other request.
    General {},
    /// A source's sync failed; the draft names it.
    SyncProblem {
        service: Service,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum HelpResponse {
    Opened {
        version: u8,
    },
    /// The mail app did not open; the window shows the address instead.
    MailUnavailable {
        version: u8,
        address: &'static str,
    },
    InvalidRequest {
        version: u8,
    },
}

#[tauri::command]
pub(super) fn open_help_email(app: tauri::AppHandle, request: HelpRequest) -> HelpResponse {
    if request.version != VERSION {
        return HelpResponse::InvalidRequest { version: VERSION };
    }
    let mut details = vec![format!(
        "Effortline {} on macOS {}",
        env!("CARGO_PKG_VERSION"),
        macos_version()
    )];
    // Each service's line reads its login from the Keychain, which waits for the unlock.
    if crate::app_lock::is_unlocked() {
        details.extend(
            Service::ALL
                .iter()
                .map(|&service| crate::service_sync::support_line(&app, service)),
        );
    }
    let (subject, body) = draft(request.topic, &details);
    let opened = std::process::Command::new("open")
        .arg(mailto(&subject, &body))
        .status()
        .is_ok_and(|status| status.success());
    if opened {
        HelpResponse::Opened { version: VERSION }
    } else {
        HelpResponse::MailUnavailable {
            version: VERSION,
            address: SUPPORT_ADDRESS,
        }
    }
}

fn macos_version() -> String {
    std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// The subject and body of the draft.
fn draft(topic: HelpTopic, details: &[String]) -> (String, String) {
    let (subject, ask) = match topic {
        HelpTopic::General {} => (
            "Effortline help".to_owned(),
            "What happened, or what can we help with?".to_owned(),
        ),
        HelpTopic::SyncProblem { service } => (
            format!("Effortline: {} sync problem", service.name()),
            format!("Tell us anything you noticed about {}.", service.name()),
        ),
    };
    let body = format!(
        "{ask}\n\n\n\n--- Details for support. Edit or delete any of this. ---\n{}\n",
        details.join("\n")
    );
    (subject, body)
}

/// A mailto link with the subject and body percent-encoded.
fn mailto(subject: &str, body: &str) -> String {
    format!(
        "mailto:{SUPPORT_ADDRESS}?subject={}&body={}",
        encode(subject),
        encode(body)
    )
}

/// Percent-encode everything but RFC 3986's unreserved characters.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sync_problem_draft_names_the_source_and_carries_only_the_details_given() {
        let details = [
            "Effortline 0.1.0 on macOS 26.1".to_owned(),
            "Garmin Connect: last sync failed (unreachable) at 2026-11-25 15:10; last full sync never"
                .to_owned(),
        ];
        let (subject, body) = draft(
            HelpTopic::SyncProblem {
                service: Service::Garmin,
            },
            &details,
        );
        assert_eq!(subject, "Effortline: Garmin Connect sync problem");
        assert!(body.starts_with("Tell us anything you noticed about Garmin Connect."));
        assert!(body.ends_with(&format!("{}\n", details.join("\n"))));
        let link = mailto(&subject, &body);
        assert!(link.starts_with("mailto:danielmurph8@gmail.com?subject=Effortline%3A%20Garmin"));
        assert!(!link.contains(' ') && !link.contains('\n'));
    }

    #[test]
    fn requests_are_closed() {
        assert!(serde_json::from_str::<HelpRequest>(
            r#"{"version":1,"topic":{"kind":"sync_problem","service":"coros"}}"#
        )
        .is_ok());
        assert!(
            serde_json::from_str::<HelpRequest>(r#"{"version":1,"topic":{"kind":"general"}}"#)
                .is_ok()
        );
        assert!(serde_json::from_str::<HelpRequest>(
            r#"{"version":1,"topic":{"kind":"general","body":"x"}}"#
        )
        .is_err());
    }
}
