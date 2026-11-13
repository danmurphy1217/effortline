//! The app lock. Once per launch, Effortline asks for Touch ID or the Mac password before it
//! reads the library key. It guards the app on an unlocked Mac; the key itself stays in the
//! Keychain, and macOS keeps protecting it there.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

const VERSION: u8 = 1;

/// Set once the person unlocks. Until then, the Keychain adapter does not read the library key.
static UNLOCKED: AtomicBool = AtomicBool::new(false);
/// Only one system unlock sheet at a time.
static UNLOCKING: AtomicBool = AtomicBool::new(false);

pub(super) fn is_unlocked() -> bool {
    UNLOCKED.load(Ordering::SeqCst)
}

/// For tests that use the real Keychain; nothing else may skip the system sheet.
#[cfg(test)]
pub(super) fn unlock_for_tests() {
    UNLOCKED.store(true, Ordering::SeqCst);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnlockRequest {
    version: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnlockStatus {
    Unlocked,
    /// The person, or macOS, closed the sheet.
    Cancelled,
    /// macOS did not accept the Touch ID or password.
    Failed,
    /// macOS cannot check the person on this Mac now.
    Unavailable,
    /// Another unlock sheet is open.
    Busy,
    InvalidRequest,
}

#[derive(Debug, Serialize)]
pub(super) struct UnlockResponse {
    version: u8,
    status: UnlockStatus,
}

#[tauri::command]
pub(super) async fn unlock_app(request: UnlockRequest) -> UnlockResponse {
    let status = if request.version != VERSION {
        UnlockStatus::InvalidRequest
    } else if is_unlocked() {
        UnlockStatus::Unlocked
    } else if UNLOCKING.swap(true, Ordering::SeqCst) {
        UnlockStatus::Busy
    } else {
        let status = tauri::async_runtime::spawn_blocking(authenticate)
            .await
            .unwrap_or(UnlockStatus::Unavailable);
        if status == UnlockStatus::Unlocked {
            UNLOCKED.store(true, Ordering::SeqCst);
        }
        UNLOCKING.store(false, Ordering::SeqCst);
        status
    };
    UnlockResponse {
        version: VERSION,
        status,
    }
}

/// Shows the system Touch ID sheet, with the Mac password as its fallback, and waits for it.
#[cfg(target_os = "macos")]
fn authenticate() -> UnlockStatus {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAError, LAPolicy};

    let policy = LAPolicy::DeviceOwnerAuthentication;
    // SAFETY: a new context, used only on this thread until the reply block runs.
    let context = unsafe { LAContext::new() };
    if let Err(error) = unsafe { context.canEvaluatePolicy_error(policy) } {
        // A Mac without a login password has nothing to check; the lock adds nothing there.
        return if error.code() == LAError::PasscodeNotSet.0 {
            UnlockStatus::Unlocked
        } else {
            UnlockStatus::Unavailable
        };
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let reply = RcBlock::new(move |success: Bool, error: *mut NSError| {
        let status = if success.as_bool() {
            UnlockStatus::Unlocked
        } else {
            // SAFETY: macOS passes a valid error, or null, for the length of the call.
            match unsafe { error.as_ref() }.map(|error| error.code()) {
                Some(code)
                    if [
                        LAError::UserCancel.0,
                        LAError::SystemCancel.0,
                        LAError::AppCancel.0,
                    ]
                    .contains(&code) =>
                {
                    UnlockStatus::Cancelled
                }
                _ => UnlockStatus::Failed,
            }
        };
        let _ = sender.send(status);
    });
    // macOS shows: "Effortline is trying to unlock your training library."
    let reason = NSString::from_str("unlock your training library");
    // SAFETY: the reply block only sends on a channel, so any thread may run it.
    unsafe { context.evaluatePolicy_localizedReason_reply(policy, &reason, &reply) };
    receiver.recv().unwrap_or(UnlockStatus::Unavailable)
}

#[cfg(not(target_os = "macos"))]
fn authenticate() -> UnlockStatus {
    UnlockStatus::Unavailable
}
