//! Remembered login: a profile opens without its password on this device,
//! with no prompt at all. Off until the user turns it on for a profile (the
//! tick on the unlock page, or the switch in the profile's settings), which
//! takes the profile's password; never synced, exported or backed up.
//!
//! What's kept is the profile's vault key, in the operating system's own
//! store for secrets: on macOS the user's login keychain, as an item that
//! stays on this Mac and reads only while the Mac is unlocked
//! (macos/Keychain.swift). Whoever can use this user's session can then open
//! the profile: that is the trade the user makes, and the UI says so. Quick
//! unlock (quick_unlock.rs) is the one that asks for a finger each time.
//!
//! A small file next to the quick unlock ones says which keychain item is
//! the profile's and which vault (its salt) the key fits; a vault replaced
//! since doesn't match, and both are dropped. The password itself is never
//! kept. Offered on macOS only for now.

use std::path::PathBuf;

use rand::Rng;
use serde::{Deserialize, Serialize};
use tauri::Manager;
use zeroize::Zeroizing;

use crate::quick_unlock::{open_profile_key, vault_salt, VaultSalt, CANCELLED, STALE, UNAVAILABLE};
use crate::DbState;

const FILE_VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
struct Remembered {
    v: u8,
    /// The keychain item's account. Random, so no profile name ends up there.
    id: String,
    /// The vault's salt when this was set up (hex).
    vault_salt: String,
}

fn dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| format!("[SYSTEM] APP_DATA_DIR_NOT_FOUND: {e}"))?;
    Ok(dir.join("remember-login"))
}

fn file_for(app: &tauri::AppHandle, name: &str) -> Result<PathBuf, String> {
    crate::validate_profile_name(name)?;
    Ok(dir(app)?.join(format!("{name}.json")))
}

fn read_file(path: &std::path::Path) -> Option<Remembered> {
    let text = std::fs::read_to_string(path).ok()?;
    let f: Remembered = serde_json::from_str(&text).ok()?;
    (f.v == FILE_VERSION).then_some(f)
}

/// Removes the file and the kept key. Best effort: nothing to remove is
/// fine. Also called when the profile is deleted.
pub fn forget(app: &tauri::AppHandle, name: &str) {
    let Ok(path) = file_for(app, name) else { return };
    if let Some(f) = read_file(&path) {
        platform::delete(&f.id);
    }
    let _ = std::fs::remove_file(&path);
}

#[tauri::command]
pub fn remember_login_support() -> bool {
    platform::SUPPORTED
}

/// Whether it's on for this profile on this device. A file that no longer
/// fits the profile's vault is dropped here.
#[tauri::command]
pub async fn remember_login_status(app: tauri::AppHandle, name: String) -> Result<bool, String> {
    if !platform::SUPPORTED {
        return Ok(false);
    }
    let Some(f) = read_file(&file_for(&app, &name)?) else { return Ok(false) };
    match vault_salt(&app, &name) {
        VaultSalt::Salt(salt) if hex::encode(salt) == f.vault_salt => Ok(true),
        // Can't be read now: that says nothing about the vault.
        VaultSalt::Unreadable => Ok(true),
        _ => {
            forget(&app, &name);
            Ok(false)
        }
    }
}

