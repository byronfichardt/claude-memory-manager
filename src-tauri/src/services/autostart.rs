//! "Start when I sign in" for the tray app.
//!
//! Windows only. The entry is a value under the current user's `Run` registry
//! key, named after the product: that is the name the installer's uninstaller
//! deletes, so removing the app from Windows also removes the entry. It starts
//! the app with [`AUTOSTART_FLAG`], which keeps the window closed.
//!
//! macOS has no entry written by the app: Settings there explains how to add a
//! Login Item by hand, as before.

use serde::Serialize;

use crate::store::settings;

/// Passed by the sign-in entry so the app starts in the tray without a window.
pub const AUTOSTART_FLAG: &str = "--autostart";

/// The user's choice: "true", "false", or absent until first decided.
pub const SETTING_LAUNCH_AT_LOGIN: &str = "launch_at_login";

#[derive(Debug, Serialize, PartialEq)]
pub struct LaunchAtLogin {
    /// False where the app cannot register itself (everything but Windows).
    pub supported: bool,
    pub enabled: bool,
}

/// True when this process was started by the sign-in entry.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn started_at_sign_in() -> bool {
    std::env::args().any(|a| a == AUTOSTART_FLAG)
}

pub fn status(entry_name: &str) -> LaunchAtLogin {
    LaunchAtLogin {
        supported: cfg!(windows),
        enabled: imp::is_enabled(&imp::Keys::current_user(), entry_name),
    }
}

/// Turn the sign-in entry on or off and remember the choice.
pub fn set(entry_name: &str, enabled: bool) -> Result<(), String> {
    let keys = imp::Keys::current_user();
    if enabled {
        imp::write_entry(&keys, entry_name)?;
        // An explicit "on" here overrides an "off" set in Windows' own
        // Startup apps list, which would otherwise silently win.
        imp::clear_windows_switch(&keys, entry_name);
    } else {
        imp::remove_entry(&keys, entry_name)?;
    }
    settings::set_bool(SETTING_LAUNCH_AT_LOGIN, enabled)
}

/// Remove the entry without recording a choice. Used by "Uninstall cleanly".
pub fn remove(entry_name: &str) -> Result<(), String> {
    imp::remove_entry(&imp::Keys::current_user(), entry_name)
}

/// Bring the registry in line with the saved choice when the app starts.
pub fn apply_saved_choice(entry_name: &str) {
    let keys = imp::Keys::current_user();
    let saved = settings::get(SETTING_LAUNCH_AT_LOGIN, "")
        .ok()
        .and_then(|raw| match raw.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        });

    match on_startup(saved, imp::points_here(&keys, entry_name), auto_enable_allowed()) {
        StartupAction::Nothing => {}
        StartupAction::Register => {
            let _ = imp::write_entry(&keys, entry_name);
        }
        StartupAction::RegisterAndRemember => {
            if imp::write_entry(&keys, entry_name).is_ok() {
                let _ = settings::set_bool(SETTING_LAUNCH_AT_LOGIN, true);
            }
        }
    }
}

/// A fresh install turns the entry on by itself only on Windows, and never from
/// a debug build, which would register a `target/debug` executable.
fn auto_enable_allowed() -> bool {
    cfg!(windows) && !cfg!(debug_assertions)
}

#[derive(Debug, PartialEq)]
enum StartupAction {
    Nothing,
    /// Write the entry again: it is missing or points at another copy.
    Register,
    /// First start: write the entry and record "on" as the choice.
    RegisterAndRemember,
}

/// What to do at startup.
///
/// - No choice saved yet: switch it on (where allowed) and remember that.
/// - "On" saved but the entry is gone or points elsewhere (the app was
///   reinstalled or moved): write it again. Windows' own on/off switch for the
///   entry is left alone.
/// - "Off" saved: nothing.
fn on_startup(saved: Option<bool>, entry_points_here: bool, auto_enable: bool) -> StartupAction {
    match saved {
        None if auto_enable => StartupAction::RegisterAndRemember,
        Some(true) if !entry_points_here => StartupAction::Register,
        _ => StartupAction::Nothing,
    }
}

