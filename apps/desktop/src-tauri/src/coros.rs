//! COROS Training Hub's private web API, signed in with the athlete's saved login (D14). COROS
//! offers no public API for apps like this one, so this follows the calls its website makes. It
//! reads the athlete's activity list and downloads original FIT files; it writes nothing.

use crate::secure_storage::Login;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::time::Duration;

/// COROS keeps each account in one region; sign-in tries each until one accepts the login.
const REGIONS: [&str; 2] = ["https://teamapi.coros.com", "https://teameuapi.coros.com"];
const SUCCESS: &str = "0000";
const FIT_FILE_TYPE: &str = "4";
const PAGE_SIZE: u32 = 50;
/// A guard against a list that never ends, not a budget.
const MAX_PAGES: u32 = 40;
/// A FIT file larger than this is not an activity file.
const MAX_FIT_BYTES: u64 = 64 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CorosError {
    /// COROS did not accept the login in any region.
    Rejected,
    /// COROS could not be reached.
    Unreachable,
    /// The answer was not in the shape the website gets.
    InvalidResponse,
}

/// A signed-in session in the account's region.
pub(crate) struct CorosSession {
    base: &'static str,
    token: String,
    agent: ureq::Agent,
}

#[derive(Serialize)]
struct LoginRequest<'a> {
    account: &'a str,
    #[serde(rename = "accountType")]
    account_type: u8,
    /// COROS sends the password as an MD5 hex digest.
    pwd: String,
}

/// COROS wraps every answer: `result` is "0000" on success, with the payload in `data`.
#[derive(Deserialize)]
struct Envelope<T> {
    result: String,
    data: Option<T>,
}

#[derive(Deserialize)]
struct LoginData {
    #[serde(rename = "accessToken")]
    access_token: String,
}

#[derive(Deserialize)]
struct ActivityPage {
    #[serde(rename = "totalPage", default)]
    total_page: u32,
    #[serde(rename = "dataList", default)]
    items: Vec<ActivityItem>,
}

/// One activity in the list: what the download needs.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ActivityItem {
    #[serde(rename = "labelId")]
    pub(crate) label_id: String,
    #[serde(rename = "sportType")]
    pub(crate) sport_type: i64,
}

/// The download request has an empty body.
#[derive(Serialize)]
struct EmptyBody {}

#[derive(Deserialize)]
struct DownloadData {
    #[serde(rename = "fileUrl")]
    file_url: String,
}

fn md5_hex(text: &str) -> String {
    format!("{:x}", Md5::digest(text.as_bytes()))
}

/// HTTPS only, so the download link COROS returns cannot send a file in the clear.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(REQUEST_TIMEOUT)
        .https_only(true)
        .build()
}

/// The payload of a successful answer, or the error it stands for.
fn payload<T: serde::de::DeserializeOwned>(
    response: Result<ureq::Response, ureq::Error>,
) -> Result<Option<T>, CorosError> {
    let text = match response {
        Ok(response) => response
            .into_string()
            .map_err(|_| CorosError::Unreachable)?,
        Err(ureq::Error::Status(_, _)) => return Err(CorosError::InvalidResponse),
        Err(ureq::Error::Transport(_)) => return Err(CorosError::Unreachable),
    };
    let envelope: Envelope<T> =
        serde_json::from_str(&text).map_err(|_| CorosError::InvalidResponse)?;
    Ok((envelope.result == SUCCESS)
        .then_some(envelope.data)
        .flatten())
}

/// Send a JSON body written from its typed request, and read the answer's payload.
fn post_json<T: serde::de::DeserializeOwned>(
    request: ureq::Request,
    body: &impl Serialize,
) -> Result<Option<T>, CorosError> {
    let text = serde_json::to_string(body).map_err(|_| CorosError::InvalidResponse)?;
    payload(
        request
            .set("Content-Type", "application/json")
            .send_string(&text),
    )
}