/// Turns it on for the open profile. Takes its password again, so a profile
/// left open can't be set to open for whoever sits down next.
#[tauri::command]
pub async fn remember_login_enable(app: tauri::AppHandle, state: tauri::State<'_, DbState>, password: String) -> Result<(), String> {
    if !platform::SUPPORTED {
        return Err(UNAVAILABLE.into());
    }
    let (name, key, salt) = open_profile_key(&app, &state, password).await?;

    let path = file_for(&app, &name)?;
    let previous = read_file(&path);
    let mut raw = [0u8; 16];
    rand::rng().fill_bytes(&mut raw);
    let id = format!("submarine-remember-login-{}", hex::encode(raw));
    platform::put(&id, &key)?;
    let file = Remembered { v: FILE_VERSION, id: id.clone(), vault_salt: hex::encode(salt) };
    let written = (|| -> Result<(), String> {
        std::fs::create_dir_all(dir(&app)?).map_err(|e| format!("[FILE] DIR_CREATION_FAILED: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&file).map_err(|e| e.to_string())?).map_err(|e| format!("[FILE] WRITE_FAILED: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path).map_err(|e| format!("[FILE] WRITE_FAILED: {e}"))
    })();
    if let Err(e) = written {
        platform::delete(&id);
        return Err(e);
    }
    if let Some(old) = previous {
        platform::delete(&old.id);
    }
    Ok(())
}

#[tauri::command]
pub async fn remember_login_disable(app: tauri::AppHandle, name: String) -> Result<(), String> {
    file_for(&app, &name)?;
    forget(&app, &name);
    Ok(())
}

/// Opens the profile `name` with the key kept for it. Never creates one:
/// there has to be a vault the key fits.
#[tauri::command]
pub async fn remember_login_unlock(app: tauri::AppHandle, state: tauri::State<'_, DbState>, name: String) -> Result<(), String> {
    if !platform::SUPPORTED {
        return Err(UNAVAILABLE.into());
    }
    let f = read_file(&file_for(&app, &name)?).ok_or(STALE)?;
    let salt = match vault_salt(&app, &name) {
        VaultSalt::Salt(salt) => salt,
        VaultSalt::Gone => return Err(STALE.into()),
        VaultSalt::Unreadable => {
            return Err("[QUICK_UNLOCK] The profile's file couldn't be read just now. Try again, or use the password.".into())
        }
    };
    if hex::encode(salt) != f.vault_salt {
        forget(&app, &name);
        return Err(STALE.into());
    }
    let id = f.id.clone();
    let key = match tokio::task::spawn_blocking(move || platform::get(&id)).await.map_err(|e| format!("[QUICK_UNLOCK] JOIN: {e}"))? {
        Ok(k) => k,
        Err(e) if e == STALE => {
            forget(&app, &name);
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    *state.active_profile.lock().map_err(|_| "[STATE] LOCK_FAILED_PROFILE")? = Some(name.clone());
    match crate::setup_master_db_inner(app.clone(), crate::VaultSecret::Key(key), state, false).await {
        Ok(_) => Ok(()),
        Err(e) if e.contains("DECRYPT") => {
            // A key was there, but it doesn't open this vault: drop it.
            forget(&app, &name);
            Err(STALE.into())
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// macOS: the login keychain (macos/Keychain.swift, built by build.rs).
// ---------------------------------------------------------------------------
#[cfg(target_os = "macos")]
mod platform {
    use super::{CANCELLED, STALE, UNAVAILABLE};
    use std::ffi::{c_char, CString};
    use zeroize::Zeroizing;

    pub const SUPPORTED: bool = true;

    const NOT_FOUND: i32 = -25300;
    const USER_CANCELED: i32 = -128;

    unsafe extern "C" {
        fn sm_keychain_put(account: *const c_char, data: *const u8, len: usize) -> i32;
        fn sm_keychain_get(account: *const c_char, out: *mut u8, cap: usize, len: *mut usize) -> i32;
        fn sm_keychain_delete(account: *const c_char) -> i32;
    }

    fn account(id: &str) -> CString {
        CString::new(id.replace('\0', "")).unwrap_or_default()
    }

    fn outcome(status: i32) -> Result<(), String> {
        match status {
            0 => Ok(()),
            USER_CANCELED => Err(CANCELLED.into()),
            NOT_FOUND => Err(STALE.into()),
            other => Err(format!("{UNAVAILABLE}: the keychain said {other}")),
        }
    }

    pub fn put(id: &str, key: &[u8; 32]) -> Result<(), String> {
        let account = account(id);
        outcome(unsafe { sm_keychain_put(account.as_ptr(), key.as_ptr(), key.len()) })
    }

    pub fn get(id: &str) -> Result<Zeroizing<[u8; 32]>, String> {
        let account = account(id);
        let mut key = Zeroizing::new([0u8; 32]);
        let mut len = 0usize;
        outcome(unsafe { sm_keychain_get(account.as_ptr(), key.as_mut_ptr(), key.len(), &mut len) })?;
        if len != key.len() {
            return Err(STALE.into());
        }
        Ok(key)
    }

    pub fn delete(id: &str) {
        let account = account(id);
        let _ = unsafe { sm_keychain_delete(account.as_ptr()) };
    }
}

// ---------------------------------------------------------------------------
// Elsewhere: not offered.
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "macos"))]
mod platform {
    use super::UNAVAILABLE;
    use zeroize::Zeroizing;

    pub const SUPPORTED: bool = false;

    pub fn put(_id: &str, _key: &[u8; 32]) -> Result<(), String> { Err(UNAVAILABLE.into()) }
    pub fn get(_id: &str) -> Result<Zeroizing<[u8; 32]>, String> { Err(UNAVAILABLE.into()) }
    pub fn delete(_id: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_of_another_version_is_not_read() {
        let dir = std::env::temp_dir().join(format!("rl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        let good = Remembered { v: FILE_VERSION, id: "i".into(), vault_salt: "00".into() };
        std::fs::write(&p, serde_json::to_vec(&good).unwrap()).unwrap();
        assert!(read_file(&p).is_some());
        let other = Remembered { v: FILE_VERSION + 1, ..good };
        std::fs::write(&p, serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(read_file(&p).is_none());
        std::fs::write(&p, b"not json").unwrap();
        assert!(read_file(&p).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The real login keychain of whoever runs the tests: put, read back, drop.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_key_round_trips_through_the_keychain() {
        let id = format!("submarine-remember-login-test-{}", std::process::id());
        platform::put(&id, &[9u8; 32]).unwrap();
        assert_eq!(*platform::get(&id).unwrap(), [9u8; 32]);
        platform::delete(&id);
        assert_eq!(platform::get(&id).unwrap_err(), STALE);
    }
}