/// The command Windows runs at sign-in. The path is quoted: the default
/// install folder has spaces in it.
#[cfg_attr(not(windows), allow(dead_code))]
fn command_line(exe: &std::path::Path) -> String {
    format!("\"{}\" {}", exe.display(), AUTOSTART_FLAG)
}

/// Windows Settings (Apps → Startup) and Task Manager record their own switch
/// for a `Run` entry as a binary value whose first byte is even when the entry
/// is allowed and odd when it has been switched off.
#[cfg_attr(not(windows), allow(dead_code))]
fn switched_off_in_windows(approval: &[u8]) -> bool {
    approval.first().is_some_and(|b| b & 1 == 1)
}

#[cfg(windows)]
mod imp {
    use super::{command_line, switched_off_in_windows};
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;

    /// Registry locations, under the current user. Tests point these at a
    /// scratch key.
    pub struct Keys {
        pub run: String,
        pub approved: String,
    }

    impl Keys {
        pub fn current_user() -> Self {
            Self {
                run: r"Software\Microsoft\Windows\CurrentVersion\Run".to_string(),
                approved: r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
                    .to_string(),
            }
        }
    }

    fn hkcu() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
    }

    fn this_command() -> Option<String> {
        std::env::current_exe().ok().map(|exe| command_line(&exe))
    }

    /// The entry exists and starts this very executable.
    pub fn points_here(keys: &Keys, name: &str) -> bool {
        let registered: Option<String> = hkcu()
            .open_subkey(&keys.run)
            .ok()
            .and_then(|k| k.get_value(name).ok());
        match (registered, this_command()) {
            (Some(registered), Some(expected)) => registered.eq_ignore_ascii_case(&expected),
            _ => false,
        }
    }

    pub fn is_enabled(keys: &Keys, name: &str) -> bool {
        let switched_off = hkcu()
            .open_subkey(&keys.approved)
            .ok()
            .and_then(|k| k.get_raw_value(name).ok())
            .is_some_and(|v| switched_off_in_windows(&v.bytes));
        points_here(keys, name) && !switched_off
    }

    pub fn write_entry(keys: &Keys, name: &str) -> Result<(), String> {
        let command = this_command().ok_or("could not resolve the app's own path")?;
        let (run, _) = hkcu()
            .create_subkey(&keys.run)
            .map_err(|e| format!("open startup entries: {}", e))?;
        run.set_value(name, &command)
            .map_err(|e| format!("write startup entry: {}", e))
    }

    pub fn clear_windows_switch(keys: &Keys, name: &str) {
        if let Ok(approved) = hkcu().open_subkey_with_flags(&keys.approved, KEY_SET_VALUE) {
            let _ = approved.delete_value(name);
        }
    }

    pub fn remove_entry(keys: &Keys, name: &str) -> Result<(), String> {
        match hkcu().open_subkey_with_flags(&keys.run, KEY_SET_VALUE) {
            Ok(run) => match run.delete_value(name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove startup entry: {}", e)),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("open startup entries: {}", e)),
        }
        clear_windows_switch(keys, name);
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct Keys;

    impl Keys {
        pub fn current_user() -> Self {
            Self
        }
    }

    pub fn points_here(_: &Keys, _: &str) -> bool {
        false
    }

    pub fn is_enabled(_: &Keys, _: &str) -> bool {
        false
    }

    pub fn write_entry(_: &Keys, _: &str) -> Result<(), String> {
        Err("Starting at sign-in is set up in System Settings on this platform.".to_string())
    }

    pub fn clear_windows_switch(_: &Keys, _: &str) {}

    pub fn remove_entry(_: &Keys, _: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_first_start_switches_it_on_where_that_is_allowed() {
        assert_eq!(on_startup(None, false, true), StartupAction::RegisterAndRemember);
        assert_eq!(on_startup(None, false, false), StartupAction::Nothing);
    }

    #[test]
    fn a_saved_on_is_restored_when_the_entry_is_missing_or_stale() {
        assert_eq!(on_startup(Some(true), false, true), StartupAction::Register);
        assert_eq!(on_startup(Some(true), true, true), StartupAction::Nothing);
    }

    #[test]
    fn a_saved_off_is_never_switched_back_on() {
        assert_eq!(on_startup(Some(false), false, true), StartupAction::Nothing);
        assert_eq!(on_startup(Some(false), true, true), StartupAction::Nothing);
    }

    #[test]
    fn the_command_quotes_the_path_and_passes_the_flag() {
        let exe = std::path::Path::new(r"C:\Users\me\AppData\Local\Claude Memory Manager\claude-memory-manager.exe");
        assert_eq!(
            command_line(exe),
            r#""C:\Users\me\AppData\Local\Claude Memory Manager\claude-memory-manager.exe" --autostart"#
        );
    }

    #[test]
    fn windows_own_switch_is_read_from_the_first_byte() {
        assert!(!switched_off_in_windows(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(switched_off_in_windows(&[3, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x01]));
        assert!(!switched_off_in_windows(&[]));
    }

    #[cfg(windows)]
    mod registry {
        use super::super::imp::{self, Keys};
        use winreg::enums::{HKEY_CURRENT_USER, REG_BINARY};
        use winreg::{RegKey, RegValue};

        /// A scratch key under HKCU, deleted when the test ends.
        struct Scratch {
            root: String,
            keys: Keys,
        }

        impl Scratch {
            fn new() -> Self {
                let root = format!(r"Software\claude-memory-manager-test\{}", uuid::Uuid::new_v4());
                let keys = Keys {
                    run: format!(r"{}\Run", root),
                    approved: format!(r"{}\StartupApproved\Run", root),
                };
                Self { root, keys }
            }

            fn switch_off_in_windows(&self, name: &str) {
                let (approved, _) = RegKey::predef(HKEY_CURRENT_USER)
                    .create_subkey(&self.keys.approved)
                    .unwrap();
                let value = RegValue { bytes: vec![3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8], vtype: REG_BINARY };
                approved.set_raw_value(name, &value).unwrap();
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let hkcu = RegKey::predef(HKEY_CURRENT_USER);
                let _ = hkcu.delete_subkey_all(&self.root);
                // Drop the shared parent too once no other test is using it.
                let _ = hkcu.delete_subkey(r"Software\claude-memory-manager-test");
            }
        }

        #[test]
        fn writing_then_removing_the_entry() {
            let scratch = Scratch::new();
            assert!(!imp::is_enabled(&scratch.keys, "App"));

            imp::write_entry(&scratch.keys, "App").unwrap();
            assert!(imp::points_here(&scratch.keys, "App"));
            assert!(imp::is_enabled(&scratch.keys, "App"));

            imp::remove_entry(&scratch.keys, "App").unwrap();
            assert!(!imp::is_enabled(&scratch.keys, "App"));
            // Removing what is not there is not an error.
            imp::remove_entry(&scratch.keys, "App").unwrap();
        }

        #[test]
        fn an_entry_for_another_copy_does_not_count() {
            let scratch = Scratch::new();
            let (run, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(&scratch.keys.run).unwrap();
            run.set_value("App", &r#""C:\elsewhere\app.exe" --autostart"#).unwrap();

            assert!(!imp::points_here(&scratch.keys, "App"));
            assert!(!imp::is_enabled(&scratch.keys, "App"));
        }

        #[test]
        fn switched_off_in_windows_reads_as_off_until_switched_on_here() {
            let scratch = Scratch::new();
            imp::write_entry(&scratch.keys, "App").unwrap();
            scratch.switch_off_in_windows("App");
            assert!(imp::points_here(&scratch.keys, "App"));
            assert!(!imp::is_enabled(&scratch.keys, "App"));

            imp::clear_windows_switch(&scratch.keys, "App");
            assert!(imp::is_enabled(&scratch.keys, "App"));
        }
    }
}