/// Sign in with the saved login, trying each region.
pub(crate) fn sign_in(login: &Login) -> Result<CorosSession, CorosError> {
    let agent = agent();
    let body = LoginRequest {
        account: &login.username,
        account_type: 2,
        pwd: md5_hex(&login.password),
    };
    let mut unreachable = false;
    for base in REGIONS {
        match post_json::<LoginData>(agent.post(&format!("{base}/account/login")), &body) {
            Ok(Some(data)) => {
                return Ok(CorosSession {
                    base,
                    token: data.access_token,
                    agent,
                })
            }
            Ok(None) => {}
            Err(CorosError::Unreachable) => unreachable = true,
            Err(_) => {}
        }
    }
    Err(if unreachable {
        CorosError::Unreachable
    } else {
        CorosError::Rejected
    })
}

impl CorosSession {
    /// Every activity from `start_day` (YYYYMMDD) on, newest first.
    pub(crate) fn activities_since(&self, start_day: u32) -> Result<Vec<ActivityItem>, CorosError> {
        let mut items = Vec::new();
        for page in 1..=MAX_PAGES {
            let response = self
                .agent
                .get(&format!("{}/activity/query", self.base))
                .set("accessToken", &self.token)
                .query("pageNumber", &page.to_string())
                .query("size", &PAGE_SIZE.to_string())
                .query("startDay", &start_day.to_string())
                .call();
            let listed: ActivityPage = payload(response)?.ok_or(CorosError::InvalidResponse)?;
            let last = listed.total_page <= page || listed.items.is_empty();
            items.extend(listed.items);
            if last {
                break;
            }
        }
        Ok(items)
    }

    /// The original FIT file of one activity.
    pub(crate) fn download_fit(&self, item: &ActivityItem) -> Result<Vec<u8>, CorosError> {
        let request = self
            .agent
            .post(&format!("{}/activity/detail/download", self.base))
            .set("accessToken", &self.token)
            .query("labelId", &item.label_id)
            .query("sportType", &item.sport_type.to_string())
            .query("fileType", FIT_FILE_TYPE);
        let link: DownloadData =
            post_json(request, &EmptyBody {})?.ok_or(CorosError::InvalidResponse)?;
        let file = self
            .agent
            .get(&link.file_url)
            .call()
            .map_err(|_| CorosError::Unreachable)?;
        let mut bytes = Vec::new();
        file.into_reader()
            .take(MAX_FIT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CorosError::Unreachable)?;
        if bytes.len() as u64 > MAX_FIT_BYTES {
            return Err(CorosError::InvalidResponse);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_http_link_is_refused_before_any_connection() {
        let refused = agent().get("http://127.0.0.1:9/activity.fit").call();
        assert!(matches!(
            refused,
            Err(ureq::Error::Transport(error)) if error.kind() == ureq::ErrorKind::InsecureRequestHttpsOnly
        ));
    }

    #[test]
    fn the_password_goes_as_its_md5_digest() {
        assert_eq!(md5_hex("password"), "5f4dcc3b5aa765d61d8327deb882cf99");
        let body = serde_json::to_value(LoginRequest {
            account: "a@example.com",
            account_type: 2,
            pwd: md5_hex("password"),
        })
        .unwrap();
        assert_eq!(body["accountType"], 2);
        assert!(!body.to_string().contains("\"password\""));
    }

    #[test]
    fn answers_unwrap_only_on_success() {
        let ok: Envelope<LoginData> = serde_json::from_str(
            r#"{"result":"0000","message":"OK","data":{"accessToken":"t","userId":"1"}}"#,
        )
        .unwrap();
        assert_eq!(ok.data.unwrap().access_token, "t");
        let page: Envelope<ActivityPage> = serde_json::from_str(
            r#"{"result":"0000","data":{"count":1,"totalPage":1,"dataList":[{"labelId":"42","sportType":100,"date":20260301}]}}"#,
        )
        .unwrap();
        let item = &page.data.unwrap().items[0];
        assert_eq!((item.label_id.as_str(), item.sport_type), ("42", 100));
        let rejected: Envelope<LoginData> =
            serde_json::from_str(r#"{"result":"1030","message":"wrong password"}"#).unwrap();
        assert!(rejected.result != SUCCESS && rejected.data.is_none());
    }
}
