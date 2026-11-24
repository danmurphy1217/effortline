//! OS secret access stays in the desktop shell. Keys never cross the IPC boundary.
use effortline_core::library::{LibrarySecret, LibrarySecretProvider, SecretUnavailable};
use std::path::Path;

/// The library key's Keychain item.
const LIBRARY_SERVICE: &str = "com.danmurphy.effortline.library.v1";
const LIBRARY_ACCOUNT: &str = "primary";

pub(super) struct KeychainSecret<'a> {
    pub directory: &'a Path,
    pub service: &'a str,
    pub account: &'a str,
}

impl<'a> KeychainSecret<'a> {
    /// The key of the library in `directory`.
    pub(super) fn library(directory: &'a Path) -> Self {
        Self {
            directory,
            service: LIBRARY_SERVICE,
            account: LIBRARY_ACCOUNT,
        }
    }
}

/// Remove the library key from the Keychain; no key is not an error. Only Delete everything calls
/// this, after the library files are gone, so no library is left that the key could open.
pub(super) fn remove_library_secret() -> Result<(), ()> {
    #[cfg(target_os = "macos")]
    {
        use security_framework::os::macos::keychain::SecKeychain;
        const ITEM_NOT_FOUND: i32 = -25300;
        let keychain = SecKeychain::default().map_err(|_| ())?;
        match keychain.find_generic_password(LIBRARY_SERVICE, LIBRARY_ACCOUNT) {
            Ok((_, item)) => {
                item.delete();
                Ok(())
            }
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(())
    }
}

impl LibrarySecretProvider for KeychainSecret<'_> {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        // The library key stays unread until the person unlocks the app.
        if !crate::app_lock::is_unlocked() {
            return Err(SecretUnavailable);
        }
        #[cfg(target_os = "macos")]
        {
            use security_framework::os::macos::keychain::SecKeychain;
            use zeroize::Zeroizing;

            // Security.framework OSStatus values. Only item-not-found permits creation.
            const ITEM_NOT_FOUND: i32 = -25300;
            const DUPLICATE_ITEM: i32 = -25299;
            let keychain = SecKeychain::default().map_err(|_| SecretUnavailable)?;
            let read = || keychain.find_generic_password(self.service, self.account);
            match read() {
                Ok((password, _)) => {
                    let bytes = password
                        .as_ref()
                        .try_into()
                        .map_err(|_| SecretUnavailable)?;
                    return Ok(LibrarySecret::from_bytes(bytes));
                }
                Err(error) if error.code() == ITEM_NOT_FOUND => {}
                Err(_) => return Err(SecretUnavailable),
            }
            // Never create a replacement key for an existing or partially written library.
            // A metadata failure is not evidence that the library is new.
            if self
                .directory
                .join("library.sqlite3")
                .try_exists()
                .map_err(|_| SecretUnavailable)?
                || self
                    .directory
                    .join("objects")
                    .try_exists()
                    .map_err(|_| SecretUnavailable)?
            {
                return Err(SecretUnavailable);
            }
            let mut bytes = Zeroizing::new([0_u8; 32]);
            getrandom::fill(&mut *bytes).map_err(|_| SecretUnavailable)?;
            // Add only: concurrent creators must retrieve the winning key, never overwrite it.
            match keychain.add_generic_password(self.service, self.account, bytes.as_ref()) {
                Ok(()) => {}
                Err(error) if error.code() == DUPLICATE_ITEM => {}
                Err(_) => return Err(SecretUnavailable),
            }
            let (password, _) = read().map_err(|_| SecretUnavailable)?;
            let bytes = password
                .as_ref()
                .try_into()
                .map_err(|_| SecretUnavailable)?;
            Ok(LibrarySecret::from_bytes(bytes))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (self.directory, self.service, self.account);
            Err(SecretUnavailable)
        }
    }
}
