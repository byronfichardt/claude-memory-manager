//! Which Claude Code profiles the app is connected to.
//!
//! A profile is one Claude Code config directory: the stock `~/.claude`, or
//! another `~/.claude-*` directory that someone runs Claude Code against with
//! `CLAUDE_CONFIG_DIR`. Every profile found on the machine is *detected*; the
//! ones the app installs its hook, MCP server and CLAUDE.md section into are
//! *selected*. A fresh install selects only the default profile, and the user
//! switches profiles on and off in Settings.

use std::path::{Path, PathBuf};

use crate::services::{bootstrap, installer, platform};
use crate::store::settings;

/// JSON array of the selected profiles' directories. Absent until the user
/// first changes the selection; see [`choose_selected`] for what applies then.
pub const SETTING_SELECTED_PROFILES: &str = "claude_profiles";

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub label: String,
    pub dir: PathBuf,
    /// The stock `~/.claude`, which Claude Code uses when `CLAUDE_CONFIG_DIR`
    /// is not set.
    pub is_default: bool,
}

/// `~/.claude`.
pub fn default_dir() -> Option<PathBuf> {
    platform::home_dir().map(|h| h.join(".claude"))
}

pub fn is_default_dir(dir: &Path) -> bool {
    default_dir().is_some_and(|d| platform::same_path(&d, dir))
}

/// Every Claude Code profile on this machine.
pub fn detected() -> Vec<Profile> {
    bootstrap::list_claude_config_dirs()
        .into_iter()
        .map(|(label, dir)| Profile {
            is_default: is_default_dir(&dir),
            label,
            dir,
        })
        .collect()
}

/// The profiles the app is connected to.
pub fn selected() -> Vec<Profile> {
    let launched_with = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    choose_selected(
        &detected(),
        saved_selection().as_deref(),
        is_connected,
        launched_with.as_deref(),
    )
}

fn saved_selection() -> Option<Vec<String>> {
    let raw = settings::get(SETTING_SELECTED_PROFILES, "").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&raw).ok()
}

/// True when any piece of the app is installed in `profile`.
fn is_connected(profile: &Profile) -> bool {
    bootstrap::is_hook_installed_in(&profile.dir)
        || bootstrap::has_managed_section_in(&profile.dir)
        || installer::is_mcp_registered_in(&profile.dir)
}

/// True when any piece of the app is installed in any profile on the machine.
pub fn connected_anywhere() -> bool {
    detected().iter().any(is_connected)
}

/// Decide the selection.
///
/// 1. A saved choice wins (profiles that have since disappeared drop out).
/// 2. With no saved choice, profiles the app is already installed in stay
///    selected, so upgrading never disconnects a working setup.
/// 3. Otherwise it is a fresh install: the default profile. Failing that, the
///    profile this process was launched with, then the first one found.
fn choose_selected(
    detected: &[Profile],
    saved: Option<&[String]>,
    connected: impl Fn(&Profile) -> bool,
    launched_with: Option<&Path>,
) -> Vec<Profile> {
    if let Some(saved) = saved {
        return detected
            .iter()
            .filter(|p| saved.iter().any(|s| platform::same_path(Path::new(s), &p.dir)))
            .cloned()
            .collect();
    }

    let already: Vec<Profile> = detected.iter().filter(|p| connected(p)).cloned().collect();
    if !already.is_empty() {
        return already;
    }

    detected
        .iter()
        .find(|p| p.is_default)
        .or_else(|| {
            launched_with
                .and_then(|dir| detected.iter().find(|p| platform::same_path(&p.dir, dir)))
        })
        .or_else(|| detected.first())
        .cloned()
        .into_iter()
        .collect()
}

/// Add `dir` to, or remove it from, the selection and save it. Returns the new
/// selection. The last selected profile cannot be removed: disconnecting from
/// everything is what "Uninstall" is for.
pub fn set_selected(dir: &Path, enabled: bool) -> Result<Vec<Profile>, String> {
    let detected = detected();
    let target = detected
        .iter()
        .find(|p| platform::same_path(&p.dir, dir))
        .ok_or_else(|| format!("{} is not a detected Claude profile", dir.display()))?
        .clone();

    let mut now = selected();
    let currently = now.iter().any(|p| p.dir == target.dir);
    if enabled && !currently {
        now.push(target);
    } else if !enabled && currently {
        if now.len() == 1 {
            return Err("At least one Claude profile has to stay in use.".to_string());
        }
        now.retain(|p| p.dir != target.dir);
    }

    let paths: Vec<String> = now.iter().map(|p| p.dir.to_string_lossy().to_string()).collect();
    let json = serde_json::to_string(&paths).map_err(|e| e.to_string())?;
    settings::set(SETTING_SELECTED_PROFILES, &json)?;
    Ok(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(label: &str, dir: &str, is_default: bool) -> Profile {
        Profile { label: label.to_string(), dir: PathBuf::from(dir), is_default }
    }

    fn two() -> Vec<Profile> {
        vec![
            profile("default", "/home/me/.claude", true),
            profile("personal", "/home/me/.claude-personal", false),
        ]
    }

    fn labels(profiles: &[Profile]) -> Vec<&str> {
        profiles.iter().map(|p| p.label.as_str()).collect()
    }

    #[test]
    fn a_fresh_install_uses_only_the_default_profile() {
        let chosen = choose_selected(&two(), None, |_| false, None);
        assert_eq!(labels(&chosen), ["default"]);
    }

    #[test]
    fn the_default_profile_wins_even_when_launched_with_another() {
        let launched = PathBuf::from("/home/me/.claude-personal");
        let chosen = choose_selected(&two(), None, |_| false, Some(&launched));
        assert_eq!(labels(&chosen), ["default"]);
    }

    #[test]
    fn without_a_default_profile_the_launch_profile_then_the_first_is_used() {
        let only_named = vec![
            profile("personal", "/home/me/.claude-personal", false),
            profile("work", "/home/me/.claude-work", false),
        ];
        let launched = PathBuf::from("/home/me/.claude-work");
        assert_eq!(
            labels(&choose_selected(&only_named, None, |_| false, Some(&launched))),
            ["work"]
        );
        assert_eq!(labels(&choose_selected(&only_named, None, |_| false, None)), ["personal"]);
    }

    #[test]
    fn an_existing_install_keeps_every_profile_it_is_connected_to() {
        let chosen = choose_selected(&two(), None, |_| true, None);
        assert_eq!(labels(&chosen), ["default", "personal"]);

        let chosen = choose_selected(&two(), None, |p| p.label == "personal", None);
        assert_eq!(labels(&chosen), ["personal"]);
    }

    #[test]
    fn a_saved_choice_overrides_what_is_installed() {
        let saved = vec!["/home/me/.claude-personal".to_string()];
        let chosen = choose_selected(&two(), Some(&saved), |_| true, None);
        assert_eq!(labels(&chosen), ["personal"]);
    }

    #[test]
    fn a_saved_profile_that_no_longer_exists_is_dropped() {
        let saved = vec!["/home/me/.claude-gone".to_string(), "/home/me/.claude".to_string()];
        let chosen = choose_selected(&two(), Some(&saved), |_| false, None);
        assert_eq!(labels(&chosen), ["default"]);
    }

    #[test]
    fn no_profiles_means_no_selection() {
        assert!(choose_selected(&[], None, |_| false, None).is_empty());
    }
}
